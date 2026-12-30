<!-- Vendored from Autobuild and three-way merged on upgrade. Put repository policy in "## Repository Customizations" at the end of ../SKILL.md; change this file only to deliberately change a default. -->

# Migrating from Autobuild 1.x to 2.0

2.0 is a redesign, not an incremental release.
Config keys, skills, the ticket store and the CLI contract all change.
Work through the checklist in order; the first two steps cannot be done after the third.

Examples fenced as `toml-1x` or `sh-1x` show **1.x** syntax that 2.0 rejects or ignores.
Never copy them into a 2.0 repository.

## Checklist

1. **Drain 1.x before upgrading.**
   2.0 cannot read 1.x builds or resume their sessions, so let 1.x finish or stop its work first, with the 1.x install still in place.
   Run its `ab pause --all` (holds queued work, turns intake off and requests pauses on running builds), let running builds land or end them with `ab abort <build>`, then stop the 1.x `ab dispatch` process cleanly (Ctrl-C in its terminal, which drains).
2. **Export tickets before upgrading the package.**
   With the 1.x install still in place, run its `ab ticket export <dir>` to write every ticket (file or hosted source, closed ones included) to a directory outside the repository's ticket store; after the upgrade, `ab ticket import <dir>` reads that archive.
   Never rebuild tickets by looping over `ab ticket show`.
   A repository on the 1.x hosted ticket store (`source = "hosted"`) loses its ticket client as soon as the package is upgraded, so export hosted tickets before upgrading the package.
   If you already upgraded, local file tickets (`source = "file"`) are still on disk and can be imported directly with `ab ticket import .autobuild/tickets`.
3. **Upgrade the package** (for example `npm i -D @defrex/autobuild@<2.0-version>`) and confirm `ab --version`.
4. **Run `ab init`.**
   A 1.x repository has `autobuild.toml`, so it stays a shared setup.
   It is mechanical-first: it creates `.autobuild/board.db`, installs the 2.0 skills (including this guide and checklist) and their baseline, links `.claude/skills/ab-*` when `.claude` exists, and warns about leftover 1.x skills without deleting anything, all before it reads `autobuild.toml`, so it succeeds on a 1.x config.
   It then prints the `ab doctor` report, whose state reads `legacy_1x` until every 1.x artifact is gone.
   From a coding agent, or with `ab init --no-agent` / `--json`, it stops there; in a human terminal it offers a setup agent (`claude`, `codex` or `agy`) that works through this checklist with you.
5. **Audit coupling before editing anything.**
   - Search the repository for code or tests that read `autobuild.toml`; they may assert the 1.x structure.
   - Search **both** `.agents/skills/` and `.claude/skills/` (Claude-only custom skills live there too) and your scripts for 1.x commands: `ab context`, `ab verdict`, `ab artifact put`, `ab observe`, `ab escalate`, `ab ticket search --json` (2.0 prints an object, not an array), `ab wait-on`, `ab hold`, and `--state` / `--labels` on `ab ticket`.
   - Check scripts for `AB_CONTEXT_DIR`, which 2.0 no longer sets; `AB_BUILD` still works.
6. **Rewrite `autobuild.toml`** (and `.autobuild/local.toml`) with the 2.0 schema (see "Config Mapping" below and `config.md`).
   Replace the file rather than patching it key by key.
   Re-run `ab doctor` after each fix: it lists every remaining 1.x key, leftover 1.x skill, 1.x `ab-guide` or `ab-tickets`, `.autobuild/tickets/` directory and legacy GitHub label in one pass, plus missing runner CLIs, adapter problems and Git leftovers, with hints and ready-to-run commands.
   Re-run `ab init` once the config loads, so the `.claude/skills` links follow the configured runners.
7. **Move secrets out of `.env`.**
   2.0 does not load `.env`: export the tokens your adapters and hooks need (such as `GITHUB_TOKEN` or `LINEAR_API_KEY`) in your shell or a direnv `.envrc`.
   `ab doctor` flags (`runners.dotenv`) a `.env` token the environment lacks.
8. **Migrate the skills** (see "Skills" below), including `ab-guide` and `ab-tickets` in both `.agents/skills/` and `.claude/skills/`.
9. **Migrate the tickets** (see "Tickets" below).
10. **Set up the forge** if you land through pull requests (see "Forge" below).
11. **Clean `.ab/` carefully.**
    Remove only known 1.x scratch files (harvest and context JSON files).
    Never wipe `.ab/` blindly: repositories keep their own artifacts there.
    Keep `.ab/.gitignore`.
12. **Clean up 1.x worktrees and credentials.**
    - 1.x build worktrees live under `$XDG_STATE_HOME/autobuild/worktrees/` (default `~/.local/state/autobuild/worktrees/`).
      2.0 places its own build worktrees under the same root (in `<repo>-<hash12>/`), so never `rm -rf` that directory: find the 1.x ones with `git worktree list`, remove each with `git worktree remove <path>`, then run `git worktree prune`.
    - 1.x hosted-service credentials live in `$XDG_CONFIG_HOME/autobuild/credentials` (default `~/.config/autobuild/credentials`) and `.autobuild/accounts/` in the main checkout.
      2.0 uses neither; delete them once nothing on this machine still uses the 1.x hosted service (the user-level file is shared by every repository).
13. **Verify end-to-end.**
    Run `ab status`, `ab doctor` (expect `healthy` with no warnings), `ab skills upgrade --check`, and every `[verify].commands` entry by hand.
    Then start `ab up` and dispatch one small ticket through to merge.

## Config Mapping

| 1.x | 2.0 | Notes |
|---|---|---|
| `baseBranch` | `base_branch` | Keys are `snake_case`. |
| `capacity` | `[runtime].max_concurrent_turns` | Caps specialist turns; Director and Lead turns are uncapped. |
| `[workspace]`, `[accounts.*]`, `[store]`, `[roles.*].account` | Dropped | 2.0 runs installed CLIs locally with your own credentials. |
| `[commands].setup` | `[commands].setup` | Unchanged; runs in each new build worktree. |
| `[commands].<step>` plus `[verify].steps` / `[verify.<name>]` | `[verify].commands` | A flat sequential list. |
| `[verify.<name>].paths`, parallel groups | A wrapper script in `[verify].commands` | See "Path-Scoped and Parallel Verification" in `cookbook.md`. |
| `[verify.acceptance]` (agent verify step) | The `tester` role | Move custom acceptance instructions into `ab-tester` customizations. |
| `[roles.*].runtime` | `[roles.*].runner` | `"antigravity"` becomes `"agy"`. |
| `[roles.plan-review]`, `[roles.code-review]` | `[roles.plan-reviewer]`, `[roles.code-reviewer]` | |
| `[roles.plan]`, `[roles.implement]`, `[roles.reconcile]` | `[roles.planner]`, `[roles.coder]`, `[roles.reconciler]` | |
| `[roles.finalize]` | Dropped | PR conventions go in `ab-coder` or `ab-lead` customizations. |
| `[roles.propose]`, `[roles.harvest]`, `[roles.harvest-review]`, `[roles.judge]`, `[roles.slug]`, `[roles.upgrade]` | Dropped | See "Out-of-Scope Observations" in `cookbook.md`; build slugs come from `ab build start --slug`; `ab skills upgrade --plan` classifies skill changes. Shared Tier 2 and escalations use builds. |
| `[roles.*].sessionBudgetSeconds` | `[runtime].turn_timeout_seconds`, `[runtime].default_turns_budget` | Per turn and per build. |
| `[roles.*].alternates` | `ab runner override`, `[director.fallback]` | |
| `[profiles.<name>]` (per-ticket model routing) | `ab spawn --runner/--model/--arg`, `ab runner override --build <slug>` | Routing policy goes in `ab-lead` / `ab-director` customizations. See "Per-Ticket Model Routing" in `cookbook.md`. |
| `[policy]` | `[runtime].default_turns_budget`, `review_turns_interval`, `ab-lead` customizations | See "Tighter Review and Stall Caps" in `cookbook.md`. |
| `[[merge]]`, `[[landing]]` | `ab-director` customizations, `[forge].merge_policy` | See "Conditional Merge Consent" in `cookbook.md`. |
| `[orchestrator]` | `[director]` | The Director role replaces it. |
| `plugins` | `[hooks.<name>]` commands, `cmd:` runners, `[tickets]` / `[forge]` `command` adapters | |
| `[upgrade]`, `[operator]` | Dropped | Run `ab upgrade` for the binary and `ab skills upgrade` for skills; neither takes configuration. |
| `ticketScanIntervalSeconds` | `[tickets].poll_interval_seconds` | |
| `[[generated]]` | `ab-reconciler` and `ab-coder` customizations | See "Generated File Regeneration" in `cookbook.md`. |
| `[finalize]`, `[pr]` | Dropped | PR conventions go in `ab-coder` or `ab-lead` customizations. |
| `[hooks.<name>]` (`url`, `secretEnv`, `timeoutSeconds`) | `[hooks.<name>]` with `command`, `events`, `timeout_seconds` | `timeoutSeconds` becomes `timeout_seconds`. `url` / `secret_env` are not supported yet (an error): wrap delivery in a `command`, e.g. `curl`; see "Notify Slack" in `cookbook.md`. Event names differ: the 2.0 default filter is `message.escalations`, `briefing.needs_input`, `build.merged`, `build.aborted`, `director.failover`, `director.gave_up`, `build.orphaned`. |
| `forge = "github"` | `[forge] provider = "github"` | A scalar `forge` fails to parse in 2.0. |
| `forge = "local-git"` | Omit `[forge]` | `local` is the default. |
| `[tickets] source = "file"` / `"hosted"` | `source = "local"` (or omit), or `"github"` / `"linear"` / `"command"` | `file` and `hosted` are rejected by validation; import their tickets (see "Tickets"). |
| `[tickets] source = "linear"` | `source = "linear"` + `[tickets.linear]` | Runs the bundled `ab-tickets-linear` adapter. `teamKey` → `[tickets.linear].team_key` (required); `readyState` / `claimedState` / other `*State` keys → `[tickets.linear].state_map` (`backlogState` → `icebox`, `rejectedState` → `closed`). Scope stays the whole team unless `scope_label` is set. |
| `[tickets].url`, `[tickets].dir` | Dropped | Local tickets live in `.autobuild/board.db`. |
| `createLabels`, `readyLabels`, `createAssignee`, `readyAssignee` | `create_labels`, `ready_labels`, `create_assignee`, `ready_assignee` | On `github`, 1.x's default `readyLabels = ["autobuild"]` is 2.0's default `scope_label = "autobuild"`, so it needs no `ready_labels` entry. On `linear`, a 1.x `readyAssignee` email becomes `ready_assignee = "me"` or the user's Linear display name: emails are refused, because ready intake matches display names. |
| `readyState`, `claimedState`, `doneState`, `triageState`, `proposalState`, other state keys | Canonical statuses, `[tickets.github].state_labels`, or `[tickets.linear].state_map` | 1.x's `claimedState = "autobuild:doing"` maps to `state_labels = { in_progress = "doing" }`, or relabel those issues to `autobuild:in-progress`. |
| `.autobuild/local.toml` | `.autobuild/local.toml` with 2.0 keys only | Only the personal keys in `config.md` "Local Overrides" are allowed; `capacity`, `ticketScanIntervalSeconds`, `[accounts]`, `[operator]`, `[upgrade]`, `[profiles]`, `plugins` and `[orchestrator]` are rejected with hints. |

A 1.x file (rejected or warned by 2.0):

```toml-1x
baseBranch = "main"
capacity = 4

[tickets]
source = "file"
readyLabels = ["groomed"]

[[merge]]
from = "node"
mode = "consent"
```

Its 2.0 equivalent, with the merge rule moved into `ab-director` customizations:

```toml
base_branch = "main"

[runtime]
max_concurrent_turns = 4

[tickets]
source = "local"
ready_labels = ["groomed"]
```

## Skills

2.0 installs eight role skills plus `ab-guide` and `ab-tickets`, and other 1.x skill names do not carry over.

| 1.x skill | 2.0 home for its local policy |
|---|---|
| `ab-operate` | `ab-director` |
| `ab-plan` | `ab-planner` |
| `ab-plan-review` | `ab-plan-reviewer` |
| `ab-implement` | `ab-coder` |
| `ab-code-review` | `ab-code-reviewer` |
| `ab-reconcile` | `ab-reconciler` |
| `ab-finalize` | `ab-coder` or `ab-lead` |
| `ab-spec` | `ab-tickets` (its `## Repository Customizations`), `ab-director` and `ab-planner` |
| `ab-tickets` | Replaced by the 2.0 `ab-tickets` (see below) |
| `ab-harvest`, `ab-harvest-review`, `ab-propose`, `ab-judge` | Dropped; see "Out-of-Scope Observations" in `cookbook.md` |
| `ab-guide` | Replaced by the 2.0 `ab-guide` (see below) |
| A custom acceptance skill | `ab-tester` |

1. Compare each leftover 1.x skill that `ab init` warns about with its 1.x baseline under `.agents/skills/.ab-pristine/` to find what the repository customized.
2. Move each customization into the `## Repository Customizations` section of the matching 2.0 skill, rewritten for 2.0 commands.
3. Delete the leftover 1.x skill directories, their `.claude/skills/` entries and their `.agents/skills/.ab-pristine/` entries.
   Keep every 2.0 skill and its baseline.
4. Update custom non-Autobuild skills and scripts for the CLI changes below.
5. Run `ab skills upgrade --check` and expect it to pass.

### Replace a 1.x `ab-guide`

`ab-guide` exists in both versions, so `ab init` never reports it as a leftover; `ab doctor` does (`skills.ab_guide_1x`), recognizing the 1.x `# Autobuild system guide` heading, an `` `ab upgrade` `` mention in its description, or a 1.x-only reference file.
Check **both** discovery roots, `.agents/skills/ab-guide` and `.claude/skills/ab-guide`, and treat what you find as follows.
A guide whose `SKILL.md` matches the 2.0 one apart from your `## Repository Customizations` is current: keep it.

- **`.agents/skills/ab-guide/` with a 1.x `SKILL.md` and no 2.0 baseline.**
  `ab init` keeps the live `SKILL.md`, adds the 2.0 `references/` files, and records a baseline only for the files it wrote.
  Detection then reports `ab-guide` drift, and `ab skills upgrade` reports `SKILL.md` as `conflicted`, because there is no common base to merge from.
  Save any repository policy from the old file, then resolve the conflict by taking the 2.0 text with that policy in `## Repository Customizations`.
  Alternatively, save the policy and run `ab init --overwrite-skills`, which replaces every vendored skill and resets the baseline (so save every other skill's local edits first).
- **A 1.x baseline in `.agents/skills/.ab-pristine/ab-guide/`.**
  It is treated as a stale baseline, and `ab skills upgrade --check` reports its differences as baseline violations (`differs from embedded default`, `extra file`).
  Those violations describe the tree before the upgrade; `ab skills upgrade` itself resolves most of them.
  An unmodified 1.x `SKILL.md` is replaced by the 2.0 one (`adopted`), and a customized one is three-way merged (`merged`, or `conflicted` for you to resolve).
  A 1.x reference file that the 2.0 guide no longer ships is `removed` when the live copy still matches its baseline, or `released` when it was edited: the baseline entry is dropped and the edited live file is left for you to delete or keep.
  Live 1.x files that never had a baseline are not touched; delete them by hand once their policy has moved.
  Run `ab skills upgrade --check` again afterwards; only a `conflicted` file should still need you.
- **A Claude-only `.claude/skills/ab-guide/` (a real directory, not a link).**
  `ab init` and `ab skills upgrade` install the 2.0 guide under `.agents/skills/ab-guide/` but preserve the Claude directory, warning `preserved existing non-symlink .claude/skills/ab-guide`.
  Move any repository policy from it into `## Repository Customizations` in `.agents/skills/ab-guide/SKILL.md`, delete `.claude/skills/ab-guide`, and run `ab init` again so the link is created.
  `ab init --overwrite-skills` also replaces it with the link, but only after you have saved its policy.

### Replace a 1.x `ab-tickets`

`ab-tickets` also exists in both versions, so `ab init` never reports it as a leftover; `ab doctor` does (`skills.ab_tickets_1x`).
It recognizes the 1.x `# /tickets` heading, or a 1.x-only command or path (`ab ticket move`, `ab ticket states`, `ab answer`, `.autobuild/tickets/`) above the `## Repository Customizations` section.
Check **both** discovery roots, `.agents/skills/ab-tickets` and `.claude/skills/ab-tickets`, and treat what you find as for `ab-guide` above.

- **An unmodified 1.x baseline in `.agents/skills/.ab-pristine/ab-tickets/`** is replaced by the 2.0 skill on `ab skills upgrade` (`adopted`).
- **A 1.x `SKILL.md` with no 2.0 baseline** comes up as `ab-tickets` drift and as `conflicted` in `ab skills upgrade`.
  Take the 2.0 text, and move the repository's ticket policy into its `## Repository Customizations`, rewritten for `ab ticket create`, `ab ticket update`, `ab ticket block` and `--status` (2.0 has no ticket state directories).
- **A Claude-only `.claude/skills/ab-tickets/`** is preserved with a warning; move its policy, delete it, and run `ab init` again so the link is created.

`ab init --overwrite-skills` replaces every vendored skill at once, so save every skill's local edits first.

## Tickets

- **Local file tickets (`source = "file"`).**
  Remove `source = "file"` first: validation rejects it before any `ab ticket` command can run.
  Then import the archive from checklist step 2 (or, without one, the 1.x directory itself): run `ab ticket import <dir> --dry-run` (for example `ab ticket import .autobuild/tickets --dry-run`), check the planned statuses and warnings, and run it again without `--dry-run`.
  Import maps the state directories onto 2.0 statuses (`backlog` → `icebox`, `doing` → `in_progress`, `rejected` → `closed`), creates node parents and blockers first, and keeps the 1.x ID in an `Imported from 1.x-file:<id>` footer.
  Comments and issue links are appended to the body; attachments are not migrated (each one is warned about).
  In the 1.x file tracker, a rejected proposal stays in `triage/` with `"rejected"` in its `labels`; import brings it in as `--status closed` automatically, not `triage`.
  `ab ticket import` writes `.autobuild/tickets/id-map.json`, so an interrupted import resumes when re-run.
  Keep `.autobuild/tickets/` as a backup until the team trusts 2.0.
- **GitHub Issues (`source = "github"`).**
  2.0 manages only `autobuild`-labelled issues by default (`scope_label = "autobuild"`), like 1.x, so a 1.x repository upgrades in place; set `scope_label = ""` only to manage every issue.
  1.x claimed issues with `autobuild:doing`, while 2.0 reads in-progress issues by `autobuild:in-progress`: keep 1.x's label with `[tickets.github] state_labels = { in_progress = "doing" }`, or relabel open issues.
  `ab doctor` (and `ab ticket validate`) flags a leftover `autobuild:doing` label and lists the open issues carrying it.
  Pre-create the managed labels so they get tidy colors and descriptions: `autobuild:icebox`, `autobuild:ready`, `autobuild:in-progress`, `priority:urgent`, `priority:high`, `priority:low` and `node`.
  Relabel 1.x state labels, or point `[tickets.github].state_labels` at them; `ab doctor` also warns while open in-scope issues still carry other 1.x labels such as `autobuild:aborted` or `autobuild-link:*`.
  Right after a bulk import, allow GitHub a moment before trusting list counts.
- **Linear (`source = "linear"`).**
  2.0 reads the team in place through the bundled `ab-tickets-linear` adapter; no export or import.
  Move `teamKey` to `[tickets.linear] team_key = "ENG"` and export `LINEAR_API_KEY` (checklist step 7).
  States map by Linear state type (`unstarted` → `ready`, `started` → `in_progress`, `backlog` → `icebox`, …); map 1.x state names that differ through `[tickets.linear].state_map`, e.g. `state_map = { in_progress = "Doing" }`.
  Like 1.x, every issue in the team is managed; set `scope_label` to limit Autobuild to labelled issues.
  Set `ready_assignee` to `"me"` or a Linear display name, never an email.
  `ab ticket validate` checks the key, the team, every `state_map` entry and the assignees.
- **Hosted tickets.** Import the archive you exported with the 1.x `ab ticket export <dir>` in step 2 with `ab ticket import <dir>`. The 1.x export manifest decides each state's 2.0 status.
- **Switching ticket providers** (for example `local` to `github`). Export with the old `[tickets]` configuration, switch the configuration, then import.

```sh
ab ticket import .autobuild/tickets --dry-run
ab ticket import ./tickets-1x-export
ab ticket export ./tickets-export --all
ab ticket import ./tickets-export
```

To file a ticket that never existed in 1.x, use `ab ticket create`:

```sh
ab ticket create "<title>" --body "<body>" --status triage --label <label> --priority low
ab ticket create "<title>" --body "<body>" --status closed
```

## Forge

- Replace `forge = "github"` with a `[forge]` table and pick a `merge_policy`.
- The GitHub adapters ship next to `ab` in the npm package and release archives; a build from source needs them built separately (or `[forge].command` / `[tickets].command` pointed at them).
- Authenticate with `gh auth login` or `GITHUB_TOKEN`, then run `ab doctor`.
  2.0 does not load `.env` (checklist step 7).

```toml
[forge]
provider = "github"
merge_policy = "director"
```

## CLI Changes

| 1.x | 2.0 |
|---|---|
| `ab ticket list --state <s>` | `ab ticket list --status <s>` |
| `ab ticket create --labels a,b` | Repeat `--label a --label b` (`update` takes `--labels a,b`) |
| `ab ticket create --body <file>` | `--body-file <file>` (`--body` is inline text; `--body -` or `--body-file -` reads stdin) |
| `ab --json ticket list` printed an array | It prints an object with a `tickets` array |
| `ab --json ticket search <terms>` printed an array | `ab ticket search "<terms>"` searches every status (narrow with `--status`, `--limit`); `--json` prints an object with a `tickets` array |
| `ab context`, `$AB_CONTEXT_DIR` | `ab build show "$AB_BUILD"` and `ab msg read <build-channel>`; scratch in `.ab/` |
| `ab verdict`, `ab artifact put` | A report posted with `ab msg post <build-channel> "<report>"` |
| `ab observe` | `ab ticket create "<title>" --status triage` |
| `ab escalate` | `ab msg post escalations "<problem>"` |
| `ab hold`, `ab wait-on`, `pause` | Director policy, ticket blockers and `ab build update --blocked` |
| `ab upgrade` (agent-driven) | `ab upgrade` is the 2.0 deterministic binary upgrade (no agent); `ab skills upgrade` merges new skill defaults |
| `ab dispatch` | `ab up` |
| `ab init --validate` | `ab doctor` (`--validate` still works, deprecated) |
| Copying tickets with `ab ticket show` loops | The 1.x `ab ticket export <dir>` before upgrading (checklist step 2), then `ab ticket import <dir>` |

Removed 1.x commands (each fails in 2.0):

```sh-1x
ab ticket list --state ready
ab escalate "flaky test in auth"
ab context
ab observe "flaky test in auth"
ab hold my-build
ab dispatch
```

Their 2.0 replacements:

```sh
ab ticket list --status ready
ab msg post escalations "<problem>"
ab build show <slug>
ab ticket create "<title>" --body "<observation>" --status triage
ab build update --build <slug> --blocked "<reason>"
ab up
```

## Optional Director migration within 2.0

After conversion, treat [roster migration](cookbook.md#migrate-an-existing-director) as a separate choice from upgrading skill text. Run `ab skills upgrade --migrate-roles --plan --json` after starting and stopping the updated supervisor with the old primary. Check equivalence and blockers. If choosing an address, pass the same `--project-lead NAME` on plan and apply. Primary collisions or existing mentions can retain `director`. Resolve private ambiguity locally. A renamed Director keeps a unique compatibility alias. Profile imports require explicit collision-free mappings.

Review, verify and land a shared config change or revert it through review. Keep the personal backup private and use `ab skills upgrade --rollback-roles` for personal recovery. Restart from the owning checkout after applying or reverting and check the old DM and outstanding Builds. Neither operation upgrades your skill tree.
