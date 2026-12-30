<!-- Vendored from Autobuild and three-way merged on upgrade. Put repository policy in "## Repository Customizations" at the end of ../SKILL.md; change this file only to deliberately change a default. -->

# Cookbook: Frequent Approaches

## Migrate an existing Director

Start the updated `ab up` once with the old primary to pin settings. Stop it cleanly. For shared setups work in a linked upgrade worktree. For personal setups the ignored main checkout is always the destination. Finish any separate three-way skill upgrade before proceeding.

```sh
ab skills upgrade --check
ab skills upgrade --migrate-roles --plan --json
ab skills upgrade --migrate-roles
```

Check `equivalent`, the chosen address and any blockers before applying. Resolve private structural overrides locally. If the proposed address is unsuitable, repeat plan and apply with `--project-lead director`. Review the shared primary diff, verify and land it. Keep local values out of commits. Start `ab up` from the owning checkout. In another terminal check the preferred address and open the existing conversation. The commands below assume the default migration from `director` to `project-lead`. If you retained `director`, skip the second open. For a custom rename substitute the chosen address.

```sh
ab status
ab dm open director
ab dm open project-lead
```

With the default rename, both commands print the same channel ID. If activation was deferred, drain live work and restart again. For personal recovery retry the apply command or use `ab skills upgrade --rollback-roles`. If the primary or private journal has diverged, stop and inspect both before retrying. For shared recovery land a reviewed revert. Restart to restore the old address.

Autobuild 1.x hard-coded many policies as config tables and commands.
Autobuild 2.0 keeps core small and puts policy in skills, so a repository changes behavior by editing an installed skill or adding a small script.
Each recipe names the 1.x feature, the 2.0 approach, where it lives, and an example.

Customization examples go in the `## Repository Customizations` section at the end of the named installed skill (`ab-<role>/SKILL.md` in the selected skills directory: `.autobuild/skills/` personal, `.agents/skills/` shared).
That section takes precedence over the defaults above it, and `ab skills upgrade` preserves it.
In a shared setup, commit the change like any other repository policy; personal skills stay uncommitted.

## Conditional Merge Consent, Protected Paths and Holds

- **1.x feature:** `[[merge]]` rules (`mode = "consent"` per source), protected paths, and `ab hold`.
- **2.0 approach:** The Director holds merge authority, so consent rules and holds are Director policy.
  With a forge, `[forge].merge_policy = "human"` reserves every PR merge for a human.
- **Where:** `ab-director` customizations, plus `[forge].merge_policy`.

```markdown
- **Integration branches need consent.**
  Never `ab merge approve` a build whose ticket has `kind = node` until the user approves it in `#general`.
  Add `NEEDS YOUR INPUT: <slug> — integration branch ready to land` to the Briefing and wait.
- **Protected paths need consent.**
  Before approving, run `git diff --name-only <target>...ab/<slug>`.
  If any path is under `migrations/` or `infra/`, ask the user in the Briefing first.
- **Holds.**
  When the user says "hold <slug>", run `ab build update --build <slug> --blocked "held by user: <reason>"` and approve nothing for it until they lift the hold.
  Then run `ab build update --build <slug> --unblock`.
```

To hold a ticket that has not started yet, block it on another ticket:

```sh
ab ticket block <id> --by <id>
```

## Generated File Regeneration

- **1.x feature:** `[[generated]]` tables (`paths` plus a regeneration `command`).
- **2.0 approach:** Tell the agents that touch conflicts and code how to regenerate instead of hand-merging generated files.
- **Where:** `ab-reconciler` and `ab-coder` customizations.

```markdown
- **Generated files.**
  Never hand-edit or hand-merge files under `src/generated/`.
  On a conflict there, take either side, run `npm run codegen`, and commit the regenerated output.
  Run `npm run codegen` after changing any schema file, and commit the output in the same commit.
```

## Path-Scoped and Parallel Verification

- **1.x feature:** `[verify.<step>].paths` globs and parallel verify groups.
- **2.0 approach:** `[verify].commands` is a flat, sequential list.
  Wrap slow or path-specific checks in a script that decides for itself whether to run, and runs independent checks in parallel.
  `ab verify` exports `AB_TARGET_BRANCH` and `AB_BUILD_BRANCH`, so the script can diff against the branch the build will land on, including an integration branch.
- **Where:** a script in the repository, listed in `[verify].commands`.

```toml
[verify]
commands = [
  "npm test",
  "./scripts/verify-if-changed.sh",
]
```

```sh
#!/bin/sh
# Run the desktop checks only when the build changes desktop code; run them in parallel.
set -eu
base="${AB_TARGET_BRANCH:-main}"
if git diff --quiet "$base"...HEAD -- apps/desktop/; then
  echo "no apps/desktop changes against $base; skipping desktop checks"
  exit 0
fi
cd apps/desktop
npm run check &
check_pid=$!
npm test &
test_pid=$!
status=0
wait "$check_pid" || status=1
wait "$test_pid" || status=1
exit "$status"
```

- Keep the script's exit status honest: a skipped check exits 0, any failed check exits non-zero.
- Verification runs in the build worktree and requires a clean tree before and after, so write scratch output outside the tree (or to an ignored directory).

## Out-of-Scope Observations and Follow-Up Harvesting

- **1.x feature:** `ab observe` and the `ab-harvest` skill.
- **2.0 approach:** Any agent files a follow-up directly as a `triage` ticket, which syncs silently and never wakes the Director.
  The Director grooms `triage` in batches.
- **Where:** `ab-coder`, `ab-code-reviewer` or `ab-tester` customizations for when to file, and `ab-director` customizations for how to groom.

```sh
ab ticket create "<title>" --body "<what was observed, where, and why it is out of scope>" --status triage
```

```markdown
- **Grooming.**
  When the user asks for grooming, or the ready queue is empty, review `ab ticket list --status triage`.
  Close duplicates and noise with `ab ticket update <id> --status closed`, park ideas with `--status icebox`, and promote groomed tickets to `ready`.
```

## Open-PR Backpressure

- **1.x feature:** `policy.maxOpenPrs`.
- **2.0 approach:** The Director decides when to start builds, so backpressure is a dispatch rule.
- **Where:** `ab-director` customizations.

```markdown
- **Open-PR cap.**
  Before `ab build start`, run `ab status` and count builds that are `ready_to_merge` or have a linked open PR.
  If there are 3 or more, do not start another build; note the wait in the Briefing only if the user asked for throughput.
```

## PR Templates, Issue-Closing Links and Post-PR Checks

- **1.x feature:** `[finalize]` steps, `[pr]` body rendering, and `issueLinks`.
- **2.0 approach:** Agents open PRs themselves with `gh pr create` and record them with `ab build update --pr <url>`, so PR conventions are instructions to those agents.
- **Where:** `ab-coder` (or `ab-lead`, if the Lead opens PRs) customizations.

```markdown
- **Pull requests.**
  Use `.github/pull_request_template.md` as the body and fill in every section.
  Use a neutral reference such as `Refs #<issue>` for an intermediate PR.
  After `gh pr create`, run `ab build update --pr <url>`, then wait for CI with `gh pr checks <url> --watch` and fix any failure before reporting.
```

## Ticket Standard Enforcement and Grooming

- **1.x feature:** the `ab-spec` and `ab-tickets` skills and automatic bouncing of under-specified tickets.
- **2.0 approach:** The `ab-tickets` skill says what every ticket needs; a repository's own standard goes in its customizations.
  The Director applies that standard before dispatch and the planner before planning.
  A ticket that fails goes back to `triage` with a note saying what is missing.
- **Where:** the standard in `ab-tickets` customizations; enforcement in `ab-director` and `ab-planner` customizations, which point at it.

```markdown
- **Ticket standard.**
  A ticket is ready only if it names the hat (product or repository), has testable acceptance criteria, and lists what is out of scope.
```

```markdown
- **Enforce the ticket standard.**
  Apply the ticket standard in `ab-tickets`'s `## Repository Customizations` before you start or plan a ticket.
  If something is missing, post what is missing and move it back with `ab ticket update <id> --status triage`.
```

```sh
ab ticket update <id> --status triage
```

## Tighter Review and Stall Caps

- **1.x feature:** `[policy]` limits (`stallRounds`, `maxReviewRounds`, `maxVerifyAttempts`, `maxReconcileAttempts`).
- **2.0 approach:** Core keeps one hard backstop (the per-build turn budget) and a soft Director review notice.
  Finer caps are Lead judgment.
- **Where:** `[runtime]` for the backstop, and `ab-lead` customizations for the caps.

```toml
[runtime]
default_turns_budget = 60
review_turns_interval = 20
```

```markdown
- **Review rounds.**
  After 3 rounds of `code-reviewer` findings on the same build, stop and escalate to `@director` in `#escalations` with the open findings.
- **Verify attempts.**
  If `ab verify` fails 3 times for the same cause, escalate instead of retrying.
```

The Director extends a paused build with:

```sh
ab build budget <slug> --add 25
```

## Per-Ticket Model Routing

- **1.x feature:** declarative `[profiles.<name>]` tables in `autobuild.toml` that picked runners and models per ticket.
- **2.0 approach:** the primary config is the default policy.
  Agents apply routing rules with per-spawn flags (`ab spawn <role> --model ...`) or per-build overrides (`ab runner override --build <slug> ...`).
  The rules themselves live in skills.
- **Where:** `ab-lead` customizations for per-job routing, `ab-director` customizations for whole-build routing.

```markdown
- **Model routing.**
  For tickets labelled `docs`, spawn `coder` with `--model <cheap-model>`.
  For changes touching `src/board/`, spawn `code-reviewer` with `--runner codex --model <model>` for a second vendor's opinion.
  Restate `--runner` when re-spawning an interrupted job you routed, because new flags replace the old override.
```

```sh
ab spawn coder --prompt "<assignment>" --model <model>
ab runner override --build <slug> default --model <model> --reason "<why>"
```

- `--model` alone keeps the runner and args that would otherwise resolve.
- A different `--runner` drops inherited model and args, so pass any `--model` or `--arg` it needs.
- `ab runner list --build <slug>` shows what routes a build, including running jobs' launched runner.

## Mid-Build Waits and Steering

- **1.x feature:** `ab wait-on`, `pause`, `reopen`, `priority` and `restack`.
- **2.0 approach:** Blockers are ticket metadata, priorities are ticket fields, and steering is a message on the Board.
- **Where:** the Board itself; add `ab-lead` or `ab-director` customizations only for repository-specific habits.

```sh
ab ticket block <id> --by <id>
ab ticket unblock <id> --by <id>
ab ticket update <id> --priority urgent
ab ticket update <id> --status ready
ab build update --blocked "<waiting on what>"
ab build update --unblock
ab msg post <slug> "@lead:<slug> <steering instruction>"   # older builds: build-<slug>
ab timer set --in 30m --note "<what to check>"
```

- Steer a running build by posting to the channel returned by intake with an `@lead:<slug>` mention, or ask the Director in `#general`.
- Reopen finished work by moving its ticket back to `ready` (or filing a follow-up).
- A Lead waiting on something external sets a timer instead of polling.
- Coordinators see their pending timers under `## Pending Timers` and cancel a check-in (`ab timer cancel <id>`) once its reason resolves.

## Notify Slack (or a Desktop) on Escalations and Merges

- **1.x feature:** `[hooks]` webhook notifications (`url`, `secretEnv`).
- **2.0 approach:** A `[hooks.<name>]` command reads the event envelope from stdin and delivers it however you like.
  There is no built-in `url` delivery yet, so wrap the webhook in a script.
- **Where:** `[hooks.<name>]` in the primary config (or `.autobuild/local.toml` for a hook only this checkout runs), plus a script in the repository.

```toml
[hooks.notify]
command = "./scripts/notify.sh"
events = ["message.escalations", "briefing.needs_input", "build.merged", "build.aborted"]
```

```sh
#!/bin/sh
# Post one Autobuild event (envelope JSON on stdin) to a chat webhook that accepts {"text": ...}.
set -eu
: "${NOTIFY_WEBHOOK_URL:?NOTIFY_WEBHOOK_URL is not set}"
jq -c '{text: ("*" + .title + "*" + (if .data.body then "\n" + .data.body[0:1500] else "" end))}' |
  curl -fsS --max-time 20 -H 'Content-Type: application/json' --data-binary @- "$NOTIFY_WEBHOOK_URL"
```

A desktop notification needs no script:

```toml-local
[hooks.desktop]
command = 'notify-send "Autobuild" "$(jq -r .title)"'
events = ["message.escalations", "briefing.needs_input"]
```

- Keep the webhook URL in the environment `ab up` runs in, never in committed config; hooks inherit that environment.
- Exit non-zero when delivery fails (`curl -f`): Autobuild retries the same event with backoff, and posts to `#escalations` if the hook keeps failing.
- Delivery is at least once, so a chat may occasionally see a duplicate; deduplicate on `seq` if that matters.
- Omit `events` for the default attention filter (see `config.md`), and check health and the log path with `ab status`.

## Soft Optimization Loops

- **1.x feature:** optimization nodes (an objective block, automatically proposed attempts, paired measurement and a landing gate).
- **2.0 approach:** An ordinary integration branch whose node ticket states the optimization criteria.
  Candidate attempts are child builds.
  The node's Lead measures each candidate against the node branch and accepts only improvements; the rest are aborted with a rationale.
- **Where:** the node ticket body for the objective, plus `ab-lead` and `ab-director` customizations for the protocol.

1. File the node with its criteria in the body: the metric command, the direction, the minimum gain that beats noise, the candidate budget and the stop condition.
2. File each candidate as a child, describing one strategy to try.
3. The Director starts the node build, then each candidate with `--target ab/<node-slug>`.
4. When a candidate is verified, its Lead runs the metric command on its `HEAD` and on the node branch, and posts both numbers to the node's build channel mentioning `@lead:<node-slug>`.
5. The node's Lead accepts or rejects it against the criteria and says so in `#merges`.
   The Director runs `ab merge approve <child>` for an accepted candidate and `ab build abort <child> --reason "<rationale>"` for a rejected one.
   Aborting resets the candidate's ticket to `ready`, so the Director also closes it with `ab ticket update <child-id> --status closed` to keep the rejected strategy from being dispatched again.
6. Landing a candidate invalidates the node's verification, so later candidates are measured against the improved branch.
7. When the stop condition holds, the node's Lead re-verifies and requests the final merge as usual.

```sh
ab ticket create "Optimize cold start" --body "<metric command, direction, minimum gain, budget, stop condition>" --kind node
ab ticket create "Cold start: lazy-load plugins" --body "<strategy>" --parent <id>
ab build start <id> --slug cold-start
ab build start <id> --target ab/cold-start
ab build abort <slug> --reason "<measured result and why it was rejected>"
ab ticket update <id> --status closed
```

```markdown
- **Optimization nodes.**
  For a node whose body states optimization criteria, measure every candidate child with the stated metric command on both the candidate `HEAD` and the node branch, in the same environment, at least twice each.
  Accept a candidate only if it beats the node branch by the stated minimum gain; otherwise ask the Director to abort it with the measured numbers.
  Stop proposing candidates when the budget is spent or the stop condition holds.
```

- Measure with a harness the candidates do not change, or the comparison is meaningless.
- If two identical runs disagree by more than the gain you care about, fix the noise before optimizing.
- An aborted child does not count toward the node's `(landed/total)` progress and does not block the node's final merge.

## Tuning Autonomy and Escalation Thresholds

- **Default behavior:** `ab-director` uses a four-tier escalation ladder (decide silently → decide & log `FYI` → 10-minute time-boxed check-in → hard block), and `ab-planner` / `ab-lead` resolve reversible ticket and architecture details from repository docs and established principles.
- **2.0 approach:** Dial autonomy down (more human oversight, longer or disabled auto-proceed windows, stricter hard-block domains) or up (longer unattended horizons) in skill customizations rather than config flags.
- **Where:** `ab-director` customizations (and `ab-lead` / `ab-planner` customizations if you want tighter escalation inside builds).

Tighter human oversight (longer window or no auto-proceed, plus domain-specific hard blocks):

```markdown
- **No auto-proceed.**
  Never auto-proceed after a timer on `NEEDS YOUR INPUT` items; treat Tier 3 check-ins as Tier 4 hard blocks and wait for a user reply.
- **Hard-block domains.**
  Always treat public CLI flag changes, database schema migrations, and auth or permission changes as Tier 4 hard blocks, even when a reversible default exists.
```

Longer check-in window while keeping time-boxed defaults:

```markdown
- **Longer check-in window.**
  Use a 30-minute window (`--in 30m`) instead of 10 minutes for Tier 3 time-boxed check-ins.
```

Higher autonomy for long unattended runs:

```markdown
- **Unattended mode.**
  Treat reversible product and UX judgment calls as Tier 2 (decide & log `FYI`) instead of Tier 3; reserve Tier 3 (10m time-boxed check-in) for medium-risk architectural or API choices.
```

Time-boxed check-in timers use `#escalations` so fired notices do not clutter `#general`:

```sh
ab timer set --in 30m --channel escalations --note "Auto-proceed <slug>: <choice> if user has not replied"
ab timer cancel <id>
```

## Preview Shop and private Docs together

Use a private directory with three main Git checkouts named `api`, `web` and `docs`, plus plain folders `shop` and `admin`. Keep credentials in the existing Docs local overlay. For this example Docs already has a personal `.autobuild/autobuild.toml` with an unversioned Director. A shared primary works too.

Save this portable team document as `shop/team.toml`.

```toml-profile
role_version = 1
[roles.boss]
kind = "project-lead"
home = "."
skill = "director"
[channels.alerts]
responder = "boss"
[schedules.review]
cron = "0 9 * * *"
channel = "alerts"
message = "Review the open changes"
[hooks.audit]
command = "echo observed"
[trackers.issues]
source = "github"
github.repo = "shop/issues"
[repos.api]
tracker = "issues"
base_branch = "stable"
verify.commands = ["./check-api"]
forge.provider = "github"
forge.github.repo = "shop/api"
forge.merge_policy = "human"
[repos.web]
tracker = "issues"
verify.commands = ["./check-web"]
```

Save this machine-local file as `profile.toml` beside the directories.

```toml-profile
profile_version = 1
state_dir = "personal-state"
[checkouts]
shop-api = "api"
shop-web = "web"
docs = "docs"
[imports.shop]
file = "shop/team.toml"
repos = { api = "shop-api", web = "shop-web" }
trackers = { issues = "shop" }
[imports.docs]
checkout = "docs"
repos = { default = "docs" }
trackers = { default = "docs" }
```

From any directory run `ab doctor --profile /absolute/path/to/profile.toml --json`. Expect `ok = true`, three repos, two trackers, empty roles, channels, schedules and hooks. Both Shop repos use tracker `shop`. Inspect `origins["repos.shop-api.verify.commands"]` for the team file and API execution base.

To preview automation, append these lines to the profile.

```toml-profile
roles = { director = "docs-lead" }
[imports.shop.roles]
boss = "shop-lead"
[imports.shop.channels]
alerts = "shop-alerts"
[imports.shop.schedules]
review = "shop-review"
[inline]
role_version = 1
[inline.roles.sysadmin]
kind = "reactive"
home = "admin"
prompt = "Help maintain this machine."
```

Run the same check again. Expect three roles, `shop-alerts` and `shop-review`. The audit hook stays off. Try giving both leads the same address or removing the web checkout binding. Doctor exits 1. Restore unique names and all selected paths before retrying. Nothing starts, posts, installs or changes on disk.

For a plain folder alone, use this complete profile alongside `admin/` and run the same command.

```toml-profile
profile_version = 1
state_dir = "personal-state"
[inline]
role_version = 1
[inline.roles.sysadmin]
kind = "reactive"
home = "admin"
prompt = "Help maintain this machine."
```

## Run a Board outside Git

In a private directory containing two main Git checkouts `api/` and `web/` and a plain directory `admin/`, save this file as `profile.toml`. Use fresh checkouts for this example.

```toml-live
profile_version = 1
state_dir = "state"
[checkouts]
api = "api"
web = "web"
[inline]
role_version = 1
[inline.repos.api]
base_branch = "main"
[inline.repos.web]
base_branch = "main"
[inline.roles.helper]
kind = "reactive"
home = "admin"
prompt = "Help maintain this machine."
```

Run `ab up --profile profile.toml --no-tui`. In a second terminal in the same directory, run these commands.

```sh
ab --profile profile.toml status --json
ab --profile profile.toml status --repo api
ab --profile profile.toml msg post general hello
ab --profile profile.toml msg read general
```

Expect one Board ID, the API checkout and a message containing `hello`. Use `ab --profile profile.toml restart` to restart the supervisor. Stop it with Ctrl-C. For an existing Board, first finish its work and stop it cleanly. Review the reported owner, then add `--handoff-from /absolute/prior/state` to the new supervisor command for each prior Board you intend to replace. To return API to standalone use, stop this Board and run `ab up --handoff-from /absolute/path/to/state` from API. Each Board keeps its own history.

## Assign Project Leads

In a disposable checkout with a committed `main` branch, put this in `autobuild.toml` before running `ab init`. This fixture uses a no-op runner for routing checks. Choose a working runner and add the specialists you need before dispatching real work.

```toml-checkout
verify.commands = ["git diff --check"]
role_version = 1
intake_responder = "intake"
[roles.default]
home = "."
runner = "sh:true"
[roles.intake]
kind = "reactive"
prompt = "Delegate work"
allow = ["builds"]
[roles.shop-lead]
kind = "project-lead"
skill = "director"
allow = ["builds", "merge", "briefing", "spawn", "runners"]
[roles.docs-lead]
kind = "project-lead"
skill = "director"
allow = ["*"]
[roles.lead]
kind = "build-lead"
skill = "lead"
allow = ["spawn"]
assignment_only = true
instantiable = true
[channels.shop]
responder = "shop-lead"
```

Create a ready ticket and substitute its ID and resulting slug below.

```sh
ab build start <id> --project-lead shop-lead
ab build show <slug>
ab briefing set --channel shop "FYI"
ab briefing show --channel shop
```

Use `docs-lead` for a separate root. A child of a node ticket inherits its parent’s Project Lead across target branches. Supplying the flag on the child overrides that choice. Intake receives general chat and ready ticket wakes. Use a native interactive runner before launching `ab director --project-lead shop-lead`.

## Delegate work in plain folders

Create two directories named `notes` and `admin` next to this `profile.toml`. Install and sign in to Claude Code. These roles need no checkout or ticket.

```toml-assignments
profile_version = 1
state_dir = "state"

[runtime]
max_concurrent_turns = 1
turn_timeout_seconds = 1800

[inline]
role_version = 1

[inline.roles.sysadmin]
kind = "reactive"
runner = "claude"
home = "admin"
prompt = "Review requests about this machine."
allow = ["spawn"]

[inline.roles.helper]
kind = "reactive"
runner = "claude"
assignment_only = true
instantiable = true
prompt = "Inspect the requested folder and report what you find."
```

Start `ab --profile profile.toml up --no-tui`. In a second terminal run these commands from the directory containing the profile. Wait for the initial report before sending follow-ups. The second spawn prints a generated address. The DM and timer target the named helper. Use the channel ID printed by `dm open` in the next command (shown here as `dm-helper-audit`).

```sh-assignments
ab --profile profile.toml spawn helper --dir ./notes --name audit --prompt Inspect --reply-to general
ab --profile profile.toml spawn helper --dir ./notes --prompt Inspect --reply-to general
ab --profile profile.toml dm open helper:audit
ab --profile profile.toml msg post dm-helper-audit Review
ab --profile profile.toml timer set --target helper:audit --in 1s --note Check
ab --profile profile.toml status
ab --profile profile.toml restart --now
ab --profile profile.toml terminate helper:audit
```

Wait for the supervisor to return after restart. Termination cancels outstanding work and permanently reserves the name. Use the generated address to terminate the other helper when done. Contact the existing administrator with `ab --profile profile.toml msg post general '@sysadmin check disk usage'`. Its home stays fixed. To start a separate private conversation in the notes folder, use `ab --profile profile.toml dm new claude --dir ./notes`.

## Select one of two trackers

Add the following to the [live profile](#run-a-board-outside-git). This example uses two v1 command adapters in the profile directory. Replace their commands and namespaces with your own. Keep each namespace stable when renaming a binding or moving a checkout.

```toml-trackers
[inline.roles.shop-lead]
kind = "project-lead"
home = "admin"
[inline.roles.docs-lead]
kind = "project-lead"
home = "team"
[inline.trackers.shop]
source = "command"
namespace = "shop"
project_lead = "shop-lead"
command = ["./shop-tickets"]
[inline.trackers.docs]
source = "command"
namespace = "docs"
project_lead = "docs-lead"
command = ["./docs-tickets"]
```

With the supervisor running and ticket 25 present in both sources, `ab --profile profile.toml ticket show 25` reports ambiguity. Run `ab --profile profile.toml ticket show 25 --source shop --json` and pass the returned `ticket_ref` to `ticket show` to reopen the same ticket. Only shop-lead gets the Shop ready wake.

## Run two coders in one ticket channel

For the complete local example see [Shared Shop](#shared-shop). Inside a managed Lead turn the profile is inherited. From a separate shell add `--profile profile.toml` after `ab`.

With a Shop profile selected, enable an instantiable specialist named `coder` with `write_access = true` and set `runtime.max_concurrent_turns` to at least two. Once `ab worktree list --build shop` shows the API and web changes, run these commands. Substitute the actual Build slug if different.

```sh
ab spawn coder --build shop --change api --prompt "Edit API"
ab spawn coder --build shop --change web --prompt "Edit web"
```

Each coder starts in its own worktree. Both use the same turn budget. Track the two job IDs in the ticket channel. To continue an interrupted API assignment, run `ab spawn coder --build shop --change api`.

## Verify a named change

For a profile at PATH with a Build named shop and a change named api, run these commands from the profile directory. Replace PATH with the profile file.

```sh
ab --profile PATH verify --build shop --change api
ab --profile PATH --json verify --build shop --change api
ab --profile PATH --json worktree list --build shop
```

Each verification runs the API repository's commands in its worktree. An assignment or a sole change allows you to omit `--change`. A repository key alone cannot select a change. Compare the last receipt ID with the API entry's `evidence.receipt_id`. Look for `integrity` equal to `valid`, `stale` false and both `clean` and `passed` true. Check siblings independently. Open the absolute `log_file` for diagnostics. The relative `log_path` is `verify/<id>.log` under the Board's artifacts directory, which is `.autobuild/artifacts` for a standalone checkout.

## Landing named changes

For a forge-backed variant of Shop with API and web changes, add `--profile PATH` after `ab` when using a profile. Then link the verified API PR and have the assigned Project Lead approve it under director policy.

```sh
ab build update --build shop --change api --pr-number 42
ab verify --build shop --change api
ab merge approve shop --change api
```

If the PR merged upstream while the watcher was offline, record it with `ab merge complete shop --change api`. Inspect `ab worktree list --build shop` and repair web independently. Leave the ticket open.

After web lands and the Build Lead reports that both changes pass joint acceptance, the user or assigned Project Lead runs `ab build complete shop --summary Accepted`. A planning Build with no changes uses the same command after acceptance. If the work is abandoned instead, run `ab build abort shop --reason Superseded`. Review the listed landings and check outstanding PRs manually. Neither command reverses a landing. When effects remain pending, run `ab up` with the same profile to resume them.

## One checkout

In a fresh Git checkout with a committed base, run `ab up` in a terminal. Confirm the detected base and verify commands with the setup agent. For a committed team setup run `ab init --shared` first and review the generated files before committing. Both start with `project-lead`. Existing primaries keep their layout and roles. Once the supervisor is ready use another shell for intake. With one eligible owner and a ready ticket, substitute the ticket ID and returned slug.

```sh
ab build start <id> --json
ab worktree list --build <slug>
ab verify --build <slug>
ab merge approve <slug> --local
```

Pause after listing. The Lead coordinates in the prepared owned worktree. Verify after committing, then review and acceptance-test that HEAD before user or owner approval under local policy. Landing this sole automatic change finishes the ticket. See [Assign Project Leads](#assign-project-leads) for explicit selection.

## Shared Shop

Start with three main checkouts named `api`, `web` and `mobile` beside a team folder `shop`. Each main branch must contain its executable setup and check scripts below. Supply a v1 command adapter at `shop/shop-tickets` and sign in to Claude Code. Put the team's coder skill (including the default coding and verification instructions) in `shop/instructions/coder.md`. Keep policy such as API compatibility and landing order there or in the Lead skill. Save this portable roster and local landing policy as `shop/team.toml`.

```toml-shop
role_version = 1
[roles.default]
runner = "claude"
[roles.shop-lead]
kind = "project-lead"
skill = "director"
home = "."
allow = ["builds", "merge"]
[roles.lead]
kind = "build-lead"
skill = "lead"
assignment_only = true
instantiable = true
allow = ["spawn"]
[roles.planner]
kind = "specialist"
assignment_only = true
instantiable = true
skill = "planner"
[roles.plan-reviewer]
kind = "specialist"
assignment_only = true
instantiable = true
skill = "plan-reviewer"
[roles.coder]
kind = "specialist"
assignment_only = true
instantiable = true
skill = "instructions/coder.md"
write_access = true
[roles.code-reviewer]
kind = "specialist"
assignment_only = true
instantiable = true
skill = "code-reviewer"
[roles.tester]
kind = "specialist"
assignment_only = true
instantiable = true
skill = "tester"
[roles.reconciler]
kind = "specialist"
assignment_only = true
instantiable = true
skill = "reconciler"
write_access = true

[trackers.shop]
source = "command"
namespace = "shop"
project_lead = "shop-lead"
command = ["./shop-tickets"]
[hooks.audit]
command = "echo observed"
[repos.api]
tracker = "shop"
base_branch = "main"
commands.setup = "./setup-api"
verify.commands = ["./check-api"]
[repos.web]
tracker = "shop"
base_branch = "main"
commands.setup = "./setup-web"
verify.commands = ["./check-web"]
[repos.mobile]
tracker = "shop"
base_branch = "main"
commands.setup = "./setup-mobile"
verify.commands = ["./check-mobile"]
```

Save this private binding as `profile.toml` beside the four directories. The audit hook stays inactive because the import omits it. Inspect doctor origins before starting. For a transfer, finish active work, stop the old supervisor and add `--handoff-from STATE_DIR` to up for each stopped owner. This does not combine histories.

```toml-shop-binding
profile_version = 1
state_dir = "state"
[runtime]
max_concurrent_turns = 2
[checkouts]
api = "api"
web = "web"
mobile = "mobile"
[imports.shop]
file = "shop/team.toml"
repos = { api = "api", web = "web", mobile = "mobile" }
trackers = { shop = "shop" }
roles = { shop-lead = "shop-lead", lead = "lead", planner = "planner", plan-reviewer = "plan-reviewer", coder = "coder", code-reviewer = "code-reviewer", tester = "tester", reconciler = "reconciler" }
```

```sh
ab doctor --profile profile.toml --json
ab --profile profile.toml up --no-tui
```

Profile Project Leads receive intake wakes. The user starts Builds while automatic Project Lead dispatch is deferred. In a second shell, the user starts Shop ticket 25. Pause after start for investigation. Inspect all three clients of the contract from the Lead home in shop. Suppose mobile already handles the new field. Create only two changes, each targeting its own main. Use the returned channel_id for both jobs, including after an intake retry.

```sh
ab --profile profile.toml --source shop build start 25 --slug shop --project-lead shop-lead --json
ab --profile profile.toml --repo api worktree create api --build shop
ab --profile profile.toml --repo web worktree create web --build shop
ab --profile profile.toml spawn coder --build shop --change api --prompt "Edit API"
ab --profile profile.toml spawn coder --build shop --change web --prompt "Edit web"
```

Each runner discovers local instructions in its own worktree while both receive the source-relative coder skill. After both jobs commit, check receipts as in [Verify a named change](#verify-a-named-change).

```sh
ab --profile profile.toml verify --build shop --change api
ab --profile profile.toml verify --build shop --change web
ab --profile profile.toml --json worktree list --build shop
```

Review both revisions and exercise the new web client and unchanged mobile against API. Record the exact revisions and results. After joint acceptance the user or assigned owner approves API first. If web fails after API lands, restart the same profile, list again, leave API landed and repair web. Repeat web verification, review and affected joint checks against landed API before the second approval. After the Lead reports both landings and no outstanding work, complete once.

```sh
ab --profile profile.toml merge approve shop --change api --local
ab --profile profile.toml --json worktree list --build shop
ab --profile profile.toml merge approve shop --change web --local
ab --profile profile.toml build complete shop --summary "API and web accepted with existing mobile"
```

For separate subtickets a coordination node may have no branch. To integrate API first, start a node Build and create its API change. Start same-source child Builds named `consumer` and `sibling`. Substitute the node’s API branch from `worktree list` for BRANCH.

```sh
ab --profile profile.toml --repo api worktree create api --build consumer --base BRANCH --target BRANCH
ab --profile profile.toml --repo web worktree create web --build sibling --base main --target main
```

Land the consumer and reverify the node’s API change before approving it. The web sibling targets main and does not block that API branch. Finish both children and complete the node. For coordination alone omit worktree creation and complete with a summary.

## Private multi-team Board

As an alternative on a fresh Board, reuse the Shop team above and replace the binding with this profile. Add a Docs checkout with `./check-docs`, a second adapter beside the profile and a plain admin folder. Both teams share one selection of the Build Lead and specialists. Run the same doctor and headless up checks.

```toml-private
profile_version = 1
state_dir = "state"
[runtime]
max_concurrent_turns = 2
[checkouts]
api = "api"
web = "web"
mobile = "mobile"
docs = "docs"
[imports.shop]
file = "shop/team.toml"
repos = { api = "api", web = "web", mobile = "mobile" }
trackers = { shop = "shop" }
roles = { shop-lead = "shop-lead", lead = "lead", planner = "planner", plan-reviewer = "plan-reviewer", coder = "coder", code-reviewer = "code-reviewer", tester = "tester", reconciler = "reconciler" }

[inline]
role_version = 1
[inline.roles.coordinator]
kind = "reactive"
runner = "claude"
home = "."
prompt = "Route requests to the appropriate project owners. Ask the user to confirm intake."
[inline.roles.docs-lead]
kind = "project-lead"
skill = "director"
home = "docs"
allow = ["builds", "merge"]
[inline.roles.sysadmin]
kind = "reactive"
runner = "claude"
home = "admin"
prompt = "Inspect this machine and report to the requesting channel."
[inline.trackers.docs]
source = "command"
namespace = "docs"
project_lead = "docs-lead"
command = ["./docs-tickets"]
[inline.repos.docs]
tracker = "docs"
base_branch = "main"
verify.commands = ["./check-docs"]
```

Ask the coordinator in general to delegate by mentioning `@shop-lead` and `@docs-lead` in shared messages. Inspect each owner’s inbox for ready notices. Profile Project Lead dispatch is unavailable, so the user can perform both intakes. With ticket 25 in each tracker, bare 25 is ambiguous. Keep each returned `ticket_ref` for links.

```sh
ab --profile profile.toml msg post general "@coordinator route the two publication requests"
ab --profile profile.toml inbox --actor shop-lead --json
ab --profile profile.toml inbox --actor docs-lead --json
ab --profile profile.toml --source shop ticket show 25 --json
ab --profile profile.toml --source docs ticket show 25 --json
ab --profile profile.toml --source shop build start 25 --slug shop --project-lead shop-lead --json
ab --profile profile.toml --source docs build start 25 --slug docs --project-lead docs-lead --json
```

Each Lead posts blockers in escalations and approval requests in merges under its supplied turn. Confirm delivery to the corresponding owner. A peer has no approval authority even with the same grants.

## Singleton sysadmin

Run these commands once for each returned channel ID.

```sh
ab --profile profile.toml msg post <channel> "@sysadmin check available space"
ab --profile profile.toml status
```

Both requests reach one instance in admin, even if coalesced. Check its local instructions and reply to each caller. Spawning a clone is refused. For fresh assignments with their own directories use [Delegate work in plain folders](#delegate-work-in-plain-folders) on a separate profile.

## Inspect a delivery and its agents

With the Shop Build open, run these from the directory containing the profile. Check the source, Project Lead and Lead before acting. The delivery summary identifies failed changes, even after another repository has landed.

```sh-inspection
ab --profile profile.toml build list --all --json
ab --profile profile.toml build show shop --json
ab --profile profile.toml ui --dump-frame 160x48 --keys I
```

For the plain-folder example, copy the anonymous helper's full address from the list into `ADDRESS`. Include retired instances when investigating earlier turns.

```sh-agents
ab --profile profile.toml agent list --all
ab --profile profile.toml agent show ADDRESS --json
```

Try the same views without a profile or repository.

```sh
ab ui --fixture multi-dir --dump-frame 80x24 --keys I
ab ui --fixture multi-dir --dump-frame 160x48 --keys A,Enter
```
