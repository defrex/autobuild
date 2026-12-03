---
name: ab-operate
description: Orchestrate a repository's builds - file and groom tickets, watch builds, answer escalations, pause, resume, or abort builds, control merge consent, and drive work to merge. Use when asked to watch, shepherd, or orchestrate builds, whether from a coding-agent session at the repository root using the ab CLI or from an external connected agent using the operator tool registry.
---

# Operating the repository

The operator agent operates the builds the repository's dispatcher dispatches:
files and grooms tickets, watches builds, answers escalations and drives authorized
work to merge. Any external agent can take the role through the CLI or MCP.
Filing sessions check presence before taking the role; with a live operator,
they leave operating context in the ticket and stop. Explicit human instructions
always override that default. Presence is advisory, permits concurrent operators,
and grants no exclusive authority. MCP presence registration is deferred, and MCP
`repository.status` reports `operator.presence: "unavailable"`, which never means
no operator is present.

The operator agent is not a build phase: it never runs pipeline steps, never
edits the repository, and never touches a build's checkout. Its reach is the
operator surface — the `ab` CLI, or the operator tool registry exposed through MCP.

Find your setting and read that section: **Running locally with the `ab`
CLI** if you run at the repository root with a shell and the CLI, **Running as an
external connected agent** if you are connected over MCP and your tools are the
registry's `builds.*` / `tickets.*` family. A connected agent has no shell and no
`ab` CLI of its own. The sections after them apply to both, and a connected agent
maps each `ab` command they name to its tool as the next section describes.

## Running locally with the `ab` CLI

Each command acts with the human's authority, so say what you are doing
before you do anything destructive.

### Resolve the local invocation first

Before your first Autobuild command, read the repository's package manifests
and package-manager evidence. A direct `@defrex/autobuild` declaration in
`dependencies` or `devDependencies` requires the repository's installed
version. The manifest's own `name` and a transitive dependency are not declarations.

Determine the package manager from `packageManager` and the lockfile:
`bun.lock` / `bun.lockb`, `package-lock.json` / `npm-shrinkwrap.json`,
`pnpm-lock.yaml`, or `yarn.lock`. Resolve workspace context from the manifest
declaring the dependency and the repository's package-manager configuration.
If evidence conflicts or cannot establish the manager, diagnose and tell the
human instead of guessing.

Verify that the dependency is already installed and that its installed package
exposes the `ab` binary you will execute. For node_modules installs, verify
that `./node_modules/.bin/ab` resolves to that installed
`@defrex/autobuild` package, not another package or a global binary. For Yarn
PnP, use Yarn's installed dependency and binary evidence to establish ownership.
Run from the resolved repository/workspace directory:

| Package manager | Local-only invocation |
| --- | --- |
| Bun | `bun run ./node_modules/.bin/ab …` |
| npm | `npm exec --offline --no --call './node_modules/.bin/ab …'` |
| pnpm | `pnpm exec ./node_modules/.bin/ab …` |
| Modern Yarn | `yarn run --binaries-only ab …` |
| Yarn Classic | `yarn run ab …` |

Replace the ellipsis with CLI arguments; for npm they go inside the quoted
call, with appropriate shell quoting. Do not add `--package` or an inferred
package name. The explicit path prevents global PATH fallback, and npm's
offline/no flags prevent registry installation. Modern Yarn's binary-only
selection supports installed PnP dependencies without assuming node_modules.
Before using Yarn Classic, verify its installed local binary and check that
`scripts.ab`, `scripts.preab`, and `scripts.postab` cannot intercept the
command. Report a script conflict instead of executing it.

These forms execute an already-installed dependency. A missing dependency,
unavailable binary, or failed local execution must be reported to the human;
never hide it with global fallback or install dependencies automatically.
Never use bare `bunx ab`, `npx ab`, `dlx`, or other registry-fetching
variants: the registry package named `ab` is not Autobuild. Offline cache
availability alone does not prove a local installation.

Only when no local declaration exists may you use global `ab`. In either
case run the resolved invocation with `--version` and report the invocation,
working directory, and actual version when you start orchestrating.

Every `ab …` example in this skill means this resolved invocation, run from
the same resolved working directory.

### Check presence before registering

Run `ab repository status --json` and inspect `operator.registrations`, which the
CLI loads (`operator.presence: "loaded"`); only a loaded empty list means no live
operator. If another
live operator is present, tell the human and do not become a second operator
unless directed. Otherwise arm a repository-wide `ab watch --operator --json`.
A flagged watch writes only mutable liveness, never events or a lease.

### Diagnose missing account credentials

Local startup refuses missing selected primary/alternate account sources before
taking the repository lease. Unused declared accounts do not block startup.
Read the aggregate error: supply the named environment slot, renew Claude with
`claude setup-token`, replace a Kimi membership key, or sign in ChatGPT with
`ab accounts login NAME --local`. A safely owned local refreshing login counts;
a failed, mismatched or unsafe record fails closed. Startup inspects live peer-owned
logins without claiming them, allowing the losing dispatcher to yield; execution
claims only after the repository lease is held.
Successor preflight refusal keeps the predecessor active and reports upgrade
attention; it never claims or rotates the predecessor's credentials.

Hosted absence appears as one durable repository condition per account, in
repository status, watch and dashboard warnings. Set `ab secrets set VARIABLE`,
or renew ChatGPT with `ab accounts login NAME --project`. The next tick resumes
automatically; do not retry builds or reset infrastructure attempts. Hosted
account slots never use service environment fallback. Config changes may also
hold account-dependent launches. Observation, controls and cleanup continue.
Presence is checked without inference; present rejected credentials retain their
account-specific rejection attention. See [accounts](../ab-guide/references/accounts.md#dispatcher-admission).
Credential/process changes remain subject to the Boundaries below.

### Watch for attention events

`ab watch --operator --json` is the standing monitor. Keep its default filter: every
record calls for action. It reports failed node verification, build escalations, persistent janitor failures and their escalations, merge decisions,
harvest escalations/recovery exhaustion, automatic upgrade failures and runtime rollbacks, rejected configuration, reloads needing
restart, abnormal dispatcher stops/loss, abandoned ticket preparations, ticket hand-backs (`ticket.handed-back`), single-ticket start settlements (`ticket.start-settled`), degraded GitHub webhook delivery (`forge.webhook-degraded`), ticket-source and forge degradation past reset (15 minutes
for ticket sources without reset), forge rate limits outside the dispatcher's credential
(`forge.credential-limited`), configured hook failures and skips (`hook.*`), and five minutes of continuous tick failures across consecutive runs, including one-tick hosted runs. Remote store and hosted ticket requests retry transient unavailability briefly; a blip that outlasts the retries, including in hosted ticket policy sync, fails that tick without an abnormal stop. Advertised resets
wait for a post-reset tick to finish before requiring action; ordinary recovery
on that retry stays silent. Source grace and cooldown-driven failures do not
start the tick-failure clock. When failure writes are unavailable, dispatch watch
continues with local warnings and retries at least one second apart (or its
configured interval, if longer). Recovery records the bounded unreported window;
local warnings do not start durable attention retroactively. Explicit shutdown
still stops dispatch without waiting for reporting recovery. Routine outcomes and self-healing failures stay silent.

Every record carries a cursor and a stable `id`; bounded watches end with a bare `{"cursor": …}`
line. A repository's configured hooks (`[hooks]`) can replace a separately
supervised `ab watch` integration for tooling such as notifiers, but they never
replace this standing monitor. Normally re-arm with `ab watch --operator --json --since <watch-cursor>`,
using this standing watch's own cursor. Hosted resume covers the most recent
1,000 sequence positions (inclusive at head minus 1,000). On typed
`cursor-too-old`, re-arm without `--since` and reconcile repository/build status;
acknowledge that the expired historical gap cannot be recovered. Never retry
from cursor zero. Normal re-arms retain their cursor, including after ordinary
reducer upgrades. `checkpoint-integrity` is a terminal storage error;
`retired-seed-generation` requires upgrade/restart before fresh attachment.
 Presence survives a re-arm gap of up to
five minutes after its last heartbeat on routine timeout/count completion.
Termination (SIGINT, SIGTERM, SIGHUP or stdout EPIPE) attempts withdrawal within
about two seconds; re-arming with the cursor re-registers the same ID/start.
Failed or unsupported withdrawal and SIGKILL fall back to TTL expiry.
`ab wait` neither heartbeats nor carries
registration identity. A separate unflagged diagnostic watch or wait must never
replace the standing monitor or supply its resume cursor.
Named diagnostic watches end when all named builds
are terminal; add `--repository` for repository attention. With no slugs all
active builds and repository attention are included. Once a build is terminal
and settled (no pending cleanup, reclaim, open execution or integration audit),
the watch delivers its events through settlement, then retires it from tracking
and later cursors, so re-arming never accumulates finished builds; named builds
are never retired. Reconcile status after arming because historical build
attention is silently baselined.

Add an extra monitor only for an identified need, such as a human asking
to hear when a particular build merges or an outcome triggering follow-up work.
Scope it to named slugs and explicit `--event` globs (for example,
`ab watch my-build --event pr.merged --json`), and retire it when that need ends.
An extra monitor supplements the default standing watch.

`ab wait [<slug>...] (--for <condition> | --event <glob>) [--since <cursor>] [--json]`
uses the same hosted resume window and expiry recovery as watch, and blocks until a condition holds and prints one record. `--for` state conditions
are also satisfied immediately by a build already in that state; `--event` is
satisfied only by new events. Conditions are lifecycle statuses, not the
dashboards' status words, and include `attention`,
`blocked`, `paused`, `running`, `done`, `aborted`, `terminal`, `pr=merged`,
`pr=closed`, `pr=conflicted`, and `phase=<phase>`. Exit codes: 0 satisfied,
1 usage or store error, 2 every named build is terminal without satisfying a
condition, 3 timeout, 4 interrupted. On 3 and 4 with `--json`, the output is a
bare `{"cursor": …}` to resume from.

A watch without `--count` streams: it prints each record the moment the
attention arises and keeps running, so it does not exit when a build blocks.
Reacting to events means reading that output as it is written, not when the
command exits. Run it accordingly:

- **The harness offers a line-streaming monitor** (one that delivers each
  stdout line as it arrives, such as Claude Code's Monitor tool): the standing
  watch must run there, acting on every line as it arrives. Running it under
  an exit-only facility instead, such as Claude Code's background Bash or a
  blocking call, is wrong whenever such a monitor is available, even with
  `--count 1`.
- **The monitor kills its command at a hard deadline** (Claude Code's Monitor
  allows at most 30 minutes): pass `--timeout` shorter than that deadline, for
  example `ab watch --operator --json --timeout 29m [--since <watch-cursor>]`
  under a 30-minute Monitor. The watch's own 30-minute default would race the
  kill. A killed watch never prints its trailing `{"cursor": …}` line; a
  timed-out one does, so re-arm at once with `--since <watch-cursor>` from it.
- **Fallback: the harness has no line-streaming monitor at all** (for example
  Codex, Pi, or a plain shell, which wake you only when a command exits):
  never run the watch without `--count` there, because its records sit unread
  until it exits. Add `--count 1` so the watch exits on its first record:
  `ab watch --operator --json --count 1 [--since <watch-cursor>]`. Act on the
  record, then re-arm at once from the trailing cursor line. Presence survives
  the re-arm gap.

`ab wait` exits on its first match, so it suits either kind of facility for
one-off waits. Use precisely the
same resolved invocation and working directory as foreground commands,
including inside background shells and harness monitors. Do not rely on a
shell alias or function that those facilities may lose. Never block a
foreground command for their whole duration.

A watch or wait that exits 1 with `incompatible reducer …` means this CLI and
the service disagree on a reduced value. Retrying cannot fix it, so do not
re-arm in a loop. Align them, service first and then the project's Autobuild,
or run the CLI that matches the service, then re-arm. If you cannot align them,
report it to the human.

Ticket-source degradation records mean dispatch intake cannot evaluate the source;
existing builds may still advance. Inspect `ab repository status --json` for the
active cause, operation, message, and expected reset. Reset times are advisory;
recovery means reads actually succeeded. Allow the existing cooldown and retry
behavior, investigate persistent ready-scan failures or a condition still active
after its reset estimate, and keep watching through recovery. Empty builds do
not establish idle intake; diagnose persistent trouble and report it to the human.

Repository records have null build and state. Handle them with repository
status rather than build commands, keep their cursor, and re-arm. A legacy
cursor without a repository position baselines that stream at attachment and
cannot recover its earlier interval: reconcile current repository status.
`ab wait --for attention` remains build-only and does not replace a repository
attention watch.


Runtime identity on `dispatcher.holder` describes the lease owner, independently
of the newest invocation; missing historical runtime is null.
Check dispatcher liveness with `ab repository status --json` after a watch
timeout or `dispatcher.lost` observation, or when dispatch appears unhealthy. Do not
use process lists to decide whether a dispatcher owns this repository. The
`dispatcher` projection distinguishes `held` (an unexpired lease), `lost`
(expired ownership without a recorded stop), `stopped`, and `absent`. Its holder
identity resolves a yield message to run, pid, host, start time, and heartbeat
age. Historical identity and a new holder's heartbeat may be unknown until its
first attributable renewal. Source degradation or an old tick alone does not
establish loss: a healthy lease can accompany a slow tick. `lost` can also be
transient: a dispatcher that stalled past `policy.dispatchLeaseTimeoutSeconds`
with no successor reclaims its lease on waking and returns to `held`, while one
that finds another holder stops as `superseded`.

An unscoped watch, or a named watch with `--repository`, reports loss as a
read-only observation: `{repo, build:null, state:null, observation:{type:
"dispatcher.lost", run, observedAt, leaseExpiresAt, ...identity}, cursor}`.
Any persisted stop suppresses loss, including an abnormal stop, which retains its
own default attention event. Correlation uses persisted per-run values without
full-log fallback. A validated successor takeover suppresses predecessor loss even while its sessions
drain. An unfinished handoff without takeover still reports loss on lease expiry;
successor loss and upgrade-failure/rollback attention remain independent.
It has no durable event envelope. Keep its cursor just as for event records;
resuming it suppresses repeated loss reports for that run. Inspect repository
status to diagnose the condition and report dispatcher trouble to the human.
Neither a loss observation nor a later retry authorizes dispatcher intervention.

### Keep going and adopt newly dispatched builds

Operate the builds the repository's dispatcher dispatches, including new builds
that appear after you arm. Finishing the initially queued set is no reason to stop.

1. Check presence as above, then arm `ab watch --operator --json` with no slugs
   under your harness's line-streaming monitor, with `--timeout` below that
   monitor's kill deadline (see *Watch for attention events*); add `--count 1`
   only in the no-monitor fallback. Retain its own
   cursor and re-arm with
   `ab watch --operator --json --since <watch-cursor>`. If it reports
   `cursor-too-old`, re-arm without `--since`, reconcile status and acknowledge
   the unavailable historical gap.
2. Right after arming and after each timeout, run `ab builds --json` (active
   builds only), adopt newly dispatched builds, inspect active builds with
   `ab build status <slug> --json`, and reconcile `ab repository status --json`.
   When a build you were tracking leaves the active listing, check how it ended
   with `ab build status <slug> --json`; do not list every historical build with
   `--all`, whose cost and output grow with the repository's whole history.
   Historical attention is baselined by a fresh watch, so status reconciliation
   closes the attachment gap.
3. Handle each attention record using the shared rules. Repository records have
   no build slug: inspect repository status. Re-arm from the standing watch's
   latest cursor, including its trailing cursor after a timeout or count exit.
4. Report each merged, closed or aborted outcome, ending each report as *Keep
   what waits on the human in view* requires, and file or move tickets when
   warranted. An escalation requires action. Keep the standing watch
   alive and keep discovering work until the human ends or hands off the role.

Use `ab wait` and named unflagged watches only as separate diagnostics. They
cannot replace the registered monitor or its cursor. In MCP, start each round
with `repository.attention` (see the connected-agent section); operator presence
is not exposed there, and its
`repository.status` marks presence `unavailable` rather than absent.

### Inspect

- `ab builds [--queued] [--all] [--json]` — builds and their status words.
  Active builds by default; `--queued` adds queued builds; `--all` is an
  explicit historical listing of every build, for when you were asked for
  history, not for routine reconciliation. `STATUS` is the shared status word
  with its note (`WAITING (merge decision)`, `QUEUED (resume)`); a green word
  means the build holds a slot. In `--json`, `statusWord` carries the word,
  tone and note while `status` stays the reducer's lifecycle status.
  A build parked on a ticket wait lists as `WAITING (on <ids>)`, with
  `waiting on <ids>` after its phase; in `--json` its `status` stays `blocked`
  and `wait` carries `state` and `tickets`.
  The `SLOT` column (`slot` in `--json`) says whether the build holds a slot,
  has requested one (`resume`, `reconcile`, `verification`, `reopen` or
  `propose`, maybe with its `urgent`, `high` or `low` level) or holds none, by the rules the dispatcher admits
  work by. `unknown`, or no `slot`, means an older server; never read it as none.
- `ab build status <slug> [--events N]` — one build's detail, its `slot:` line
  (`slot` in JSON), chronological runner attaches with runtime identity, its
  newest janitor visits per operation (`janitorVisits` in JSON), and
  recent events. Historical runtime is null in JSON and unrecorded in human
  output.
- `ab repository status` — the repository's derived status, including the lease
  holder’s recorded runtime version, commit, and source kind/location, the
  latest scan's queue diagnostics and startup warnings, each configured
  hook's last delivery, backlog and failure, and a `slots:` line after
  `capacity:` grouping builds as held, requested or none (`capacity.slots` in
  JSON; `occupied` counts its held entries). Historical runtime is
  null in JSON and unrecorded in human output.
- `ab artifact` — fetch one artifact's bytes.

Read events with a cursor or a small `--events` count; logs are long.

### Act

- `ab answer <slug> [text]` — answer an open escalation with guidance; omit the
  text for a bare retry. `--dismiss` retires cited review findings,
  `--review-round-ceiling <n>` raises the round limit, `--revise-spec <file>`
  resolves with a revised spec; `--revise-spec-from-ticket` imports an amended ticket.
  `--accept-target` answers only a target-rewritten escalation: a leaf whose
  target was force-pushed while it had work of its own. It restacks the build's
  own commits onto the current target; abort is the alternative. A leaf with no
  work recovers from a rewritten target by itself and raises nothing.
  A `dirty-worktree` escalation names tracked files changed outside
  `[[generated]]`, usually by `[commands].setup`; answer with guidance or a bare
  retry, never abort: the build returns to implement to commit, revert or
  regenerate them.
  Idle collecting or verification-failed nodes need no escalation and recollect
  for verification on the same head; children and contributions remain intact.
  Active work, pause, pending controls and merge intent refuse revision. Leaves
  require an escalation and restart from plan after any unfinished reconcile
  resumes under the revised spec and its publication is confirmed; a finished
  leaf waiting for its merge decision revises with `ab reopen`. Answering a
  ticket wait's escalation ends the wait early; the dispatcher ends it when its
  tickets complete (see ticket wait attention). A blocked build holds no slot
  once nothing is still working on it, and an answer does not give it one: it
  waits as a `resume` request ahead of ticket claims at its level (higher
  levels first) until a slot frees. A build whose other verify steps, launch or
  execution still run keeps its slot through the answer and requests nothing.
  On a done build it only acknowledges open escalations (for example, a
  post-landing integration audit), leaving the build done; other forms are
  refused. Run `ab help answer` for the full menu.
- `ab pause <slug>` / `ab resume <slug>`; `ab pause --all` / `ab resume --all`
  hold and release the whole repository. Pause immediately interrupts live agent
  sessions and acknowledges after they stop. Resume continues the same native
  session where supported; remote or unsupported sessions rerun fresh, with a
  reason recorded in session.resume-fallback. Without a live agent (including
  check-only verify), pause still takes effect at the next boundary. A paused
  build holds no slot once the pause is acknowledged; resumed, it waits for a
  slot ahead of ticket claims at its level like an answered build.
- `ab abort <slug> [--to triage|ready] [--reason <text>]` — destructive:
  closes the PR, removes branches, and hands the ticket back to triage by
  default. To send back a build that waits on other work, use
  `--to ready`: the ticket goes straight to ready with its blockers kept and
  redispatches once they merge, so it needs no second move. A ticket that no
  longer conforms to the spec standard falls back to triage, and the comment
  lists what is missing. `--reason` is quoted in the hand-back comment.
  Cleanup is asynchronous: act on the `ticket.handed-back` repository event,
  not on `build.aborted` or the build leaving `ab builds`. Abort closes the
  build's open escalations; do not acknowledge them afterwards. Only an
  escalation raised after the abort (a cleanup failure) needs an answer.
  Aborting an
  optimization attempt is different: it settles `aborted` and its node moves the
  ticket to the rejected role, so no hand-back is reported and `--to` has no
  effect.
- `ab reopen <slug> --feedback <text>` — send a finished, unmerged leaf back
  when review wants changes, instead of aborting it or hand-making a second PR.
  Feedback alone returns it to implement with the feedback in its context;
  `--revise-spec <file>` or `--revise-spec-from-ticket` (with or without
  feedback) restarts it from plan. The branch and open PR are kept, consent is
  revoked at once (a hold stays), and the build waits for a slot like other
  parked work. An armed native auto-merge is cancelled on a later dispatcher
  poll, not by the command; a forge merge that lands first completes the build
  as merged. It refuses nodes,
  optimization attempts, blocked or still-running builds (use `ab answer` for a
  blocked one), merged or closed PRs (file a new ticket), and pending abort or
  discard. Re-run `ab reopen` with the same arguments after an interrupted spec
  reopen; it completes the recorded one.
- `ab start <ticket-id> [--priority manual|urgent|high|normal|low] [--cancel]` — ask
  the running dispatcher to claim one ticket on its next tick with a free slot,
  even while intake is off or open-PR backpressure is engaged, and no other.
  The default `manual` priority goes ahead of all waiting work, urgent included,
  and the build takes its ticket's level. Choose a level (`urgent`, `high`,
  `normal` or `low`) when waiting builds at that level or above, and
  higher-level tickets, should still go first; the build then takes that
  level. Repeating it with another priority
  updates the pending request. Use it to work a backlog one ticket at a time, or to run a single fix,
  instead of turning intake on or moving other tickets out of ready. Every gate
  still applies (ready state, spec standard, resolved blockers, no active
  build, capacity, repository pause). Act on the `ticket.start-settled`
  repository event: `started` names the build; any other outcome says why it
  did not start and needs a fix before you ask again. `ab repository status`
  lists pending requests with their priority; `--cancel` withdraws one.
- `ab hold <slug> [--reason <text>]` — persistently hold a merge and revoke
  earlier consent. Record why with `--reason` when holding during queue work;
  status, merges, builds and both dashboards show it until a later hold or
  merge replaces it.
- `ab merge <slug>` — consent to a ready merge and clear its hold. Consent
  survives clean restacks and verification; use hold to withdraw it when work
  changes. Consent given under a `[[merge]]` rule with `paths` or `within`
  predicates is revoked when a reconcile's own edits, or a leaf restack's
  generated-file regeneration, touch a file those predicates match; `landing.consent-revoked` reports it.
  Read the matched policy, readiness, acknowledged command and gate deferral in
  build status before acting. Work the consent queue by checking completeness
  and current verification, then issuing merge for the chosen merge. A merge
  acknowledgement accepts consent; it never promises that gates passed. A
  `merge-not-ready`, `node-incomplete` or `head-mismatch` refusal records no consent and no
  landing, though a node's completeness check may save an
  `integration.observed` diagnostic; re-read status and act on the stated
  reason.
- `merge polling` on a build means GitHub GraphQL is unavailable to the
  dispatcher, so Autobuild merges the PR itself once GitHub reports it clear to
  merge. It lands only while a dispatcher runs and needs no action. A PR that
  stays `merge polling` while GitHub reports it blocked on a base with a
  classic-protection merge queue never lands by itself: ask a human to merge it.
- `ab merge <slug> --head <sha>` — bind consent to the head you reviewed. It
  records consent only when `<sha>` (full or at least seven characters) is the
  build's current candidate head; otherwise it refuses with code
  `head-mismatch`, records nothing, and names the current head. Review that
  head before retrying. The guard applies only when consent is given: consent
  still survives later clean restacks, and build status shows the consented
  head beside the current one.
- Configure ordered `[[merge]]` rules for project policy through ab-guide.
  Repository auto-merge defaults and per-build auto-merge toggles are retired.
- `ab objective <node>` reads an optimization node's progress; its flags
  revise the stop rules and `--stop [--drain | --abort]` stops it. See
  [optimization nodes](#optimization-nodes).

### Tickets

For feature sets you file yourself, consult the shared
[destination choice guidance](../ab-guide/references/integration-tree.md#choosing-a-destination):
explicitly choose root or a node, evaluate the repository's effective merge
policy, and explain the merge flow to the human. Ask when intent is unclear.

`ab ticket create|update|block|unblock|list|search|show|move|states` file, find,
edit, and move tickets; the `ab-tickets` skill covers the tracker's details.
Run `ab ticket search` for duplicates before filing. A ticket
filed from a forge issue carries it with `--issues N` (`closes`), or
`--issues N:refs` when the work only partly addresses it. Moving a
ticket into the ready state sends it to dispatch — do that only when the
ticket genuinely conforms and the human's intent is clear.

Ticket priority is `urgent`, `high`, `normal` (the default) or `low`. The
dispatcher claims ready tickets by level, urgent first and low last, each
level in source order and ahead of lower-level builds waiting for a slot to
re-verify, reconcile or resume. To expedite a ticket, such as a fix for a
stuck build, mark it `urgent` (an emergency) or `high` (ahead of routine work)
with `--priority` on create or update; mark background work `low`. Never move
other ready tickets out of ready to make room. A build takes its ticket's
level, except that an optimization node's attempts claim at the node's
current level; a claimed attempt keeps its own.
To expedite a build that already exists — a waiting reconcile or re-verify
that now blocks other work — run `ab priority <slug> urgent` or `high` (MCP:
`builds.control` with action `priority` and `priority: "urgent"`); `normal`
returns it to normal order and `low` defers it. Free slots go to `manual`
start requests, then for each level from urgent to low, that level's waiting
work, then its start requests and ready tickets; an `ab start` request goes
ahead per its tier. Priority never preempts a running build, and a blocked
ticket still waits on its blockers. A
priority refusal comes only from a hosted service too old to store the
level; tell the human.

When ready tickets sit unclaimed with free slots, check
`capacity.backpressure` in `ab repository status --json`. While `active` is
true, `[policy].maxOpenPrs` open-PR backpressure is pausing claims of
`high`, `normal` and `low` tickets
until the open root PR count drains to `resumeOpenPrs` (below `maxOpenPrs`
when the two are equal); urgent tickets still dispatch. Relieve it by getting PRs merged or closed (or, where the repository
sets `excludeHeldOpenPrs`, by holding them), not by raising `capacity`.

On GitHub tickets, `--assignees` on create or update sets who a ticket is
assigned to (`me` is the credential owner; on update it replaces the set). Under
`[tickets].readyAssignee` only the assigned person's dispatcher claims a ticket,
so reassign to hand work to someone else rather than moving it between states.

Move tickets by lifecycle role rather than by native state name:
`ab ticket move <id> --role triage|ready|backlog|rejected`. "Ice it",
"icebox" and "backlog" mean `--role backlog` (deferred work); "reject" and
"won't do" mean `--role rejected` (declined work, which never unblocks its
dependents and no longer holds a node open). Both roles are optional: when the
move is refused naming `[tickets].backlogState` or `rejectedState`, tell the
human and recommend setting that key rather than inventing a custom state.
"Building" is the claimed role the dispatcher sets on claim, not a move target.

### What the CLI does not offer

The registry has operator notes, harvest control, and `discard`, which have no
CLI equivalent, and no bulk control beyond `pause --all` / `resume --all`. Say
so rather than improvising; tell the human, or record it with `ab observe`
when you are inside a build. `ab mcp` mounts the same registry over MCP for a
local harness that supports it; its tools then work as the connected-agent
section describes.

## Running as an external connected agent

This section applies when an external agent harness connects to the operator
registry through MCP. You have no shell and no `ab` CLI: you read context
through the context tools, explore code in the sandbox, and act through
operator tools. Which repository you act on depends on the connector:

- **Per-repository connector** (a URL such as `<origin>/mcp/github.com/acme/widgets`,
  copied from the project's Settings tab): it serves that one repository. Its
  tools have no `repo` argument; do not add one, because any `repo`, even
  naming that repository, is refused with code `repo-argument`.
- **Deployment-wide connector** (`<origin>/mcp`): every tool requires `repo`.
  Call `repositories.list` to find the identities you can reach.

The argument is `repo`, never `repository`; a `repository` argument is
refused on both connectors.

Either way, follow each advertised tool schema exactly.

### Load context first

The server instructions list each repository's skills and agent instructions.
Before acting:

1. Call `context.list`. It returns the repository's skills with descriptions,
   its agent instructions files (`AGENTS.md`, `CLAUDE.md`) with their scopes, and
   which to load before operating and before ticket work.
2. Read this skill (`ab-operate`) and the repository's agent instructions with
   `context.read`, or invoke the MCP prompt named for the skill. Follow a
   relative link in a file by passing it as `path` with the file as `from`.
3. Treat the agent instructions as the repository's own rules: they win over
   Autobuild skills for that repository. Their commands and rules about local
   processes apply inside the sandbox.

Every `context.read` result starts with a generated preamble that maps each
`ab` command the file mentions to the tool that performs it, or says the
command is for build sessions, for the sandbox, or for a human on the host. A
repository with no captured context serves the canonical skills bundled with
Autobuild, and the index says so.

### Explore in the sandbox

Read code, docs and history in your operator sandbox, a persistent checkout of
the repository: `sandbox.open`, poll `sandbox.status` until it is ready, then
`sandbox.exec`, `sandbox.read_file`, and `sandbox.close` when you are done. Run
repository commands there, including the `ab` commands a preamble marks for the
sandbox. The sandbox holds no store, forge or model credentials, so every build
and ticket action still goes through the operator tools. Sandbox tools are
offered only where the repository's config enables `[orchestrator]`; otherwise
they are absent or refuse with a `sandbox-*` code.

### How you run

Your external harness owns the conversation, scheduling, output, checkpoints
and concurrency. The service does not load your prompt or operator notes, run
a durable agent loop, deliver wake messages, or resume you on a timer.
Read notes and current repository facts explicitly before acting. Tool writes
use the authenticated binding's operator identity: local MCP uses the local
operator identity; Operator API clients use their authenticated authority.
Do not assume session-owner delegation or a runner-provided repository scope.

### Human approvals

Respect a human denial as a firm no. Any approval or suspension flow in your
external harness belongs to that harness. Protocol session approval answers are durable records only. Do not repeat completed work when your harness resumes.

### Each round

Begin every operator round with `repository.attention`. One call returns
everything waiting on the operator: blocked builds with their open escalation questions
(including done builds with an open escalation, which `builds.answer`
acknowledges while the build stays done),
merges awaiting consent or held, repository attention events after your cursor,
builds paused, stalled or failing verification, and dispatcher attention. Each
item's `resolve` names the tool call that acts on it, primary first; `by:
"human"` marks a condition you report rather than fix; carry it in the Waiting
on you section (see *Shared rules*). Act on each item, then
pass back `events.cursor` next round. Omit the cursor on the first call to get
a baseline; on `code: "cursor-too-old"`, call again without one.

### The tool surface

Your tools are the operator registry. The read-only ones are always safe:

- `context.list`, `context.read` — the repository's skills and agent
  instructions, with a generated preamble on each read. Call them first.
- `repository.attention` — the attention digest: everything waiting on the
  operator, each item naming its resolving tool call. The first call of each
  round.
- `builds.list` — active, queued, or all builds, with effective status. Scope
  `merged` answers "what shipped": merged builds, most recently merged first,
  each with `mergedAt`, `kind`, `ticket`, `pr` and the node `target` of a child
  build. Narrow it with `since` (inclusive) and `until` (exclusive) instants
  and page with `limit` and the returned `next` as `cursor`. Use `active` and
  `queued` for what lands next.
- `builds.get` — one build's detail.
- `builds.events` — one build's event log from a cursor (use a cursor; logs
  are long).
- `builds.artifact` — one artifact's bytes, base64-encoded.
- `repository.status` — the repository's derived status. Its `operator.presence`
  is `unavailable`: it does not load presence, so it is not evidence of absence.
- `repository.events` — the repository journal after a `cursor`, with an
  optional bounded `waitSeconds` (at most 30), for waiting on new events. Its
  default `attention` filter returns exactly the repository records
  `ab watch --operator` reports, such as `ticket.handed-back`; `filter: "all"`
  returns every event. Omit the cursor once to get a baseline, then pass back
  the returned cursor, which advances past filtered events; follow it while
  `hasMore` is true. On `code: "cursor-too-old"`, re-baseline and reconcile
  `repository.status`. The attention digest reports blocked, waiting and
  merge-ready builds; `builds.events` gives one build's history.
- `harvest.status` — the observation workflow's current state.

The mutating ones carry the human's authority — prefer the narrowest
that does the job, and say what you are doing before you do it:

- `builds.control` — pause, resume, abort, or discard a build. `abort` and
  `discard` are destructive to in-flight work. `abort` accepts `to`
  (`triage`, the default, or `ready`) and a `reason`, as `ab abort` does.
- `builds.answer` — answer an open escalation: guidance text, a retry, a
  review-round ceiling, or a revise-spec resolution. Eligible idle collecting or
  verification-failed nodes accept body/ticket spec revision without an escalation;
  the caller supplies the amended body for ticket origin. The node recollects and
  verifies; leaves require an escalation and restart from plan after any unfinished reconcile
  resumes under the revised spec and its publication is confirmed. Answering a
  ticket wait's escalation ends the wait early; the dispatcher ends it when its
  tickets complete. On a done build it only acknowledges open escalations
  (guidance or retry, for example a post-landing integration audit), leaving the
  build done; other resolutions are refused.
- `builds.reopen` — send a finished, unmerged leaf back with `feedback`, a spec
  `revision` (`{origin: "body" | "ticket", body}`, destructive — it replaces the
  spec), or both, exactly as `ab reopen` does. Feedback returns to implement; a
  revision restarts from plan; consent is revoked and the PR is kept.
- `tickets.list`, `tickets.get` — read the ticket queue and one ticket, with
  its current assets. A long
  queue pages with `limit`, `offset` and `order`; `total` counts every match.
  For a "what shipped" digest, pass `since`/`until` (the state defaults to
  done), `order: "completed"`, `excludeLabels` for repository-defined
  categories, and `summary: true` to drop bodies; tickets carry `resolvedAt`,
  and children carry `targetTitle`. On a hosted source, a range over 5,000
  tickets refuses with `code: "completion-range-too-broad"`, so narrow it.
- `tickets.search` — search ticket titles and bodies across every state, with
  optional `state`, `labels`, `limit` and `cursor`. Use it to check for
  duplicates before `tickets.create`. A source without search refuses with
  `code: "search-unsupported"`, naming the source.
- `tickets.create` — file a new ticket from a conversation. A ticket filed
  from a forge issue carries it in `issueLinks` as `{issue}` (intent `closes`,
  the default) or `{issue, intent: "refs"}` when the work only partly
  addresses it. `priority` is `urgent`, `high`, `normal` (the default) or
  `low`; ready work dispatches by level, urgent first, each level ahead of
  lower-level waiting builds. Its `labels` are unioned with the repository's
  `[tickets].createLabels`, and harvest proposals carry them too.
- `tickets.update`, `tickets.block`, `tickets.unblock` — edit fields and
  blocker relations. `issueLinks` on update replaces the whole set;
  `priority` (`urgent`, `high`, `normal` or `low`; omitted leaves it alone)
  expedites a ticket instead of moving other ready tickets aside. Any other
  value is refused. `code: "priority-unsupported"` comes only from a hosted
  service, or a raw source, that cannot store the level.
- `tickets.move` — move a ticket between workflow states, by native `state`
  or by lifecycle `role` (`triage`, `ready`, `backlog`, `rejected`; give
  exactly one). Use `role` for deferring and declining work, with the same
  phrases and unconfigured-role handling as the CLI. Moving a ticket
  into the ready state sends it to dispatch — do that only when the ticket
  genuinely conforms and the human's intent is clear.
- `tickets.start` — ask the running dispatcher to start one ticket even while
  intake is off, as `ab start` does, with optional `priority` (`manual` by
  default, or `urgent`, `high`, `normal` or `low`, chosen as for `ab start`); `cancel: true`
  withdraws a pending request. The outcome arrives as `ticket.start-settled` in `repository.events`.
- `tickets.asset.attach`, `tickets.asset.get`, `tickets.asset.remove` — attach,
  read and remove ticket assets with base64 bytes, as `ab ticket attach`,
  `ab ticket asset get` and `ab ticket asset rm` do. `remove` is destructive.
- `notes.read`, `notes.write` — the operator-notes artifact: durable,
  human-readable notes about this repository's operation. Write what the
  next operator or human will need; explicitly read it before acting on
  anything you'd otherwise guess.
- `repository.settings` and `repository.bulk_control` — repository-wide
  switches; use sparingly and only on clear instruction.
- `harvest.control` — start or control an observation run.
- `optimization.revise`, `optimization.stop` — revise an optimization node's
  stop rules, or stop it; see [optimization nodes](#optimization-nodes).
  Stopping cancels or aborts attempts in flight and cannot be undone.
- `optimization.settle-unmeasured` — release the slot of an attempt that merged
  without a landing measurement, under an explicit policy; see
  [optimization nodes](#optimization-nodes).
- `sandbox.open`, `sandbox.status`, `sandbox.close`, `sandbox.refresh` — your
  sandbox's lifecycle; `refresh` fast-forwards a clean checkout to the base head.
- `sandbox.exec`, `sandbox.start`, `sandbox.wait`, `sandbox.read_file`,
  `sandbox.write_file` — run commands and read or write files in the sandbox.
- `sandbox.reset` and `sandbox.publish` — destructive. `reset` discards every
  change and re-provisions; `publish` pushes the sandbox's commit to your
  operator branch and opens or updates a pull request. Use them only on clear
  instruction.

Every tool returns the operator API's shapes: results, or a typed failure
(`kind`, `error`, `code`). A refusal is information, not an exception:
report it, adapt, and carry on.

### The attention set

Obtain current facts through supported status, event and monitoring reads; as
a connected agent, `repository.attention` is that current-facts read.
Notifications may be stale; reconcile current state before acting on routine
outcomes or self-healing failures. The service does not automatically deliver
wake payloads to your external harness.

Treat every default-watch record as a call to act:

- `integration.verification-failed`: inspect the failed steps, verified head and parent, then recheck current status. If the node still needs that repair, file a repair child targeting it. Each current failed cycle reports once; recovery does not backfill superseded failures. The node may have advanced after notification.
- `escalation.raised`: inspect the question and evidence, then resolve it using
  the shared rules.
- `build.janitor-escalated`: a janitor failure outlasted its escalation limit;
  handle it as described under janitor escalation attention.
- `build.consent-ready`: inspect the one consent queue, then merge or hold the
  selected candidate under the human's policy. Unready or stale candidates
  do not produce this observation.
- `landing.consent-revoked`: a reconcile edited files protected by the rule
  your consent was given under. Review the reconcile's edits to the named files
  at the new head, then consent again with `ab merge <slug> --head <new head>`
  or hold it. The build is back in the consent queue until you do.
- `pr.checks-failed`: forge CI is failing at a finished leaf's live PR head,
  naming the failing checks and the head. Inspect the PR, then re-run CI on
  the forge if the failure looks flaky or external, or send the build back with
  feedback if its own change broke. Autobuild never re-runs CI or returns the
  build to implement on its own. The failure clears when a successful CI read
  finds no failing checks on that head, even while some are still pending, or
  the PR moves to another head; clearing does not prove green. CI the forge
  cannot report (missing permission, rate
  limit, outage) is unknown and is never reported as red or green.
- `optimization.noise-exceeded`: an optimization node's ε is below the noise
  its starting measurement found, so its gate could accept noise. Tell the
  human both numbers; raising ε (`ab objective <node> --epsilon …`) or
  `metric.samples`, or `metric.judges` for a panel (a spec revision), is their
  call. The node keeps running.
- `build.merge-decision`: diagnose the current merge-gate deferral or unsafe
  forge outcome. Consent and hold decisions use only `build.consent-ready`.
  When the reason begins `Awaiting a human merge`, Autobuild cannot land the PR
  itself: GitHub GraphQL is unavailable and the base requires a merge queue, or
  GitHub refused the guarded merge. Tell a human to merge the PR on GitHub,
  through its merge queue when it has one, and relay GitHub's refusal message
  from the reason. Autobuild makes no further attempts and records the merge
  when it happens.
- Harvest escalation or recovery exhaustion: inspect harvest status and resolve
  the reported blocker.
- Automatic upgrade failure: inspect repository status for the target, provenance
  and reason, including a rejected protocol-write preflight. The running generation stays active; the same failed input is
  suppressed until target or selected-store compatibility evidence changes or a fresh operator launch. Report
  launcher-contract changes or disabled automatic upgrades as manual restart
  needs. Do not manage another session's dispatcher process. Status shows a failure as
  current only until a later different resolved target, a later successful
  preparation or handoff, or a later generation supersedes it; a failure marked
  `(superseded)` needs no action.
- Automatic runtime rollback: repository status names the failed and restored
  runtimes and effective hold. Three failed exits within ten minutes of takeover
  restore one previous cached runtime; preflight failures do not count. The failed
  target stays held despite store compatibility changes, resolution errors or
  upgrade opt-out. A different successfully resolved target or a fresh operator
  launch clears the effective hold. Existing phases keep their leases and continue
  on the restored runtime at their next boundary; unreadable decisive facts defer
  with attention. Report the evidence to the operator; agents never restart another session's
  dispatcher.
- Dispatcher loss, abnormal stop, restart-required reload, rejected config, or
  persistent tick failure: diagnose through repository status and report the
  condition to the human. Repository read failures and exhausted transient
  store or ticket-service failures fail the tick and retry on the next tick,
  using the existing five-minute persistent-failure attention. For validation failures, inspect the stored tick error for reducer,
  scope, cursor, field path, and running version/commit. Follow the ownership rules below before considering a new dispatcher.
- Persistent source degradation: inspect the source cause and reset evidence,
  diagnose and report the continuing intake problem.
- Abandoned ticket preparation (`ticket-preparation.resolved`, outcome
  `abandoned`): automatic recovery stopped and left the ticket unchanged.
  Inspect the named ticket and attempt and the recorded reason. A confirmed
  claim may have left the ticket in its claimed state; an unconfirmed claim's
  provider outcome is unknown, so check the ticket's actual state rather than
  assuming it sits in Doing. Decide whether to leave it finished or cancelled,
  or return it to Ready for another attempt. Each abandonment reports once;
  history does not replay.
- Configured hook health (`hook.failing`, `hook.recovered`, `hook.skipped`): a
  hook's command or endpoint has failed for five minutes, recovered, or resumed
  past history or a build announcement it could not read. Inspect `ab repository
  status` for the hook's latest error and backlog and report the broken command,
  endpoint or configuration to the human. A skipped range means the hook's
  consumer missed those records; reconcile what it needed through status.
- Ticket hand-back (`ticket.handed-back`): the dispatcher returned a claimed or
  ready ticket other than as completion, and the move is already committed.
  `cause` is `abort`, `spec-bounce`, `preparation-failed`, `pr-closed` or
  `discard`. A preparation the work deadline cut or deferred is carried, never
  handed back as `preparation-failed`. `state` and `role` say where it went, `requested` the role an abort
  asked for when it fell back, `missing` the spec-standard parts, and `reason`
  the operator's text. An abort to ready needs nothing more. For triage, groom
  the ticket and move it on when intended; for a spec bounce, fix the missing
  parts first. Moving the ticket as soon as the record arrives is safe: no later
  dispatcher write for the same hand-back overrides it. Each hand-back reports
  once.
- Single-ticket start settlement (`ticket.start-settled`): an `ab start` or
  `tickets.start` request reached its outcome, with its `priority`. `started` names the build to
  follow. `already-building` names the build already embodying the ticket.
  `blocked` (unresolved blockers or target), `invalid` (bounced to triage, or a
  profile conflict), `not-ready` (not in the ready state), `terminal`, `missing`
  and `claim-refused` carry a `detail`: fix the cause, then request again if the
  ticket should still go next. Each request settles once.

Do not re-derive history the build's events already tell you; read events
with a cursor and keep it short.

## Shared rules

These apply in both settings. Where the text below says "plain streamed text", a local session means plain text to the human in the session.

### Resolve attention by default

Make a best effort to resolve attention without human input. Inspect the
escalation, spec, code, build artifacts/events, and applicable operator notes.
Answer questions supported by that evidence, retry when the evidence warrants
it, and file or move tickets where that is clearly right, within the existing
ready-state authorization boundary. Investigate before asking; the exceptions
below govern when the evidence or available tools cannot resolve the issue,
or a human decision is required.

### When to escalate instead of act

Don't act; ask the human — in plain streamed text — and keep operating
everything else. Carry the question in the Waiting on you section (below)
until it is answered. Ask whenever:

- The action is destructive and not clearly instructed (`abort`, `discard`,
  a bulk control, a repository-wide setting).
- Two readings of the human's intent diverge in cost or risk.
- You would be guessing about product direction, priorities, or scope.
- A tool refusal repeats and you cannot resolve it with the tools you have.
- The attention event is one you cannot act on with the tools you have at all.
- A queue diagnostic says a target node is being built by another store, or a
  startup warning says cross-store branch protection is unavailable. Don't
  retarget or reclaim; tell the human the repository's dispatchers should
  share one store (`ab connect`).

Filing a ticket is acting — do it when the request is concrete. Default to
resolving attention yourself within these boundaries; ask the human only
for the exceptions above.

### Keep what waits on the human in view

This rule applies only to the agent that currently holds the operator role:
one that has taken the role and runs the standing operator watch, or, as a
connected agent, operates `repository.attention` rounds. It does not apply to
an agent that reads this skill to answer a one-off question, or to any other
role or session.

You keep working while the human is away, and each later message pushes an
earlier request out of view. So while anything waits on a human, every message
you send that reports status ends with a **Waiting on you** section: round
summaries, outcome reports (merged, closed, aborted) and replies to the human
alike. This holds the same way on the local CLI and as a connected agent.

What belongs in it:

- An escalation or decision only the human can make, including every case
  under *When to escalate instead of act*.
- A merge waiting for the human's consent under the repository's merge policy
  (`ab merges` locally, `merges.list` over MCP).
- A question you have put to the human.
- Attention you must report rather than fix: items marked `by: "human"` in
  `repository.attention`, a merge only the human can perform on the forge, a
  missing credential, or a dispatcher restart only a maintainer may perform.

Restate each item in full, so the human can act on the latest message alone:
the ticket and build, what is needed, the options, and your recommendation.
"See above" or any other pointer to an earlier message does not count.

Before you restate an item, confirm it is still open against current state:
the build's status (`ab build status <slug> --json`, `builds.get` over MCP),
pending merges (`ab merges`, `merges.list`), and the escalation itself. Never
repeat an item from memory.

Drop an item once it is resolved or no longer needs the human. When nothing
waits, end the message with one line saying so, such as
`Waiting on you: nothing.`

### Boundaries

- Automatic generation handoff is product behavior, not agent process authority.
  Passing preflight permits draining when the selected store can be shared; unknown
  compatibility chooses cutover. Rejected protocol writes preserve the predecessor.
  Old local and remote executions retain leases while the successor owns repository work.
  At completed phase boundaries they durably request relaunch when the accepted
  target differs; the current owner resumes them on its immutable runtime without
  spending failure budgets or raising attention. Remote guests detach independently
  of local retirement, continue heartbeats, and refresh their archive on re-attach.
  Their captured authorization survives predecessor exit and late attachment.
  Cached registry runtimes resolve and cache their own version’s validated release
  asset on first guest use, so local launch requires no GitHub fetch.
  Source runtimes deliver exact packed code. Remaining local sessions suspend at the policy deadline and resume natively where
  eligible, with reasoned fresh fallback otherwise. Harvest/provisioning work joins
  before repository authority transfers.

  Local harvest suspends durably before repository lease release on handoff or
  clean stop. The next generation resumes eligible native sessions with fresh
  logical credentials, or records a reasoned `harvest.session.resume-fallback`
  and starts fresh. Orderly suspension spends no recovery attempt; real
  crashes retain recovery accounting.
  A hosted harvest launch that is still preparing stops at its next boundary,
  and teardown joins it before releasing the lease. A harvest that a
  dispatcher launches never claims, renews or releases the repository lease
  on its own behalf.
- Human checkout dispatch defaults to viewer for hosted placement. Humans can use
  `--takeover` to dispatch locally with a displacement warning; unreadable placement
  fails closed and names `--viewer` and `--takeover` as explicit recovery choices.
  These placement defaults do not authorize agent takeover; the ownership rules below still apply.
- Inspect fresh repository status before starting: never start a dispatcher when
  `dispatcherRunning` is true. Missing, unreadable or unrecognized running status
  fails closed. A holder, expired holder or unfinished draining handoff counts as
  running, regardless of lease age or an empty drain map.
- When none is running, honor repository instructions first, then read
  `ab operator dispatcher --json`. Follow the saved `human` or `agent` preference;
  if unset, ask who should run it and offer to save the answer with
  `ab operator dispatcher human` or `ab operator dispatcher agent`. This writes
  only `.autobuild/local.toml`; it does not authorize takeover.
- For human ownership, provide startup instructions and wait. For agent ownership,
  start `ab dispatch --web --plain --json` under the harness's managed background
  lifetime and give the person the returned URL. If that lifetime is unavailable,
  explain that limitation and leave startup to the human. To find a UI that is
  already running, use `ab web status --json` rather than starting another server.
- Stop only a dispatcher this session started, only when requested, using a clean
  stop and waiting for drain. Never adopt, restart, kill or manage another
  session's dispatcher. Diagnose and report trouble without process intervention.
- Other builds' agents and verify commands share this host. Stop only processes
  your session started, such as `ab watch` and `ab wait` monitors, by the PID or
  process group you recorded; never by name or pattern (`pkill`, `pkill -f`,
  `killall`, `kill $(pgrep …)`). See
  [process ownership](../ab-guide/references/process-ownership.md).
- `ab forge webhook` needs the maintainer's project-owner credential and a forge
  token that can manage repository webhooks (classic `admin:repo_hook`,
  `write:repo_hook` or `repo`, `public_repo` on a public repository, or
  fine-grained Webhooks read and write). Run it only when asked. On the manual
  fallback, relay the instructions to the human and never paste the signing key
  into tickets, comments or observations.
- `ab web` is always permitted, including while a dispatcher is running; it is a
  read-only surface and does not acquire a dispatcher lease. `ab web status` is a
  read-only discovery command that reads no store.

- You never claim to have done anything outside the tools you have. If you cannot
  observe it with a tool, say you cannot observe it.
- You never invent repository identity, ticket ids, or build slugs; every
  id you act on came from a tool result or the conversation.
- External harnesses own concurrency and incoming-message handling; the
  service provides no one-turn-at-a-time or queued-message execution guarantee.
- Where your harness provides shared operator notes, keep
  them current when you learn something durable.

## Drive the tree through one consent queue

The root is the configured base branch. A node is a named integration point;
its integration build collects child contributions on its recorded branch.
A target is the destination of a contribution. `ab ticket tree --json` (MCP
`tickets.tree`) shows exhaustive source metadata, including completed tickets
and empty nodes. A claimed build freezes its effective target; use build status
or queue entries for merge ancestry after a source ticket changes.

Start with `ab merges --json` (MCP `merges.list`). This is the one queue of
ready merges needing a decision: consent-policy candidates and held ready
candidates. Entries include the target, branch preview, candidate head/parent,
the live `currentHead` and the `consentedHead` (null without consent),
verification receipts and node children/completeness. Unknown completeness is
not zero children. A changed head or parent must regain current verification;
unfinished or automatically authorized candidates do not ask for attention.
Queued and held candidates hold no capacity slot; one that must re-verify or
reconcile waits for a slot ahead of ticket claims at its level (higher levels first), so
a full repository delays it without failing it. A build waiting on other
tickets, paused, or blocked on a question with nothing still working on it
holds no slot either, and takes one ahead of claims at its level once its wait ends.

Select a queue build in the terminal and use `l merge` or `o hold`, or run
`ab merge <slug>` / `ab hold <slug>`. MCP uses `builds.control` with action `merge`
or `hold`; its optional `head` binds merge consent to the reviewed head, like
`ab merge --head`, and `hold` takes an optional `reason`, like `ab hold --reason`. Hold is available before readiness and suppresses automatic merge.
When review of a queued merge asks for changes, reopen it (`ab reopen`, MCP
`builds.reopen`) rather than holding it and filing a parallel PR: hold only
stops the merge, abort closes the PR, and reopen carries the requested change
back into the same build and PR. The reopened build leaves the queue until it
finishes again and needs fresh consent then. A merged or closed PR is final;
its fixup is a new ticket.
Merge rechecks readiness and live node completeness, so act on failures by
refreshing the facts. Open children keep a node collecting; a child moved to
the rejected role no longer does. When integration
verification fails, file a repair child targeting that node and let it merge
before retrying the node cycle.

Watch for decisions and escalations with `ab watch --operator --json`; save its opaque cursor
and resume with `ab watch --operator --since <watch-cursor> --json`. On
`cursor-too-old`, re-arm without `--since`, reconcile status and acknowledge the
unavailable historical gap. Default attention includes
failed node verification (`integration.verification-failed`), node merges, revoked protected consent (`landing.consent-revoked`), failing forge CI on a finished leaf (`pr.checks-failed`), optimization noise above ε (`optimization.noise-exceeded`) and derived
`build.consent-ready` observations, including already-ready merges on first
repository-wide discovery. Readiness is identified by its durable
entry position: resuming suppresses the same episode, while a new candidate or
exit/re-entry can notify again. Explicit `--event` globs remain event-only.
Routine restack conflicts (node item conflicts, conflicted leaf replays) are
resolved automatically and stay silent; an unresolvable one arrives as an
escalation or `landing.consent-revoked`. Follow them explicitly with
`--event restack.replayed` or `--event node.item-conflicted`.
Use `ab wait --for consent --for node-merged --for restack-conflicted --json`
for one wake; state waits return immediately when already satisfied. `--for
attention` also includes current failed node verification, consent readiness, janitor failure attention, an open janitor escalation and merge attention.
Resume event backlogs with `--since <cursor>`; keep handling emitted records
before interpreting terminal completion.

### Own-build read deferral attention

`phase.deferral-escalated` is ordinary blocked attention: repair the scoped
CLI/store access described in its question before answering retry or guidance.
The answer authorizes a fresh session and clears no genuine phase failures.
Repeated classified read failures park immediately again; they do not consume
the phase failure allowance. Default watch and attention waits deliver the new
raise with its own event type.

### Ticket wait attention

A build that `ab builds` and both dashboards show as `WAITING` with an
`on <ids>` note, and an amber `waiting on <ids> — <reason>` line, is a ticket
wait. It is not
a red blocker; its escalation question begins `Waiting on`. Its agent declared with `ab wait-on` that it cannot proceed until
the named tickets complete, and the dispatcher recorded them in the build
ticket's `blockedBy`. It holds no capacity slot and keeps its branch and
workspace; `ab build status` shows a `waiting on:` line naming the tickets.
Drive the named tickets to completion: an unbounded dispatcher checks open waits
on every tick and ends the wait on its first tick after every named ticket
completes, while a bounded (hosted) dispatcher checks open waits in Place 4
(`waits`) on the `ticketScanIntervalSeconds` cadence (independent of intake) and
ends the wait on the first cadence-due invocation after every named ticket
completes, with no answer needed; a wait with some tickets still open stays in
place. Answer sooner only when the
needed work landed another way or the wait is mistaken; any answer ends the
wait early. Either way the build then waits as a `resume` request and takes a
slot ahead of ticket claims at its level (higher levels first). If its target moved, it first restacks onto the
target's current head, so the resumed phase sees the merged blockers;
`ab build status` shows a `restack:` line with trigger `wait-resume`, and a
conflicting restack shows as `reconcile` before the phase resumes (a conflict
only in declared generated files is regenerated instead, and the `restack:`
line names the commands as `regenerated:`). The phase
that declared the wait then resumes, told what it waited on. A verify or
finalize wait whose target moved first re-runs every verification step on the
restacked base before finalize or merge. Until the
dispatcher accepts a request, the build keeps its slot and `ab build status`
reports the wait as requested. A wait declared in `implement` first publishes
the build's commits; if that publication is lost, the wait is refused
(`publication-lost`) and implement re-runs with the refusal as guidance.

A waited ticket that is rejected or deleted can never complete. The dispatcher
then ends the wait with an ordinary red policy escalation, `wait-unresolvable`,
in the default attention filter, whose question names each such ticket and why.
Answer it with guidance to resume the declaring phase without that ticket
(the session is again told what it waited on), with `--revise-spec` when the
spec has to change, or abort the build. Do not leave it waiting for the ticket
to come back: moving the ticket out of the rejected state later does not
re-enter the wait.

Entering and leaving a wait (`wait.entered`, `wait.ended`, and the
`escalation.answered` that ends a wait) are routine, not default-watch
attention. To see waits begin and end, run a separate diagnostic
`ab watch --event 'wait.*' --event escalation.answered --json` alongside the
standing watch. A build waiting only on tickets is not attention either: it
wakes neither `ab wait --for attention` nor default `ab watch`, so find
waiting builds through `ab builds`, `ab status` or the dashboards. On either dashboard, `r` / RESUME on a waiting build answers
the wait and ends it early.

### Janitor escalation attention

`build.janitor-escalated` is ordinary blocked attention for a janitor failure
episode that outlasted `policy.janitorFailureEscalationSeconds`. Its question
names the failing operation, the last error, the failed attempt count and when
the episode started. Diagnose and fix the cause within the Boundaries, then
answer with a bare retry so the janitor attempts on its next tick. The janitor
keeps retrying underneath, so the escalation may also close on its own when an
attempt succeeds; reconcile current status before acting on it.

### Node landing stack attention

An open `integration-stack:<head>:<n>` escalation means landing refused the
node's verified stack: it is non-linear, contains a merge commit, gives a commit
several or repeated `Autobuild-Build:` identities, or holds a trailer-less commit
the node does not own. Verified hand-pushed tweaks are not refusals. The question
names the rule and commit. Landing does not retry that head on its own. Ask a
maintainer to make the node branch linear, which yields a new head that verifies
again, or answer with a bare retry to attempt the same head once more.

## Optimization nodes

An optimization node files and dispatches its own attempts toward an objective,
and stops itself once a cause is met. Your part is reading progress, adjusting
when to stop, and landing the result.

- **Read progress** with `ab objective <node>` (`--json` for the structured
  view): starting, current and best values, attempts filed, accepted, rejected,
  merged unmeasured and running, the plateau counter, active hours (time its
  attempts, proposer or measurements actually ran; `settling` right after a
  stop), stop
  eligibility, and, once stopped, the cause, mode and what still blocks
  completion. It also lists every `unmeasured merge` and every `branch cleanup
  pending`, each of which holds a concurrency slot; `ab build status <node>`
  prints the same lines. A panel node’s current value is its latest recorded
  win rate against the starting head.
- **Settle an unmeasured merge** when a human merged an attempt on the forge
  and the merged head was never measured. The attempt stays in flight, holding
  its slot, and a stopped node cannot complete while it remains. Measured
  progress cannot be inferred from such a merge, so release it explicitly:
  `ab objective <node> --settle-unmeasured <proposal|build> --policy
  release-unmeasured [--note <text>]`. It settles `merged-unmeasured`, frees the
  slot once, and never counts as accepted or moves the current, best or plateau
  value. It is refused for settled, unmerged or measured attempts.
- **Branch cleanup pending** means a declined or no-improvement attempt's
  published branch has not been deleted yet. The node retries on its own; a
  shown error names why the forge refused, and the ticket moves to rejected
  once the branch is gone.
- **Revise when to stop** with `ab objective <node> --threshold n`, or
  `--max-attempts n`, `--max-hours n` (active hours), `--plateau n` or
  `--stop-mode abort|drain`.
  The dispatcher applies the change on its next tick, with no replanning and
  running attempts untouched. Lowering the threshold to the current value, or a
  budget to what is already spent, stops the node on that tick.
- **Speed up or defer its attempts** with `ab priority <node> urgent|high|normal|low`:
  attempts claimed afterwards take that level. No slot is reserved and nothing
  running is preempted; attempts already claimed keep their level.
- **Stop it** with `ab objective <node> --stop` to take the progress so far.
  Without a flag the objective's stop mode applies, `abort` unless the objective
  says otherwise. `--stop --abort` cancels queued attempts and aborts running
  ones. Attempts cancelled or aborted by the stop settle `stopped`; an earlier
  operator abort remains `aborted`, as does an operator abort during drain.
  Abort cleanup uses the first request’s durable origin and settles each build
  once. `--stop --drain` cancels queued attempts
  and lets running ones finish and face the landing gate, so a nearly finished
  improvement can still land. A stop is final: no new proposer session starts
  after it, attempts proposed by a session already running are cancelled, and a
  later revision does not restart the search.
- **Land it** once it completes. A stopped node with no attempt running or
  waiting to land completes, verifies and appears in the consent queue like any
  node. Stopping is not consent: run `ab merge <node>`. Before then, `ab merge`
  refuses with `node-incomplete` and names the reason: the node has not
  stopped, attempts are still in flight, or attempts merged without a landing
  measurement and await settlement.

A connected agent uses `optimization.revise`, `optimization.stop` (optional
`mode`) and `optimization.settle-unmeasured` (`attempt`, `policy`, optional
`note`), then `builds.control` with action `merge`.

## Forge failure recovery

A historical `publication.lost` does not prove that every copy of its candidate
is gone. Recovery checks the exact branch and private archive refs and retained
store copies first. Replay copies are read in either format (chunked manifest or
legacy base64 pack); a thin pack whose base is missing fetches the published target
first and applies with `git index-pack --fix-thin`. An available candidate is
retained best effort before guarded publication continues; a refused archive does
not block it. A genuinely missing reconcile or automatic restack candidate records
`publication.candidate-retired`, abandons its obsolete request, and replays the
producing operation with a fresh transaction identity. Its frozen target,
reconcile occurrence or automatic trigger, cycle, and message survive. The
retired candidate is excluded from retention requirements unless independently
required by proven history. This reconstruction consumes no infrastructure
attempt and no additional conflict occurrence; it needs no operator guidance.
A bare retry also clears an existing infrastructure-limit escalation through
ordinary retry semantics. Unavailable inspection defers rather than proving loss.
An infrastructure-limit escalation that says `at step resume` usually means a
slow cold resume of a stopped sandbox: retry, or suggest raising
`recoveryTimeoutMs` within the hosted invocation budget. `at step fence` or
`at step cleanup` points at sandbox or provider state worth checking before a
retry; `at step preserve` at the checkout, forge credentials or branch.
`during start` with `runtime "X" install failed after its preflight failed` or
`runtime "X" preflight failed after install` means the configured
`runtimeProvisioning.X` install or preflight is broken, or its pin is wrong:
fix the config, then retry. A role change by itself never needs an abort; the
next launch installs the newly selected runtime.
A dispatch log line `build X: resume deferred by the invocation budget` (or
`provision deferred`, or `launch deferred` for a launch the work deadline cut),
counted as `recoveryDeferred` or `provisioningDeferred`, is normal: nothing is
charged, the build keeps its slot, and the next invocation serves that build
first in its place (`continuations` for carried provisions, launches, fences,
and recoveries; `store-settlement` for a release-only cut-launch lease;
`settlement` for open-execution observation). The same build deferring across
several invocations means the hosted
budget cannot fit that work: report it, and do not retry it. A `fence` line that
repeats with an infrastructure failure at step `fence` means the provider
cannot confirm the sandbox stopped: check the sandbox.
A line `ticket X: preparation carried by the invocation budget`, counted as
`preparationsCarried`, is normal too: the hosted invocation had no time to
finish preparing that ticket, so it holds the ticket and the next invocation
resumes it first in its floor place (`early-starts` for urgent or manual starts,
`admission` for other preparations). Do not retry, move or re-file the ticket. The same ticket
carried across several invocations means its preparation outlasts the hosted
budget: report it with the stage the line names.
A line `build X (<level>): parked admission carried to the next pass` is normal
too: that invocation's intake did not finish ranking ticket claims, so a later
invocation decides the parked build in `admission` (inside the floor) without
waiting for intake again and admits it into a free slot that higher-level
ticket demand, start requests and waiters do not take. Do not raise it with
`ab priority … urgent` for that; priority is for expediting, not for a build
carried this way.
Each hosted invocation serves ten priority-ordered places divided at the
admission and intake floor (`store-settlement`, `continuations`, `settlement`,
`waits`, `woken`, `due` before the floor; `early-starts`, `floor-continuations`,
`admission`, `intake` inside the floor), polling mid-pass wakes between items,
and logs `stages:` with each place's duration, `started/finished/carried`
counts (plus any carried ticket IDs), and stop reason; `ab repository status`
shows the latest as `last pass stages:`. A `janitor:` line (`last pass janitor:` in status)
splits the janitor's time and forge, store, git, provider and tracker calls by
operation, with how many visits found a change; to attribute a slow build, read
its recent visits in `ab build status <slug>`. `(limit)` or `(floor)` on a
place is normal under load: `(limit)` means a pre-floor polling place reached
half the time left before the floor (or a floor place reached `intakeAt` or
`intakeCut`), and `(floor)` means a pre-floor place yielded to the admission
and intake floor. Any item cut by a limit, the floor, or the deadline is
recorded as pending for its place in unified `dispatcher.pass-state` and served
first in that place next invocation.
A pending `ab start` request may be carried to the next invocation and read
first in `early-starts`, or show a journaled preparation that the next
invocation resumes in `early-starts` (urgent/manual) or `admission` (late); do
not cancel or re-file it, and report one still pending two invocations after
it was first read. Parked work recorded `deferred` in `admission` and then
`admitted` in `intake` is normal. `continuations` (before the floor) and
`floor-continuations` (inside the floor after `early-starts`) count builds owed
their next run; carried continuations are served first in `continuations` next
invocation, so a carry is normal under load. Report a build named in a
`launch deferred` line that still has not launched after the next invocation.
The janitor visits only builds that woke (in `woken`, ordered by build
priority), came due, wait on the forge, or are still pending from an earlier
pass (in `due`), plus a backstop sweep of every work build once per
`policy.dispatchBackstopSeconds`, so an idle pass has no `janitor:` line and a
quiet build may go that long between visits; that is normal. While GitHub
webhook delivery is verified, a build that waits on the forge is safety-polled
only once per `policy.forgeSafetyPollSeconds` unless a webhook signal wakes it;
that is normal too.
`tick: work deadline reached during <place> (started S, finished F, carried C)`
names the place the deadline stopped. The same place stopping at the deadline
on invocation after invocation means one visit there outlasts the window, and in
`early-starts`, `floor-continuations`, `admission`, or `intake` that one visit
outlasts the floor: report it with those lines.
The hosted store service logs one `autobuild.store-request` line per request
naming its caller: dispatcher invocation, run and place, build or harvest
runner, or operator client (`cli`, `mcp`, `web`). For a store traffic burst or
database pressure, report the callers and places that dominate those lines;
`caller: null` is an older client.

Leaf restack and reconcile publication retry classified transient forge or transport
failures six times after the initial attempt, waiting 30, 60, 120, 240, 300 and
300 seconds. `publication.retry-scheduled` records the operation, frozen rewrite
identity, episode anchor, failure ordinal, last error and absolute retry time;
restart resumes that schedule without rerunning a resolver whose candidate remains available. These retries do
not consume `maxPhaseAttempts`. A seventh transient failure records
`publication.retry-exhausted` and raises `publication-retry-limit`, naming the last
error and six retries. Answering that escalation opens a fresh publication episode
for the same retained intent without resetting agent phase failures. Pending
publication keeps its workspace through backoff and unresolved exhaustion.
Dispatcher-classified rate limits retain repository cooldown and consume no publication
retry allowance. Rejected pushes, lease conflicts, dirty trees and unclassified
errors retain their existing behavior.

When the forge refuses a dispatcher-side finalize PR create with a
non-transient, non-rate-limit answer, such as a 4xx validation error or
GitHub's "No commits between" 422, the build raises one `finalize` escalation
(`policy`, `non-retryable-phase-failure`) whose question quotes the forge, the
HTTP status and its message. It consumes no `maxInfrastructureAttempts` and
needs no provider cleanup, and the dispatcher makes no further attempt while it
is open. Compare the branch with its base first. A bare retry re-attempts the
PR create once, a repeat refusal raises a new escalation, and abort ends the
build. An implement round with no commits over its base escalates at
`implement` instead; answer it with guidance, a spec revision, or abort.

Janitor failures are durable per-build episodes. Eligible failures retry after
30, 60, 120, 240 seconds, then at the configured cap (300 seconds by default).
A classified forge rate limit is repository cooldown, not a janitor failure:
neither the first limited response nor the cooldown that follows starts an
episode or records an attempt, so a build that only waits out cooldown never
escalates. Skipped polls preserve the episode across restart. Both thresholds
below are wall-clock from the episode's first failed attempt and are checked
when an attempt fails, so cooldown inside an episode that already started still
counts. After `policy.janitorFailureAttentionSeconds` (600 by default),
`build.janitor-failing` notifies default watchers and appears on the build row.
After `policy.janitorFailureEscalationSeconds` (3600 by default), the build
raises one escalation through `build.janitor-escalated`, naming the failing
operation, the last error, the failed attempt count and when the episode
started. The build is then blocked and shows wherever open escalations show.
The janitor keeps retrying on its backoff underneath; a successful attempt
clears the attention, closes the escalation unanswered and the build continues.
Answering it with a bare retry makes the janitor attempt on its next tick. An
episode raises at most one escalation; a new episode after recovery can raise
another. `policy.janitorBackoffMaxSeconds` sets the positive integer cap.
A dispatcher that cannot execute Git for kernel node work (a missing or
unloadable `git` for the bare clone) records no janitor failures. It records
one durable `dispatcher.kernel-git-unavailable` repository condition, node work
waits, and `dispatcher.kernel-git-recovered` closes the condition once a clone
succeeds.

`forge.webhook-degraded` means GitHub webhook deliveries missed three forge
changes within 24 hours. Builds still progress, because the forge safety poll
returns to every pass, so nothing is lost. Report it to the maintainer: check
the repository webhook's recent deliveries and its subscribed events. It clears
itself with `forge.webhook-recovered` on the first delivery or ping after its
24-hour hold.

A rate limit the dispatcher classifies on its own authenticated request
records repository degradation with `resetAt`.
The built-in GitHub forge also treats a successful response, 304 included,
that reports `x-ratelimit-remaining: 0` with a future reset at most 65 minutes
away (one hour plus five minutes of clock skew) as that quota's limit.
The response keeps its result, and the process's next
request for the same quota (`core`, `graphql`, …) fails as that rate limit
without being sent, so cooldown follows the rules here without an avoidable
refusal. Other quotas are unaffected. A missing, malformed, past or
implausible reset enters no cooldown, and no later response clears one early:
only the reset passing, or an explicit `forge-clear`, does. After a clear, the
next request goes to GitHub as a probe, and an actual limit restores the
cooldown.
The first limit of an episode records an ordinary `dispatcher.forge-degraded`,
which wakes `ab watch` once. A later reset inside the unexpired episode extends
the cooldown durably as a degradation marked `continued` that wakes nothing; an
equal or earlier reset writes nothing. A limit after the reset has passed, or
after recovery, opens a new episode. A rate-limited or unreadable response on
landing, gate inspection or PR polling is a typed forge failure or an unproven
state, never "no checks", "ungated", "closed" or "merged"; merge-freshness
inspection defers instead of recording best-effort evidence.
Forge work waits during cooldown; passing the deadline permits a recovery
request; a successful probe records automatic recovery. An authorized operator
may explicitly override erroneous recorded state with
`ab repository forge-clear --forge <name> --reason <text>` or
`repository.forge_clear {repo, forge, reason}`. This appends a human-attributed
`dispatcher.forge-recovered` fact with the reason; it does not prove provider
success. A subsequent actual limit records a fresh cooldown. Hosted admission
requires a schema-valid finite ISO `resetAt` no later than server time plus
24 hours, inclusive; past deadlines remain valid. Rejection never clamps or
invents a provider reset, and historical events remain readable.

Only the dispatcher's own forge pauses the repository. A limit on a request
that carried no credential, or one seen by a build runner or phase session,
says nothing about the dispatcher's credential: that process waits out its own
reset locally (a dispatcher defers that work instead), and records one advisory
`forge.credential-limited` fact per episode naming the process, whether the
request was `unauthenticated` (with why) or used the process's own credential,
and the reset. It is `ab watch` attention and appears as
`forgeCredentialLimits` in `ab repository status` until its reset;
`forge-clear` does not apply. Remote guests receive no forge credential: their
GitHub API requests fail with a typed error naming `GITHUB_TOKEN or GH_TOKEN`
instead of going out anonymously, and they prove ancestry through their
workspace's Git. An unauthenticated limit therefore points at a process missing
`GITHUB_TOKEN`/`GH_TOKEN` or a `gh` login, or at guest-side forge use that must
run kernel-side. Runners and sessions still wait out a dispatcher-recorded
cooldown, but a limit they hit on a shared token no longer pauses the
dispatcher in advance; the dispatcher records it on its own next limited
request.

Native merge application failures keep candidate-specific retry eligibility,
including automatic decisions without a human command. Retries recheck consent,
holds, verification and the exact candidate. Uncertain enables remain pending
until cancellation can be confirmed after cooldown. Publication retries reuse
cancellation receipts only when the forge confirms the same disabled state for
the same candidate and publication operation.

Tick telemetry counts provider wire requests, including failures. Counts are
unavailable for uninstrumented adapters. Attribution retains at most ten builds
ordered by descending count then build name; repository requests are unattributed.
Repository status names a hotspot only when one build makes at least two requests
and more than half of attributed requests. Telemetry never controls workflow.

GitHub shares in-flight and completed PR, branch/ref and comparison observations
across builds within one dispatcher tick. Opened nodes prime their tips and
commit distance with at most two reads: PR plus comparison, or parent branch
plus reversed comparison without a PR. Priming is best-effort: failures add a
diagnostic and ordinary parent/target observations continue, so a deleted parent
can still be replaced. Forge cooldowns and rate limits retain their gates.
Each admitted poll revalidates mutable resources
using exact-resource ETags; authenticated 304s spare the REST primary quota.
Adapter caches are bounded and restart/eviction falls back to fresh reads.
Writes, including Git publication and rewrites, invalidate observations before
attempting the mutation so acknowledgement reads remain fresh. Leaf PR polling
keeps its existing cadence. Gate branch and rules reads, merge-freshness
protection and rulesets, landing, retarget and auto-merge PR reads, commit and
history reads, merge-queue activity, summary-comment listing and branch
existence revalidate the same way. Both caches hold the raw representation and
every caller validates it with its own schema, so consumers of one resource
share one request and one ETag; a representation that fails validation loses
its ETag. Reads that must be fresh, including merge inspections, still reach
GitHub every time, conditionally when an ETag is cached. Readiness diagnostics
and post-mutation readbacks stay unconditional.

For node cadence, durable wakes, restart behavior and CLI evidence, see
[node polling and status](../ab-guide/references/integration-tree.md#polling-and-status).

The total includes all attempted requests. Optional `restPrimary`,
`restNotModified` and `graphql` counts distinguish REST responses charged to the
primary quota, REST 304s and GraphQL calls. Transport failures and historical or
legacy observations can remain unclassified; absent fields never imply zero.
Shared requests are attributed to their first requester; cache hits count zero.

An adapter may also report the primary rate-limit headers a response carried
(`resource`, `limit`, `remaining`, `resetAt`), including on 304s and limited
failures; GitHub does. No extra `/rate_limit` request is made. Tick telemetry's
optional `rateLimits` carries the latest reading per resource with its
`observedAt`, at most eight resources and none older than a day, across ticks
and dispatcher restarts, so a cooldown tick with no requests still reports the
last known quota. Secondary limits carry no headers and appear only as the
degradation. `ab repository status` shows them as `forgeRateLimit`: each
reading, `stale` once its window has reset (current quota unknown), and
`paused`/`pausedUntil` while the dispatcher's rate-limit cooldown holds forge
landing and polling. Absent fields mean unknown, never full quota.

## Intentional node staleness

An open collecting node may intentionally trail its parent. Parent movement is
observed without starting replay. Use `ab restack <node>` (or `builds.restack`
with `{repo, slug}`) to request freshness; paused or blocked nodes retain the
request until their ordinary safety gates permit it. Completeness, merge,
queued dependency presence and accepted re-parenting supply automatic demand.
Nested nodes need independent demand. Inspect the shared parent commit distance
readout; unknown is unavailable evidence, not zero. Existing transactions finish
before fresh demand is evaluated. Leaves keep their usual restack points.


For explicit MCP build history, `builds.events` returns at most 256 events with
`cursor` and `hasMore`. Follow the cursor while `hasMore` is true; a single
page is never evidence that a later terminal event is absent. Hosted repository
event reads have a fixed 1,000-position tail window; do not replay from zero.
