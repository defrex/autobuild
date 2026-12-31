<!-- Vendored from Autobuild and three-way merged on upgrade. Put repository policy in "## Repository Customizations" at the end of ../SKILL.md; change this file only to deliberately change a default. -->

# `ab` CLI Quick Reference

Use `ab build list --all` for attempt history and `ab build show SLUG --json` for `build.delivery` and `build.changes`. Run `ab agent list --all` and `ab agent show ADDRESS` to inspect a current or retired instance. Use the exact address for DMs and timers. Both command groups support profiles. See the [examples](cookbook.md#inspect-a-delivery-and-its-agents).

## Checkout role migration

Use `ab skills upgrade --migrate-roles --plan --json` to compare effective settings without writing. Optionally pass `--project-lead NAME` to both plan and apply. Drop `--plan` to apply. Personal recovery uses `ab skills upgrade --rollback-roles`. Shared rollback uses a reviewed Git revert. Ordinary skill plans and checks remain separate.

Key commands and flags only.
`ab <command> --help` is authoritative for the installed version.
Placeholders are written `<like-this>`.

### Contact an existing instance

With an active `ops:west` and a responder-free `alerts` channel, the operator can check both acknowledgement paths.

```sh
ab msg post alerts '@ops:west check queue'
ab wait --for ops:west --ack --timeout 1
ab msg post alerts '@ops:west check queue'
ab inbox --actor ops:west --ack
```

These commands leave the default `ops` inbox alone. Use the exact address for DM and timer targets. A mention cannot create an assignment.

- `--json` is global: `ab --json <command>` (or `ab <command> --json`) prints machine-readable output.
- `ab --json ticket list` and `ab --json ticket search` print an object with a `tickets` array, not a bare array.
- Inside agent turns, `AB_BUILD`, `AB_ROLE`, `AB_ACTOR` and `AB_REPO_ROOT` are set, so most build-scoped commands need no `--build`.

## Setup and Supervision

```sh
ab init                             # personal setup (Git-ignored .autobuild/): board, starter config, skills, then the doctor report
ab init --shared                    # shared, committed setup: autobuild.toml, .agents/skills, .claude links
ab init --shared --yes              # on a personal setup: promote it without asking (review the preview first)
ab init --no-agent                  # the same, never launching a setup agent
ab --json init                      # one InitResponse document with the doctor report in `doctor`
ab doctor                           # read-only health report (config, skills, runners, adapters, Git)
ab --json doctor                    # the same as { state, ok, checks[] }; exits 1 on any error
ab init --overwrite-skills          # replace the selected setup's skills and reset their baseline (discards local edits)
ab up                               # supervisor plus terminal UI (first run: personal setup first)
ab up --no-tui                      # headless supervisor, logs on stderr
ab ui                               # standalone terminal UI
ab director --project-lead project-lead  # after setting mode = "interactive" on the role
ab timezone                         # display timezone, its source, and the current local time
ab timezone set America/Toronto     # change it (Director / User only)
ab restart --reason "upgraded to <version>"   # restart ab up once idle (Director / User only)
ab restart                          # same, with the reason `manual restart`
ab restart --now                    # restart now through the graceful drain
ab restart --cancel                 # drop a pending restart request
ab upgrade --dry-run                # detect how `ab` was installed and show the planned upgrade; changes nothing
ab upgrade                          # upgrade `ab` to the latest release on its track (never invokes an agent)
ab upgrade --version 2.3.0 --no-restart   # a specific version, without restarting a running `ab up`
```

- `ab doctor` never writes and never stops at the first problem: every check reports `ok`, `info`, `warn`, `error` or `skipped` (with the reason), many with a `hint` and ready-to-run `commands`.
  The state is `uninitialized`, `legacy_1x`, `partial` or `healthy`; fix the errors and re-run until it exits `0`.
- `ab init` picks the layout first: a checkout with `.autobuild/autobuild.toml` stays personal, one with `autobuild.toml` or vendored `.agents/skills` stays shared (a repair), and a fresh checkout becomes personal (`--shared` makes it shared).
  - **Personal** needs a Git work tree. Before writing anything it checks that `.autobuild`, `.autobuild/skills`, `.autobuild/artifacts` and `.autobuild/board.db` are absent or real (never symlinks) and that Git tracks none of `.autobuild/autobuild.toml`, `.autobuild/skills/` or `.autobuild/board.db*`; it then adds `/.autobuild/` to `.git/info/exclude` unless something already ignores it, and verifies the files are ignored.
  - **Refusals** write nothing (except, possibly, that exclude line) and exit `1`: both primaries present; not a Git work tree (run `git init`, or use `--shared` for a non-Git scratch board); a symlinked or wrong-kind destination; tracked destinations (`git rm --cached -r` them yourself, or use `--shared`); an exclude it cannot write; or a `!` rule that still un-ignores `.autobuild/` (the message names the rule when Git reports it).
    Text mode prints `error:` and `hint:` on stderr; `--json` prints `{ "error", "remedy", "layout" }` on stdout, where `layout` is the unchanged checkout's resolution (both candidates on a conflict).
  - It never touches `.gitignore`, `AGENTS.md`/`CLAUDE.md`, `.agents/`, `.claude/` or the Git index in a personal setup.
- `ab init --shared` on a personal setup is a **promotion** (see "Share a personal setup" in `system.md`): a read-only preview on stdout, then consent.
  - `--yes` promotes without asking; in a human terminal it asks `Share this setup? [y/N]`; otherwise (agents, `--json`, no terminal) it refuses with the preview, which doubles as a dry run.
  - **Refusals** (all before any write): a running `ab up` (stop it first), `--overwrite-skills`, invalid `.autobuild/autobuild.toml` or `.autobuild/local.toml`, an unresolved skill upgrade, an existing or tracked shared destination (`autobuild.toml`, `.agents/skills/ab-*`, `.agents/skills/.ab-pristine/ab-*`, a wrong `.claude/skills/ab-*`), a symlinked path, an unreadable Board, or an interrupted earlier promotion (the remedy prints the exact cleanup commands).
  - `--json` prints one document: a refusal adds `preview`; success is the `InitResponse` with `promotion: { preview, report }`; a failed promotion prints `{ error, cause, rolled_back, leftovers, recovery, layout }`. All failures exit `1`.
  - It never stages, commits or pushes, and never launches a setup agent.
- `ab init` installs the board, the starter primary (`.autobuild/autobuild.toml` or `autobuild.toml`, only when absent) and every skill even when it finds a broken or 1.x `autobuild.toml` / `.autobuild/local.toml`; it then prints the `ab doctor` report and a pointer to this guide (plus `references/migrate-1x.md` for a 1.x repository).
  - **Agent mode** (a coding-agent harness, an Autobuild turn's `AB_TURN_ID` / `AB_ROLE` / `AB_ACTOR` / `AB_BUILD`, stdin or stdout not a terminal, `--no-agent`, `--json` or `--validate`): it stops there, so the calling agent drives the setup.
  - **Interactive mode** (a human terminal): unless the report is already `healthy`, it launches a setup agent in `claude`, `codex` or `agy` (prefer the intake runner, then an unambiguous owner if intake is absent, or the legacy Director runner on unversioned setups) seeded with the report and this guide, and waits for it; with none on `PATH` it prints the next steps.
  - It exits `0` once that mechanical phase succeeds, whatever the report says; `--json` adds `config_error` (when the config did not load) and `guide` (the paths to read next).
  - `--json` always carries `layout` (the post-init resolution, the same object as `ab --json doctor`'s `layout`: `kind`, `basis`, `primary`, `skills_dir`, `guide`, `tickets`, `local`, `candidates`) and `repair` (`true` when init found an existing setup rather than a fresh checkout).
  - `--overwrite-skills` resets only the selected setup's skills (`.autobuild/skills/ab-*` personal, `.agents/skills/ab-*` shared); shared also replaces non-symlink `.claude/skills/ab-*` entries.
- `ab doctor` text starts with a `layout:` block naming the selected setup and its `primary`, `local`, `skills`, `guide` and `tickets` paths (or both primaries on a conflict, when every `skills.*` check is `skipped`).
  Its `skills.*` checks inspect only the selected tree; `skills.claude_links` applies to shared setups only.
  In a personal setup `git.state_ignored` is an `error` when any personal file is tracked or not ignored.
- `ab init --validate` is a deprecated alias that runs `ab init` in agent mode, then exits `1` when the report has an `error`.
- `ab upgrade` upgrades the binary for its install method: global `npm`/`bun`/`pnpm`, Homebrew (stable releases the formula already offers) or a standalone release binary (SHA-256-verified tarball, all four binaries swapped in place).
  For a repo pin, a temporary worktree combines the dependency bump and shared Tier 0/1 skills, then fast-forwards a clean local base or opens a ticketless mechanical PR. Follow any branch recovery instructions. Tier 2 or publication failures can escalate through `#intake`. Unsupported installs return manual instructions.
  After an in-place upgrade it requests a `when_idle` restart of a running `ab up` when no other build has a running turn (otherwise it reports the restart as ready), and refreshes unedited `ab skills install --user` copies.
  A real `manual_required` run exits `1`; `--dry-run` always exits `0`. Restart for startup handling of personal or remaining shared skill changes.
- `ab dispatch` is a 1.x command; 2.0 uses `ab up`.
- `ab restart` refuses when no `ab up` supervisor is running (except `--cancel`), and `--json` prints the request it recorded.
- The default `when_idle` mode stops new wakes, specialist jobs and health checks, then waits for every turn `ab up` runs (the caller's own included) and any unsent Mission Control draft before restarting.
  `--now` supersedes it.
- `ab status` shows `Restart ready: running <old> → <new> on disk` and any `Restart pending (<mode>) by <actor> at <time>: <reason>`, only while `ab up` is running; `ab --json status` adds `supervisor_runtime` and `restart_request` (`null` when no live `ab up` owns them).
- On a checkout with no setup (or an unfinished first run), `ab up` first prepares a personal setup and prints the `ab doctor` report, before it opens the Board, takes the supervisor lease or starts the UI.
  A clean report starts normally. Otherwise a human terminal finishes setup with a setup agent and re-checks; agent, `--json` and non-terminal callers get the report and exit `1`.
  Cancelling the session (it exits unsuccessfully), a missing CLI or remaining errors exit `1` with nothing started; `.autobuild/first-run.json` remembers the unfinished setup and the next `ab up` resumes it as a repair.
  Shared Autobuild files without `autobuild.toml` are directed to `ab init`; both primaries present refuse with the doctor report.

`ab up` and `ab ui` store the host's timezone on first boot and never overwrite it afterwards.
Mission Control shows every time in that stored zone; agent-facing CLI text and `--json` stay UTC.

## Status and Messages

```sh
ab status --all                     # builds, turns, wakes and tickets (including finished builds)
ab inbox                            # unread messages and pending wakes (read-only)
ab wait --for project-lead --timeout 300  # fresh setup, use the address from ab agent list
ab wait --ack --timeout 0           # an external agent listening, with no deadline, for its own mentions
ab wait --ack --timeout 600
ab inbox --as <name>                # an external agent's pending mentions (wake-only)
ab tail <channel> --last 50
ab --json tail <channel> --last 50  # NDJSON: one message object per line, then live
ab msg post <channel> "<text>"
ab msg post <channel> "<text>" --as <name>     # an external AI agent naming itself (posts as external:<name>)
ab msg post <channel> "<text>" --as user       # a human posting from a shell an agent harness tagged
ab msg read <channel> --limit 20          # the newest 20, oldest first
ab msg read <channel> --since <id> --limit 20   # page forward from <id>
ab briefing show
ab briefing set "<text>"
ab briefing set --clear
```

Channel names are written without `#` (`general`, `merges`, a build's `<slug>`).

When any `[hooks.<name>]` is configured (enabled or not), `ab status` ends with a `Hooks (N):` section, one line per hook:

| State | Line |
|---|---|
| ok | ``<name>: ok · delivered 12 · last 2m ago · backlog ≈ 5`` (`nothing delivered yet` before the first delivery) |
| failing | ``<name>: failing since <utc> · attempt 7 · next retry in 40s · backlog ≈ 5 · <error tail>`` (`retrying now` once due) |
| not started | ``<name>: not started (starts with `ab up`)`` |
| disabled | ``<name>: disabled`` |

- `backlog ≈ N` is a sequence distance (latest event `seq` minus the hook's cursor), not an exact count: it includes events the hook filters out.
- `ab --json status` always has a `hooks` array of `{name, enabled, state, delivered, last_success_at, failing_since, attempts, next_attempt_at, last_error, backlog_estimate, log_path}`.
  `state` is `ok`, `failing`, `pending` (not started) or `disabled`; timestamps are UTC RFC 3339; `backlog_estimate` is `null` until the hook first starts; `log_path` is the hook's `.autobuild/hooks/<name>.log`.

`ab msg post` resolves its author in this order: inside an Autobuild turn, the turn's `AB_ACTOR` (and `--as` is refused); then `--as`; then a non-empty `AB_ACTOR`; then a detected agent harness; otherwise `user`.
`--as` accepts `user`, `external`, `external:<name>` or a bare `<name>` (ASCII letters, digits, `.`, `_`, `-`; up to 48 characters), and refuses Autobuild role names.
Detected harnesses: Antigravity, Claude Code, Codex, OpenCode, Cursor, Pi and Gemini CLI (for example `external:claude`).

`ab inbox` and `ab wait` resolve the caller the same way, and take `--as` too; without `--for` / `--actor` they act on the caller's own identity, and `ab wait` with no target refuses to wait as `user`.
An external agent may only inbox or wait on itself, and only it or `user` may `--ack` its wakes; for it both commands report only the wakes from `@external:<name>` mentions and the messages they point to, never channel backlog.
`ab wait --ack` marks exactly the wakes it returned as done so the next wait blocks again, and `--timeout 0` means no deadline.
`--ack` (on `ab wait` and `ab inbox`) acknowledges only after the output was written: if writing the output fails, nothing was acknowledged, so rerun it; output sent to `/dev/null` or a closed stdout counts as written, so never launch `ab wait --ack` that way when you need the wakes.

## Tickets

```sh
ab ticket create "<title>" --body "<body>" --status triage
ab ticket create "<title>" --body "<body>" --priority high --label <label> --blocked-by <id>
ab ticket create "<title>" --body "<criteria>" --kind node
ab ticket create "<title>" --body "<body>" --parent <id>
ab ticket list --status ready
ab ticket list --all
ab ticket search "<terms>" --status triage --limit 10
ab ticket show <id>
ab ticket update <id> --status icebox
ab ticket update <id> --priority urgent --labels "<label>,<label>"
ab ticket block <id> --by <id>
ab ticket unblock <id> --by <id>
ab ticket validate
```

- Statuses: `triage`, `icebox`, `ready`, `in_progress`, `done`, `closed`.
- Priorities: `urgent`, `high`, `normal`, `low`.
- `create` takes repeatable `--label` and `--assignee`; `update` replaces the whole set with comma-separated `--labels` and `--assignees`.
- `ticket search` covers every status unless `--status` is given. Query syntax depends on the ticket source: local search matches every term against id, title, body and labels, while GitHub uses its issue search (labels need `label:<name>`).
- `--body` is the body text itself, not a file path. To read a file, use `--body-file body.md`. To read stdin, use `--body -` or `--body-file -`, e.g. `printf '%s\n' "<body>" | ab ticket create "<title>" --body -`. A literal body of `-` therefore needs `--body-file`.

### Export and Import

Moves tickets between ticket sources (`local`, `github`, `command`) and from 1.x stores. A nominal upgrade that stays on the same provider needs neither.

```sh
ab ticket export ./tickets-export --all
ab ticket export ./tickets-export --status triage,icebox,ready --force
ab ticket import ./tickets-export --dry-run
ab ticket import .autobuild/tickets --status triage,icebox,ready
```

- `ab ticket export <dir>` writes `manifest.json` plus `tickets/<id>.md` (TOML frontmatter between `+++` fences, then the body). It exports open tickets by default; `--all` adds `done` and `closed`; `--status` picks exactly a comma-separated set. A non-empty `<dir>` needs `--force`, which replaces only `manifest.json` and `tickets/`.
- `ab ticket import <dir>` reads a 2.0 bundle, a 1.x `ab ticket export` archive, or a 1.x `source = "file"` directory. It creates parents and blockers first and remaps their IDs. Relations that point outside the import are warned about and recorded in the body.
- Every imported ticket gets a footer, `Imported from <origin>:<old id>`, because new IDs are assigned by the target.
- `id-map.json` (in `<dir>`, or `--map-file <path>`) records `old → new` after each create. Re-run the same command to resume an interrupted import; already-imported tickets are skipped.
- `--dry-run` prints the plan and warnings and writes nothing. `--json` prints a report; a cycle or an invalid file exits 1 before anything is created.
- Imported `ready` tickets are announced in `#intake` exactly like `ab ticket create`, so the Director may start on them. To hold them back, import the other statuses first with `--status` and the `ready` ones when you are ready.
- Imported `in_progress` tickets have no 2.0 build; move them to `ready` to dispatch them.

## Builds

Existing checkout commands create a single change. Use `ab build show <slug>` to inspect the Build. With zero or multiple changes, Git fields are null in JSON. You can still post messages and update the summary. Select one change for verification, PR updates, write-access jobs and merges. For planned or multi-change work use Build completion after joint acceptance. Completion and abort also work without changes and accept a profile without selecting a checkout. Inspect `landed`, `effects_pending` and `warnings` in JSON. Run `ab up` to resume pending effects.

```sh
ab build start <id>
ab build start <id> --slug <slug> --target ab/<slug>
ab build list --all
ab build show <slug>
ab build update --stage coding --summary "<text>"
ab build update --blocked "<reason>"
ab build update --unblock
ab build update --pr <url>
ab build budget <slug> --add 25
ab build complete <slug> --summary "<outcome>"
ab build abort <slug> --reason "<text>"
ab build reconcile <slug> --assume-dead --reason "<text>"
ab build reconcile --director --assume-dead --reason "<text>"
ab build reconcile --role <name> --assume-dead --reason "<text>"
```

In a checkout, use `ab build pending-start <slug>` to inspect an interrupted start. Retry resumable starts with the same arguments. For stranded setup or rollback the user or assigned Project Lead with `builds` can run `ab build dismiss-start <slug> --attempt <uuid>` after checking files, refs and upstream ticket status. Dismissal leaves them untouched. Fix setup and retry with a fresh slug.

A running write specialist can link its own assigned change with `ab build update --change <name> --pr <url>`, `--pr-number <number>` or `--clear-pr`. Keep status, summary, stage and blocker changes separate for an authorized coordinator.

Use `ab build start <id> --plan-first` for a plain-directory investigation. With a Shop profile and existing research directory run `ab --profile profile.toml --source shop build start 25 --plan-first --lead-dir ./research`. Profile starts always plan first. Omit `--lead-dir` to use the Project Lead’s home for planning or the prepared worktree for default checkout starts. Supply `--target` only for provisioning. Read `channel_id` and `lead_home` from start JSON. On a profile use `status` and `msg read` or `msg post` to follow the Build.

`--role <name>` reconciles a reactive custom role's held orphaned turn. Only that
role's dispatch is held meanwhile. The role must still be configured (`enabled = false`
is enough), so restore a removed role before reconciling it. A chat agent
(`--role claude-1`) is accepted the same way.

## Named worktrees

With Shop checkouts `api`, `web` and `mobile`, start ticket 25 and set `B` to the returned Build slug. Here `./mobile-wt` is an existing linked mobile worktree on its own branch.

```sh
ab --profile profile.toml --source shop build start 25 --plan-first
ab --profile profile.toml --repo api worktree create api --build "$B" --base main --target main
ab --profile profile.toml --repo web worktree create web --build "$B"
ab --profile profile.toml --json worktree list --build "$B"
ab --profile profile.toml --repo mobile worktree register mobile --path ./mobile-wt --build "$B"
ab --profile profile.toml --json worktree list --build "$B"
```

Omit `--build` with `AB_BUILD` set. On a single checkout omit `--repo`. Use `--branch` to pick a new branch or check an existing one. Create accepts an unused `--path` directly under the isolated root. Register preserves edits and skips setup. Supply `--base REF` to record a known base and `--take-ownership` only to authorize eventual cleanup.

If creation stops, read `pending` and inspect the files and refs. Retry identical arguments only when ownership is clear. For interrupted setup, the user or authorized Project Lead can run `ab --profile profile.toml worktree dismiss mobile --attempt "$ATTEMPT" --build "$B"` with the listed ID of an inactive mobile attempt. This releases the reservation and leaves Git untouched. Review the warnings before reusing any resources.

## Specialists and Timers

Use `ab spawn ROLE --build SLUG --change NAME --prompt TEXT` in a checkout or profile. Omit `--build` when `AB_BUILD` is set. A sole change is implicit. Otherwise select a change for writes. Unselected readers use the Lead home. `--dir PATH` pins a different launch home while keeping the same Git target. Use the same change on retries. `--force` allows duplicate jobs but writers to the same worktree still wait. JSON returns the job, instance, Build and change IDs.

```sh
ab spawn planner --prompt "<assignment>"
ab spawn coder --prompt "<assignment>" --force
ab spawn coder --prompt "<assignment>" --model <model>
ab spawn code-reviewer --prompt "<assignment>" --runner codex --model <model>
ab timer set --in 30m --note "<reminder>"
ab timer set --in 10m --channel escalations --note "<reminder>"
ab timer list
ab --json timer list --status all --target all
ab timer cancel <id>
```

`ab spawn` accepts `planner`, `plan-reviewer`, `coder`, `code-reviewer`, `tester` and `reconciler`.
`--runner`, `--model` and `--arg` route one job; a Lead may use them only on its own build.
`--model` alone keeps the resolved runner and args; a different `--runner` drops the inherited model and args; `--arg` replaces inherited args.
On a re-spawn of an interrupted job, any of these flags replaces the previous job's override.
`ab timer list` shows your own pending timers by default (every target for `user`); `--status` and `--target <actor>|all` widen it, and `--json` adds each timer's `kind` (`scheduled` or `fallback_hold`).
Agents can set or cancel only their own timers. The user can set a timer for another instance with `--target @address` and cancel it by ID.

`ab timer cancel` refuses the Director fallback-hold cooldown timer; lift the hold with `ab runner clear director`.

## Runner Overrides (Director / User)

```sh
ab runner override coder --runner codex --ttl 2h --reason "<text>"
ab runner list
ab runner clear coder
ab runner clear --all
ab runner override --build <slug> lead --model <model>
ab runner override --build <slug> default --runner codex --model <model> --ttl 4h
ab runner list --build <slug>
ab runner clear --build <slug> lead
ab runner clear --build <slug> --all
```

Repo-wide overrides replace runner, model and args wholesale and need `--runner` and `--ttl <duration>` (`s`, `m`, `h` or bare seconds, > 0).
Board overrides are temporary; put permanent role/model changes in `autobuild.toml` or `.autobuild/local.toml` (both hot-reload).
Rows set before `--ttl` was required show `no expiry (legacy)` until cleared.
`--build <slug>` overrides are partial, apply only to that build, never accept `director`, and may omit `--ttl`.
Precedence is per-spawn, then per-build role, per-build `default`, repo-wide role, repo-wide `default`, `.autobuild/local.toml`, and the primary config.
Bare `ab runner clear --all` also clears every per-build override.

## Verification and Merge

```sh
ab verify --build SLUG --change NAME   # optional --repo KEY checks the binding
ab verify   # build from --build, AB_BUILD, or the build worktree you are in
ab merge approve <slug>
ab merge approve <slug> --waive-verify "<reason>"
ab merge approve <slug> --allow-active-children
ab merge approve <slug> --method squash
ab merge approve <slug> --local
ab merge complete <slug>
```

## Skills

```sh
ab skills upgrade                   # three-way merge new defaults into the selected skills directory
ab skills upgrade --check           # validate markers, frontmatter, baseline and resolutions
ab skills upgrade --ticket-body     # print the full upgrade procedure (shared setups)
ab skills upgrade --plan            # dry run: classify the pending upgrade (tier 0/1/2), writes nothing
ab skills install --user            # ab-guide + ab-tickets in ~/.agents/skills (recommended, works anywhere)
ab skills install --local           # ignored .agents/skills + .claude/skills links (personal setup only)
ab skills install --user --force    # also replace edited user-level files (save them first)
ab skills uninstall --user          # remove unedited user-level files, baselines and links
ab skills uninstall --local         # remove exact --local links and their .git/info/exclude lines
```

Use `ab skills upgrade --plan` for a read-only classification. Tier 0 means every file is current. Tier 1 covers mechanical installs, removals, adoptions and clean merges limited to `## Repository Customizations`. Tier 2 covers other merges and any conflicted, blocked or released file.

Shared setups upgrade the `.agents/skills/` of the current checkout or build worktree.
Personal setups always upgrade the main checkout's `.autobuild/skills/`, from any directory; there `--ticket-body` prints the local procedure to stderr and exits 1.

`ab skills install` / `uninstall` expose only the non-role skills (`ab-guide`, `ab-tickets`) to outside coding agents; exactly one of `--user` or `--local` is required, and `--json` prints the report.

- `--user` writes `~/.agents/skills/ab-<name>/` with baselines in `~/.agents/skills/.ab-pristine/` and links `~/.claude/skills/ab-<name>` when `~/.claude` exists or this repository uses `claude`.
  Unedited files refresh on rerun; an edited file this release changes is `preserved` (exit 1) until `--force`.
  `--force` also restores edited files on the current release; it never replaces a non-symlink `~/.claude/skills` entry.
- `--local` (personal setup, Git work tree) links `.agents/skills/ab-<name>` (and `.claude/skills/ab-<name>`) to `../../.autobuild/skills/ab-<name>` and adds exact `/<path>` lines to `.git/info/exclude`.
  It refuses tracked, colliding or symlinked paths, a rule that un-ignores them, and shared or unfinished setups; `--force` replaces only a foreign symlink.
  `ab init --shared` retires these links (and lines) when it promotes the setup.
- `uninstall --user` keeps edited files (exit 1) unless `--force`; `uninstall --local` ignores `--force`.

### `ab channel list [--all] [--json]`

Lists built-in repo channels, enabled custom channels alphabetically (including
description and responder), then active build channels, then active direct
messages (`kind = dm`, shown as `[dm: <peer>]`). `--all` also includes
retained custom channels disabled or removed from configuration and read-only
DMs; finished build channels remain excluded. JSON entries include channel
identity, durable metadata (`kind`, `peer` for DMs), `description`, `responder`
(never set on DMs), `enabled` and `archived`. `ab status --json` includes
`custom_channels` when any channels are configured, including disabled entries.

### `ab dm open|new|archive|list` (user only)

Use the active instance address from `ab agent list` for both `dm open` and
`wait --for`. A fresh checkout uses `project-lead`. An unversioned checkout
uses `director`. After migration the preferred address and the old alias can
open the same conversation, so always use the channel ID printed by `dm open`.

```sh
channel=$(ab dm open project-lead)
ab msg post "$channel" "hello"
ab wait --for project-lead --timeout 1
```

A user post wakes the peer. Its reply wakes nobody. With a running supervisor
the peer may already have handled the wake by the time you wait.

```sh
ab dm open feedback            # an enabled reactive custom role
ab dm open lead:<slug>         # the Lead of a build that is not merged/aborted
ab dm new claude               # starts chat agent claude-<n>: prints `claude-1 dm-claude-1`
ab dm new codex --model <m>    # codex | agy too; omit --model for the harness default
ab dm archive claude-1         # read-only and hidden; drops its wakes, cancels its turn
ab dm list                     # id, @peer, active | read-only (reason), runner/model
ab dm list --archived          # archived chats only
```

A DM is one-to-one: only `user` and the peer may post or pin (plus `system`
notices), and `@mentions` inside it wake nobody. Once the peer is gone (build ended, role removed or disabled)
or the chat is archived, the DM is read-only and keeps its history. Reopening
an archived Project Lead, reactive agent or Build Lead chat with `ab dm open` unarchives it; a chat
agent's archive is final, so start a new one with `ab dm new`.

A chat agent (`<runner>-<n>`, ADR 027) is a raw harness session in the main
checkout: each turn resumes the same native session, failures and pauses are
posted as `system` notices in the chat, and `n` is never reused. Custom role
names matching `(claude|codex|agy)-<n>` are reserved. All commands accept
`--json`.

### Custom role discovery

`ab role list [--json]` lists configured custom roles, including disabled and
reactive definitions, in name order. Entries include kind, enabled status,
inherited runner/model, skill path, inline prompt presence, write access and
capabilities. Listing does not open source files.

`ab spawn <custom-specialist> --prompt "..."` supports the same per-spawn
runner flags and interrupted continuation options as built-in specialists.
Custom specialists also support repository and per-build runner overrides.

### `ab schedule list` / `ab schedule run <name>`

`list [--json]` shows configured definitions, enabled state, cron, configured and
effective timezone, channel, missed policy, next/last fire, and fire count.
Uninitialized definitions have no next timestamp; listing does not start them.
`run <name> [--json]` requires user or director, immediately posts an enabled
schedule to its enabled target, and updates actual-fire audit metadata. It
preserves an existing next cursor exactly, including an overdue cursor. With no
state yet, it initializes a future cursor. JSON list returns an array; run returns
the posted message. `ab status` includes a compact schedule summary.

### Reactive role pause controls

`ab role resume <name> [--json]` clears a configured reactive role's durable
circuit-breaker pause, resets its hourly counting floor and records who resumed
it. Only `user` and `director` can run this operator action, even when a custom
role has `allow = ["*"]`. Disabled reactive definitions can be resumed without
enabling them. A paused chat agent (`claude-1`) is resumed the same way; its
pause notice is posted in its own chat. Unknown and specialist names are rejected.

`ab role list` and `ab status --json` include `responder_for`, `paused` and
`circuit_breaker` details for custom roles. A disabled role may still list its
configured responder channels; `enabled` determines whether it is active.

## Offline profile check

Run `ab doctor --profile PATH [--json]` anywhere. Success exits 0 and shows candidate paths, policy summaries, active names and field origins. Failure exits 1 with a diagnostic. Check the reported source and key, repair paths or select unique aliases and retry. This command neither launches agents nor checks adapter health. See the [tested example](cookbook.md#preview-shop-and-private-docs-together).

## Live profile commands

Use global `--profile PATH` with `up [--no-tui]`, `status [--all]`, `msg post`, `msg read`, `inbox`, `ticket`, `restart`, `worktree`, `verify`, `merge`, `build start`, `build complete`, `build abort`, PR-only `build update`, `spawn`, `terminate`, `dm`, `timer` and `role resume`. Use [Shared Shop](cookbook.md#shared-shop) for a complete command sequence.

Inspect Builds and agents with `build list [--all]`, `build show [SLUG]`, `agent list [--all]` and `agent show ADDRESS`. All four accept `--json`. Profile supervision is headless. Only the user can open Mission Control separately with `ab --profile PATH ui` on an existing Board.

Profiles exclude general Build updates, `msg pin-summary`, `briefing`, `runner`, `skills` and `tail`. Inspection with `status --checkout` requires a unique binding. Use `status --repo NAME` to select explicitly. A user can repeat `up --handoff-from STATE_DIR` for stopped owners. See the [live recipe](cookbook.md#run-a-board-outside-git).

For standalone work use `ab --profile PATH spawn ROLE --dir DIR [--name QUALIFIER] --prompt TEXT --reply-to CHANNEL [--thread ID]`. Supply a shared channel. Keep the returned address for follow-ups. The user or original creator with spawn permission can run `ab --profile PATH terminate ADDRESS`. The address stays reserved. Build spawn accepts a launch directory independently of the selected change. Reserve name and reply destination flags for standalone assignments.

Use `dm open ADDRESS`, `dm new RUNNER --dir DIR`, `dm list` and `dm archive ADDRESS` as the user. Agents can read and post only to their own DM. Use `timer set --in 5m --note TEXT --target ADDRESS`, `timer list` and `timer cancel ID` for reminders. Managed agents can manage their own timers. Use `role resume ROLE` after investigating an hourly pause, even when that role has no default instance. See the [worked example](cookbook.md#delegate-work-in-plain-folders).

## Named Project Leads

Use `ab build start <id> --project-lead <address>` for explicit delegation. In a checkout check `ab build show <slug>` or the JSON Build field `project_lead_instance_id`. Subtickets inherit the parent assignment unless overridden. In a checkout open one session with `ab director --project-lead <address>`. Target a named runner with `ab runner clear <address>`. Inspect held turns before using `ab build reconcile --role <address> --assume-dead --reason "…"`. Select a responder pin with `ab briefing show --channel <channel>` or `ab briefing set --channel <channel> --clear`.

Use `--source NAME` on ticket operations to select a tracker. A checkout accepts `--source default` on ticket commands and build start. See the [tested two-tracker recipe](cookbook.md#select-one-of-two-trackers).

## Landing named changes

Use `--change NAME` on merge approve, merge complete and PR linkage. An optional global `--repo KEY` must match. A bound assignment selects only its own change.
