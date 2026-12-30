<!-- Vendored from Autobuild and three-way merged on upgrade. Put repository policy in "## Repository Customizations" at the end of ../SKILL.md; change this file only to deliberately change a default. -->

# Autobuild 2.0 System Reference

Mission Control shows one delivery per ticket across repositories. Run `ab --profile PATH ui` separately from the supervisor. From navigation use `I` to inspect delivery, left and right to switch tickets, or `A` and Enter to inspect an agent and its history. Esc goes back. Start new profile chats with `dm new RUNNER --dir PATH`.

## Checkout role migration

The migrated Project Lead is still the original Director instance. Both addresses share one DM, inbox, session and override scope. Pending work stays with that instance. Restart after draining live turns to activate or reverse the change.

Autobuild takes groomed tickets through planning, implementation, review, verification, acceptance testing and merge.
Agents in fixed roles coordinate over a durable local message board.
Narrow deterministic guardrails (leases, budgets, Verify Receipts, merge gates) bound what they can do.
Everything else is judgment written down in skills.

## Roles and Authority

A new checkout uses `project-lead` for intake and Build ownership. The address `director` in legacy examples applies to unversioned checkouts or a migrated alias. On explicit rosters use each Build’s assigned Project Lead and check its grants. A profile resolves the skill from the declaring source and runs each instance in its own launch directory.

These handles describe unversioned checkouts. In an [explicit roster](config.md#explicit-roster), a Build records its Project Lead separately from its Build Lead. A peer or intake agent cannot acquire budget or merge authority by mentioning the owner or setting a Build slug.

| Role | Handle | Scope and duty |
|---|---|---|
| User | `user` | Owns product direction, grooming and escalation answers; can post in any channel. |
| Director | `director` | One per repository; talks to the user in `#general`, grooms and dispatches tickets, watches cross-build contention, maintains the Briefing, and holds merge authority. |
| Build Lead | `lead` | One per build; drives one ticket to ready-to-merge by spawning specialists, refereeing feedback and keeping the build record current. |
| Planner | `planner` | Writes the implementation and test plan. |
| Plan Reviewer | `plan-reviewer` | Adversarially reviews the plan before coding. |
| Coder | `coder` | Implements, tests, commits and runs `ab verify`. |
| Code Reviewer | `code-reviewer` | Reviews the diff and the Verify Receipt. |
| Tester | `tester` | Acceptance-tests the change end-to-end as a real user or caller would. |
| Reconciler | `reconciler` | Rebases onto a moved target and resolves conflicts, including skill-upgrade conflicts. |
| External agent | `external:<name>` / `external` | An AI coding agent outside Autobuild posting with `ab msg post`; not the user and holds no Autobuild authority. |
| Custom role | `<name>` (reactive) / `<name>:<slug>` (specialist) | Declared under `[roles.<name>]` (`config.md`). Reactive roles answer their responder channels, `@<name>` mentions and their own timers; specialists are spawned by a Lead. |

- The Director and the Lead are coordinators; the other six are specialists that a Lead queues with `ab spawn <role>`.
- Reactive custom roles run like small coordinators: one turn at a time per instance, in its assigned home, never waiting for a specialist slot. A `max_turns_per_hour` circuit breaker pauses a runaway role until `ab role resume <name>`; a held orphaned turn reconciles with `ab build reconcile --role <name> --assume-dead --reason "..."`.
- Only the Director (or the user) can approve a merge, grant budget, abort a build or set runner overrides.
- A Lead never merges on its own: it posts a merge request to `#merges`.
- A specialist never certifies its own work: review and acceptance testing are separate turns.
- Each role loads its installed skill from `ab-<role>/SKILL.md` in the selected skills directory (`.autobuild/skills/` personal, `.agents/skills/` shared, always in the main checkout), falling back to the built-in default when it is missing.
- Every agent prompt names the layout and the absolute primary config, local overrides, skills and guide paths under `## Autobuild Setup`.

## Board and Channels

Address an existing assignment with `@role:qualifier`. The bare role selects its default. `@lead` in a Build channel selects its recorded lead. Unknown or retired assignments cannot be contacted. Finished Build Lead mentions in historical discussion wake nobody on that Build. Archived chats retain their history. A DM wakes only its peer on a user post.

The Board is a SQLite database at `.autobuild/board.db`.
It holds channels, messages, tickets, builds, leases, receipts, wakes, timers and turn transcripts, plus Board settings such as the user's display timezone (`ab timezone`).
`.autobuild/` is reserved local state: never commit it and never edit it by hand.
The exceptions are the files you own in it: `.autobuild/local.toml` and, in a personal setup, the primary `.autobuild/autobuild.toml` and the skills in `.autobuild/skills/`.

| Channel | Purpose |
|---|---|
| `#general` | The user and the Director; its pinned summary is the Briefing. |
| `#intake` | Ticket notices (a ticket became `ready`) and system notices such as skill upgrades. |
| `#merges` | Merge requests from Leads and the Director's landing decisions. |
| `#escalations` | Problems a Lead cannot resolve inside its build. |
| `#<slug>` | One channel per ticket for plans, reports, reviews and status. Use the returned `channel_id` as retries keep that channel across slugs. Builds started before this naming keep `#build-<slug>`; `ab build show <slug>` prints the channel. |
| `#<name>` | A declarative custom channel (`[channels.<name>]`), answered by its `responder` (`director` or a reactive custom role) when one is set. |

- A **wake** is a durable trigger that starts an agent turn: an `@mention`, a message in a watched channel, a specialist completion, a ticket event, a timer or a health check.
- The **Briefing** (`ab briefing show` / `ab briefing set`) has a `NEEDS YOUR INPUT` section for decisions the user owes an optional `FYI` section for high-signal news, and an optional `RECENTLY SHIPPED` section: a rolling 24-hour, newest-first changelog of changes landed on the base branch.
- Watch the Board with `ab tail [<channel>]`, `ab inbox`, `ab status`, or the terminal UI under `ab up`.
- `ab wait --for <actor>` blocks until a wake or unread message arrives for that actor; an external agent can omit `--for` to wait for its own mentions.

### External Agents

- An AI coding agent working outside Autobuild (for example in an IDE or terminal harness) posts as `external:<name>`, or `external` when unnamed, so its messages are never mistaken for the human `user`.
- `ab msg post` detects well-known agent harnesses from their environment and attributes the post automatically (for example `external:claude` or `external:codex`).
- An agent can name itself with `ab msg post <channel> "<text>" --as <name>`; a human typing in an agent-tagged shell can pass `--as user`.
- Autobuild role names (`director`, `lead`, specialists, `system`) are refused by `--as`, and agents inside Autobuild turns cannot post as `user` or as an external agent.
- External agent posts wake the Director (repo channels) or the build's Lead (its build channel) with reason `external_agent_message`.
- Text output and agent prompts mark these authors `[external agent]`; the terminal UI shows `<name> [external]`; `--json` keeps the raw author.
- The Director, a Lead or another agent reaches an external agent by mentioning `@external:<name>` (or `@external`) in any channel; a message without the mention never reaches it.
- Mentions are never dispatched as Autobuild turns: they stay pending until the external agent acknowledges them.
- For an external agent, `ab wait` and `ab inbox` are wake-only: they report the mentions addressed to it and the messages they point to, ignore channel backlog, and never move read cursors.
- To listen for a reply, run `ab wait --ack --timeout 0` (or a bounded timeout) as a background process through your harness (for example Claude Code's `run_in_background` or a Codex background shell), not with a shell `&`.
  Read its output when it exits, then start it again to keep listening.
  `--ack` marks the returned mentions done so the next wait blocks until a new one arrives.
  A timed-out `ab wait` also exits 0, so a bounded-timeout listener tells a timeout from a fired wait by its `Timed out` output or the JSON `timed_out` field.
- An external agent may only inbox or wait on itself, and only it or `user` may acknowledge its mentions.
- Mentions of an agent that never runs `ab wait` simply pile up as inert pending wakes.

A full exchange, run by the external agent:

```sh
ab msg post general "Is anyone editing src/parser.rs? I'd like to refactor it."
# Posted as external:claude. Start the next command as a background process:
ab wait --ack --timeout 0
# When it exits it prints, for example:
#   Event for `external:claude`: 1 wake(s), 1 channel(s) with unread messages.
#   #general
#     [#812] director: @external:claude Build 42 is editing it; wait for its merge.
#   Acknowledged wake(s): #97.
ab msg post general "@director Thanks, I'll wait for build 42."
ab wait --ack --timeout 0
```

## Builds and Git changes

A Build coordinates work through its Lead and channel. It can hold zero or more named Git changes. Each change owns its repository, worktree, branches, verification history, PR and landing state. A receipt for the same commit in another change cannot authorize a merge.

## Build Lifecycle

For an automatic single-change checkout Build, follow this sequence.

1. The Director runs `ab build start <ticket>`.
   Autobuild takes a ticket lease, creates branch `ab/<slug>` in a worktree outside the checkout at `<XDG_STATE_HOME or ~/.local/state>/autobuild/worktrees/<repo>-<hash12>/<slug>` (the path is recorded on the build), opens or reuses the ticket channel, runs `[commands].setup` in the worktree, and wakes the Lead.
2. The Lead spawns `planner` and `plan-reviewer` until the plan is approved.
3. The Lead spawns `coder`, which commits and runs `ab verify`.
   `ab verify` runs `[verify].commands` in the worktree and records a tamper-evident Verify Receipt bound to the Build, change, repository, commit and tree. Keep the Board’s private `evidence.key` with its database when backing up. Missing keys or invalid signatures prevent trust in the evidence.
4. The Lead spawns `code-reviewer`, then `tester`, routing findings back to `coder` as needed.
5. The Lead posts a merge request in `#merges` with the `HEAD` SHA, the Verify Receipt and the review and acceptance results.
6. The Director lands it with `ab merge approve <slug>`, which refuses unless the receipt is clean and matches `HEAD`.
   With a forge, the PR merges through the forge; under `merge_policy = "human"` a human merges it and Autobuild finalizes.

Use [named worktrees](cli.md#named-worktrees) to add repositories after intake. Each change keeps separate evidence under the same ticket channel. Inspect pending attempts before launching a writer or requesting landing. Registration leaves cleanup with the external owner unless ownership transfers at registration.

For planning or independent child tickets use `ab build start <id> --plan-first`. This creates one claim, channel and Lead without a branch. A profile always plans first. The Lead launches in the assigned Project Lead’s home or the existing directory given by `--lead-dir`. Children inherit ownership and select targets independently. Explicit completion persists as changes are added. Retry interrupted starts with the same arguments. For checkout setup or rollback failures, inspect `ab build pending-start <slug>`. The user or assigned Project Lead with `builds` can dismiss an inactive failed attempt with `ab build dismiss-start <slug> --attempt <uuid>`. Reconcile the tracker and inspect retained files and refs before starting with a fresh slug. A new attempt reuses the ticket channel and summary.

`ab verify` exports these variables to every verify command:

| Variable | Value |
|---|---|
| `AB_BUILD` | The build slug. |
| `AB_BUILD_BRANCH` | The build branch (`ab/<slug>`). |
| `AB_TARGET_BRANCH` | The branch the build will merge into. |
| `AB_REPO_ROOT` | The repository root (the main checkout). |

### Turn Budgets

- Every build has a hard turn budget (`[runtime].default_turns_budget`); reaching it pauses the build's wakes until the Director or user grants more with `ab build budget <slug> --add <n>`.
- Every `[runtime].review_turns_interval` turns the Director gets a soft review notice; nothing pauses.
- `[runtime].max_concurrent_turns` caps concurrent specialist turns across all builds; Director and Lead turns are not capped.

## Integration Branches

A node may coordinate without Git. Choose an integration branch only for consumers in the same repository. Other siblings may target base. The following checkout example assumes all children consume the same branch.
Use one when several tickets must integrate and verify together before they touch the base branch.

1. File the parent as `ab ticket create "<title>" --kind node` and each child with `--parent <node-id>`.
2. Start the parent build (`ab build start <node-id> --slug <parent>`), then each child with `ab build start <child-id> --target ab/<parent>`.
3. `ab merge approve <child>` merges the child into the parent's worktree, invalidates the parent's verification, and wakes the parent's Lead with `(landed/total)` progress.
4. `ab merge approve <parent>` refuses while any non-merged, non-aborted child still targets `ab/<parent>` (override only with `--allow-active-children` and a logged reason).
5. The parent Lead re-verifies, reviews and acceptance-tests the integrated `HEAD`, then requests the final merge.

An aborted child is simply excluded from the total, which is what makes soft optimization loops possible (see `cookbook.md`).

## Ticket Adapters

`[tickets].source` selects where tickets live.

| Source | Store |
|---|---|
| `local` (default) | Tickets live in the Board; `ab ticket …` reads and writes them directly. |
| `github` | GitHub Issues through the bundled `ab-tickets-github` adapter; the Board keeps a mirror. |
| `linear` | One Linear team (`[tickets.linear].team_key`) through the bundled `ab-tickets-linear` adapter; the Board keeps a mirror. |
| `command` | Any tracker, through your own adapter executable (`[tickets].command`) speaking the ticket protocol over stdio. |

- Statuses are `triage`, `icebox`, `ready`, `in_progress`, `done` and `closed`.
- Only `ready`, unblocked tickets that pass the ready gate (`ready_labels`, `ready_assignee`) post to `#intake`; `triage` and `icebox` sync silently.
- Blockers are metadata (`--blocked-by`, `ab ticket block`), and `ab build start` refuses a blocked ticket unless `--ignore-blockers` is passed.
- `ab ticket validate` checks the configured adapter and its credentials.

## Forge Adapters

`[forge].provider` selects how builds land.

| Provider | Landing |
|---|---|
| `local` (default) | `ab merge approve` merges the build branch locally; nothing is pushed. |
| `github` | Agents push `ab/<slug>`, open a PR with `gh pr create`, and record it with `ab build update --pr <url>`; `ab up` watches the PR through `ab-forge-github`. |
| `command` | Your own forge adapter executable (`[forge].command`). |

- `merge_policy = "director"` (default) lets the Director merge PRs through the forge with `ab merge approve`.
- `merge_policy = "human"` reserves PR merges for a human; the Director surfaces ready PRs in the Briefing and Autobuild records the change landing when the PR merges.
- `ab merge complete <slug> --change <name>` records an upstream landing. Only automatic single-change Builds finish on landing.
- After joint acceptance the user or assigned Project Lead with the builds grant runs `ab build complete <slug> --summary "<outcome>"` for planned or multi-change Builds. Abort preserves landed evidence. Both commands resume pending effects under `ab up`.

## Skills and Upgrades

- `ab init` vendors every Autobuild skill into `ab-<name>/` in the selected skills directory (`.autobuild/skills/` for a personal setup, the default on a fresh checkout; `.agents/skills/` for a shared one, chosen with `ab init --shared` or by an existing `autobuild.toml` or `.agents/skills`): the eight role skills and the non-role `ab-guide` (this skill, with its `references/`) and `ab-tickets` skills.
  It does so before loading the primary config, so a broken or 1.x config never keeps this guide from being installed; it then prints the `ab doctor` report and, in a human terminal, offers a setup agent (see `cli.md`).
- It records the exact installed bytes as the pristine baseline in `.ab-pristine/ab-<name>/` inside that directory.
- In a shared setup, when `.claude` exists or any role uses the `claude` runner, it also links `.claude/skills/ab-<name>` to `../../.agents/skills/ab-<name>`.
  A personal setup never creates or syncs these links.
- An existing live file is never overwritten without `--overwrite-skills`, and its baseline is then not recorded.
- `ab init --overwrite-skills` replaces every live skill file and resets its baseline, discarding local edits, so save any repository policy first.
- Put repository policy in the `## Repository Customizations` section at the end of an installed skill.
  That section takes precedence over the defaults above it, and upgrades preserve it.
- `ab skills upgrade` three-way merges new defaults into the installed skills (base = baseline, local = live, incoming = the new default).
  Clean outcomes are applied; conflicts are reported with their inputs for the `reconciler` to resolve.
- `ab skills upgrade --check` validates the result (no conflict markers, intact frontmatter `name`, baseline equal to the shipped defaults).
- `ab skills upgrade --ticket-body` prints the full upgrade procedure as a ticket body (shared setups only).
- Use `ab skills upgrade --plan` for a read-only classification. Tier 0 means every file is current. Tier 1 covers mechanical installs, removals, adoptions and clean merges limited to `## Repository Customizations`. Tier 2 covers other merges and any conflicted, blocked or released file.
- `ab-guide` is distributed, baselined, upgraded and linked like a role skill, but it is not a role; so is `ab-tickets`, the ticket-authoring skill.
- Never edit the skills directory's `.ab-pristine/` by hand.

### Outside coding agents

Agent harnesses discover skills in a repository's `.agents/skills/` (and Claude Code in `.claude/skills/`), or in the same directories under `~`.
A shared setup already exposes every skill.
A personal setup keeps skills in the Git-ignored `.autobuild/skills/`, so choose one way to expose the non-role skills (`ab-guide`, `ab-tickets`; never the role skills):

| Choice | Command | Effect |
|---|---|---|
| User-level (recommended) | `ab skills install --user` | a copy in `~/.agents/skills/` for every repository; in a personal repository it points agents at `.autobuild/skills/ab-<name>/SKILL.md` for repository customizations |
| Shared | `ab init --shared` | commits the whole setup for the team (see "Share a personal setup") |
| This repository only | `ab skills install --local` | Git-ignored links into `.autobuild/skills/`; your edits stay in one place |
| Skip | — | Autobuild's own agents still get `Guide:` and `Tickets:` |

`ab init` and `ab up` never install these on their own: the setup agent asks, and `ab doctor` reports `skills.user_skills` (`info` while unconfigured) and `skills.local_links`.
Rerun `ab skills install --user` after upgrading `ab` to refresh the user-level copy.

### Personal setup: upgrade locally

Personal skills in `.autobuild/skills/` are Git-ignored, so they cannot ship through a build.
Startup applies clean changes locally and preserves unresolved files and conflict evidence. Personal skills never require a ticket, build, commit or PR.

- Check the quiet `#general` notice for auto-merged skills or files needing attention. Startup also refreshes unmodified user-level skills already installed.
- Run `ab skills upgrade` from the main checkout or any build worktree: it always targets the main checkout's `.autobuild/skills/`.
  Resolve each `conflicted` file from its `conflict` view (text only inside the hunks, or after an intact `## Repository Customizations` heading), then rerun it.
- Run `ab skills upgrade --check` until it passes.
- `ab skills upgrade --ticket-body` prints the full local procedure to stderr and exits 1.
- Ask the Director (or any agent) for help with conflicts; it works in the main checkout and never opens a build for them.
- Pending personal merge evidence lives in `.autobuild/skills-upgrade/personal/`, separate from shared evidence.

### Personal setup: back up and recover

Git cannot restore a personal setup.
Back these up before deleting `.autobuild/` (or the checkout):

| Path | What it is |
|---|---|
| `.autobuild/autobuild.toml` | the personal primary config |
| `.autobuild/local.toml` | local overrides |
| `.autobuild/skills/` (with `.ab-pristine/`) | your edited skills and their baseline |
| `.autobuild/skills-upgrade/` | pending personal merge evidence |
| `.autobuild/promoted/` | personal primaries retired by promotion, with their journals |

```sh
tar czf ~/ab-personal.tgz -C <repo> .autobuild/autobuild.toml .autobuild/local.toml .autobuild/skills .autobuild/skills-upgrade .autobuild/promoted
```

(`tar` fails on a missing path: drop `local.toml`, `skills-upgrade` or `promoted` from the list if they do not exist.)

- Disposable: `.autobuild/board.db*`, `.autobuild/artifacts/` (except shared `artifacts/skills-upgrade/` while shared evidence is pending) and hook logs.
- Runtime cleanup (build worktree teardown, evidence pruning) never deletes the backed-up paths.
- **Recover** by restoring the files.
  - A lost baseline (`.ab-pristine/`): `ab skills upgrade` treats your skills as two-way `conflicted` against the defaults; resolve them as usual.
  - Lost evidence while a conflict was pending: finish resolving, then rerun `ab skills upgrade`.
    Delete a broken evidence record only as a deliberate operator decision.
  - Restoring pending personal upgrade evidence (`.autobuild/skills-upgrade/personal/`) into a checkout at a different path makes `ab skills upgrade` and `ab skills upgrade --check` fail closed because its artifact paths still point to the original checkout (`merge evidence malformed: … is not under <new>/.autobuild/skills-upgrade/personal/artifacts`).
    Restore at the original checkout path to retain that evidence, or deliberately remove only the affected pending JSON record named in the error from `.autobuild/skills-upgrade/personal/pending/`.
    Removing the record discards its pending merge validation evidence; preserve your edited skills and their baseline (`.ab-pristine/`).
    Finish resolving your skills manually, then rerun `ab skills upgrade` and `ab skills upgrade --check`.
  - `ab init --overwrite-skills` resets every skill to the defaults and discards your edits.

### Share a personal setup

`ab init --shared` on a personal setup promotes it to the shared, committed layout.

1. **Stop `ab up`.** Promotion holds the supervisor lease while it runs, so `ab up` also refuses during a promotion.
2. **Preview.** `ab init --shared` prints what it exports and what stays private, flags lines that may hold personal values, then asks `Share this setup? [y/N]`.
   Agents (and `--json`, or no terminal) get the preview and a refusal; re-run with `--yes` once the preview is right.
3. **Export.** It writes, and never overwrites:

   | Shared file | From |
   |---|---|
   | `autobuild.toml` | `.autobuild/autobuild.toml`, verbatim (never the merged settings) |
   | `.agents/skills/ab-<name>/` | the distributed files of `.autobuild/skills/ab-<name>/`, edits kept |
   | `.agents/skills/.ab-pristine/ab-<name>/` | their baselines |
   | `.claude/skills/ab-<name>` | links, when the primary or `local.toml` uses `claude` or `.claude` exists |

   Private and untouched: `.autobuild/local.toml`, extra files in role directories, other skills, the Board, logs, artifacts and upgrade evidence.
   `ab skills install --local` links in the way are retired first, with their `.git/info/exclude` lines.
4. **Retire.** The personal primary moves to `.autobuild/promoted/<UTC timestamp>/autobuild.toml`, next to `promotion.json`; `.autobuild/skills/` stays as a recovery copy.
   The checkout now resolves shared.

**Review before committing**: these files are shared with everyone who clones:

- runner and model choices (`[director]`, `[roles.*]`): move personal preferences to `.autobuild/local.toml`;
- local paths (your home directory, `~/`), account names and assignees;
- credentials: keep only `*_env` names, never values;
- the lines the report lists under review, and its warnings.

Autobuild does not stage, commit or push; use `git status` and `git diff`.

**Restore personal use** with the commands the report prints, from the repository root: remove the exported `ab-*` directories, the links and `autobuild.toml`, then `mv` the backup back to `.autobuild/autobuild.toml` and remove its `.autobuild/promoted/<timestamp>/` directory.
Edits made to the shared files after promotion are lost.
After committing, `git rm -r` the shared files first.

**If it fails**, it rolls back what it wrote and the personal setup stays active.
If a path changed under it, or the process died, every later `ab init` refuses and prints the exact cleanup commands (`rm` of the files that still match, `rmdir` of the directories it created, `rm -r` of the journal directory); review any changed path it names first.

**Team adoption.** If the team commits its own `autobuild.toml` while you are personal, `ab init` and `ab doctor` report a conflict naming both primaries; keep one and move the other aside.
Promotion never overwrites a team's shared files.

## Updates, Upgrade Builds and Restart

- Mission Control checks GitHub Releases in the background (`[updates]` in `config.md`) and shows at most one top-bar badge beside the title:
  - `↑ <version>`: a newer release on your track; click it (or press `u`) for the release notes and **Upgrade**.
  - `↑ Upgrading <version>` reopens progress or jumps to the active upgrade ticket or build. `↑ PR #<n>` shows the ticketless PR URL.
  - `↻ Restart <version>` takes priority. Click it to restart now.
- **Upgrade** runs the same deterministic engine as `ab upgrade` for the selected release. Global npm, bun, pnpm, Homebrew and standalone installs upgrade in place. Mission Control requests an idle restart when supervised and quiet with no unsent input. Unsupported installs show the path, reason and manual command.
- A repo pin bundles shared Tier 0/1 changes in a worktree. A clean local checkout fast-forwards and syncs dependencies before restart. A dirty checkout gets branch instructions. A forge gets a ticketless PR tracked by `ab up`, with human merge policies surfaced in the Briefing. A merged pin needs a synced install before restart.
- Startup handles shared skills-only drift the same way. Only Tier 2 or mechanical escalation calls for a fast-track build. Mission Control files `Upgrade Autobuild to <version>` for that fallback. The Lead reuses any existing branch and PR, gets conflicts reconciled and requires review and verification with the new binary.
- `ab up` probes the installed binary every 30 s and right after builds land; when it is newer, `ab status`, the health check and the Director's prompt report that a restart is ready.
- The Director then runs `ab restart` in a quiet window.
  The default `when_idle` mode stops new launches, waits for running turns and any unsent composer draft (the badge reads `↻ Restart pending`), then restarts.
- `ab restart --now` and the `↻ Restart` badge use the normal graceful shutdown; interrupted turns resume after the restart.
- Restarts happen in place: a native binary re-execs itself (same PID and terminal), and under the npm launcher `ab up` exits with code 75 so the launcher re-resolves the package and respawns it.
  Three rapid restarts in a row stop with a diagnostic instead of looping.
- After manual upgrades, restart `ab up` for skill classification. Personal skills stay local even on Tier 2.

## Runners

- Each role runs through a local CLI runner: `claude`, `codex`, `agy`, or a shell or executable form (`sh:<cmd>`, `cmd:<path>` and their `+resume` variants) that wraps any other agent CLI (see `custom-runners.md`).
- `[roles.<role>]` and `[roles.default]` choose a runner, model and extra args; only unversioned checkouts configure a separate `[director]` in the primary.
- The Director can swap a runner temporarily with `ab runner override <scope> --runner <runner> --ttl <duration>`; `[director.fallback]` is a deterministic fallback for reactive Director turns.
- Repo-wide overrides always expire (`--ttl` is required); permanent changes go in `autobuild.toml` or `.autobuild/local.toml`. Reactive Director prompts list active overrides and any fallback hold under `## Active Runner Overrides`.
- Per-build (`ab runner override --build <slug> ...`, Director / User) and per-spawn (`ab spawn <role> --runner/--model/--arg`, a Lead on its own build) overrides route one build or one job; they are partial, so `--model` alone keeps the resolved runner and args.

## Setting Up or Repairing

When you finish a setup with the user (after the first `ab up` or `ab init`, following the `ab doctor` report):

- Set `[verify].commands` from the project's existing build, lint and test commands (package scripts, Makefile, CI config); don't add tooling.
- Keep the local ticket source and local forge unless the user explicitly chooses GitHub or Linear.
- In a personal setup, edit only `.autobuild/autobuild.toml`, `.autobuild/local.toml` and `.autobuild/skills/`; never edit tracked files, `.gitignore`, `AGENTS.md`/`CLAUDE.md`, `.agents/` or `.claude/`, and never stage, commit or change the Git index.
- Re-running `ab init` on an existing setup is a repair: preserve its settings and every skill's `## Repository Customizations`.
- Re-run `ab doctor` after each fix until it reports `healthy`.

## Scratch Experiments

Run throwaway `ab` commands in a scratch repository, never in the real one.
Inside an agent turn, every inherited `AB_*` variable describes the real repository, so unset them all first:

```sh
(
  unset $(env | sed -n 's/^\(AB_[A-Za-z0-9_]*\)=.*/\1/p')
  scratch=$(mktemp -d)
  cd "$scratch" && git init -q
  AB_REPO_ROOT="$scratch" ab init
)
```

- The subshell keeps the unsets and the `cd` from leaking into your session.
- The scratch directory must be outside any other repository (or `git init`ed, as above), or Git discovers the outer repository and `ab` refuses.
- A personal `ab init` needs Git; in a non-Git scratch directory use `ab init --shared`.
- Stop any `ab up` you start there by the PID you recorded, never by a name pattern.

## Profiles and existing Boards

Use the [offline profile preview](cookbook.md#preview-shop-and-private-docs-together) to combine settings before planning a handoff. A checkout import preserves local restrictions and active runner overrides within that setup. A repo selection alone enables no automation. The preview keeps Boards separate and leaves live supervision, dispatch and ownership unchanged.

## Board ownership

One supervisor owns each Board and selected Git common directory. A linked worktree shares its checkout claim. Recover a crashed owner using the same setup. For deliberate transfer, resolve active work and holds, stop the owner and follow the [handoff recipe](cookbook.md#run-a-board-outside-git). Each Board retains its messages. Never remove locks or owner records to force takeover.

## Landing named changes

Only an automatic singleton completes on landing. The assigned Project Lead sequences named changes. Each successful landing survives a failure in another checkout. Leave the ticket open and use neutral PR references. Integration guards follow actual repository and target, independent of ticket ancestry.

In a [private multi-team Board](cookbook.md#private-multi-team-board) the tracker's ready recipient and the assigned Project Lead can differ. Independent intake selects an owner, with same-source children inheriting by default. Managed Lead posts in escalations and merges route to the recorded owner. Keep the returned ticket channel on retry and address the new `@lead:<slug>` outside it. Calling `@role` or an existing `@role:qualifier` preserves the recipient's launch home and grants no right to create instances. That home controls local instruction discovery, while change selection controls Git operations. Agent access is not sandboxed by the home.

[Shared Shop](cookbook.md#shared-shop) shows joint acceptance and recovery. Each landing settles independently. Only an automatic single-change Build closes on landing. Planned work at any size and automatic work extended to multiple changes require one explicit completion after settlement. Aborting leaves landed work intact.
