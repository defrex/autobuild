---
name: ab-guide
description: Authoritative reference for the autobuild system as installed in this repository - the build lifecycle (grooming, dispatch, plan, plan-review, implement, code-review, verify, finalize, reconcile, merge), the complete autobuild.toml configuration surface, how `ab init` and `ab upgrade` treat config and vendored skills, and what each installed ab-* skill is for. Use when asked about how autobuild works or why a build did what it did; when editing autobuild.toml; when adding or changing a verify or finalize step; when configuring roles, runners, models, policy limits, dispatch, or ticket sources; when reading, editing, or upgrading the installed ab-* skills; when a question mentions autobuild, autobuild.toml, or the `ab` CLI; or when writing the product's own name in prose, documentation, or a UI string.
---

# Autobuild system guide

Install Autobuild in the target repository with `bun add -d --exact @defrex/autobuild`.
Here, `ab <command>` means the repository-installed CLI; run it as
`bun ab <command>`, for example `bun ab init`.

Reference material for an agent working on a repository that uses autobuild.
This skill describes the *system*. It drives no phase and changes no files.

## The integration tree

The configured `baseBranch` is the root. Work tickets are leaves; finite node
builds collect child contributions, verify their exact head and parent, and merge
under ordered policy. Targets freeze at claim; blockers are a separate graph.
Idle nodes consume no runner capacity and empty nodes have no PR.

- [Nodes, targets and the operating model](references/integration-tree.md)
- [Merge policy, examples and forge requirements](references/merge-policy.md)
- [Restacking, identity and recovery](references/restacking.md)
- [Optimization nodes](references/optimization-nodes.md): when to use one, a run end to end, grooming the objective, the `autobuild-objective` marker, objective schema, refusals, paired harness-pinned measurement and the noise check, revisions, derived progress, the proposer phase, attempt priority, and the landing gate and attempt settlement, active hours, stopping and completion.
- [Migration from 0.x](references/migration-1.0.md)
- [Moving ticket sources](references/ticket-migration.md): recorded migrations preserve in-flight build continuity.
- [Process ownership](references/process-ownership.md): on a shared host, stop only processes your session started, by recorded PID; never by name or pattern. Also how to read a signal-killed verify report.

## How to use this skill

For first-time or existing-repository installation, including the local versus
Vercel decision and readiness check, follow the canonical
[repository setup procedure](references/setup.md).

Two rules come first, because they govern everything below.

**The repository decides its own configuration; this guide only describes the
system.** For anything repository-specific — what verify steps run here, which
runner a role uses, what `test` actually invokes — read the repo, not this
document:

- `autobuild.toml` at the repo root — the live configuration, layered in that
  checkout with an uncommitted `.autobuild/local.toml` when one exists (see
  [Local overrides](#local-overrides)).
- `.agents/skills/ab-*/SKILL.md` — the installed skills *as this repo edited
  them*. They are editable by design, so the vendored copy may deliberately
  differ from the distribution's default described here.
- The project's own `CLAUDE.md`, `README.md`, and docs.

When this guide and the repository disagree about the repository, the
repository wins. Quote its files, not this one, when answering "what does this
repo do?"

**Supply context for what the user asked; never prescribe what they didn't.**
This skill is background knowledge for the request in the current session. It
is not a mandate to audit or improve anything. If you notice a config you find
suboptimal — a missing verify step, a policy limit you'd set differently — that
is not a finding to act on. Make the change the user asked for, and nothing
else. Mentioning an unrelated observation at most belongs in a closing
sentence, never in a diff.

## The product's name

Autobuild is one word. Write it `Autobuild` in prose and as a proper noun, and
`autobuild` in identifiers, commands, paths, config keys, and other technical
contexts. Never split or hyphenate it — not in UI strings, documentation,
comments, commit messages, or tests. The one exception is a verbatim quotation
of a name owned by an external system: that system's spelling is its own to
choose, not this project's to correct.

## The lifecycle

A groomed work ticket becomes a leaf build and walks a **fixed pipeline**:

```text
spec → plan ⇄ plan-review → implement ⇄ code-review → verify:* → finalize
      epilogue: (pr.conflicted → reconcile → verify:*)* → merged or closed
```

- **Grooming and dispatch.** Work enters at Triage. Ingesters *propose*
  tickets; a human grooms them to the complete
  [spec standard](references/spec-standard.md) — what and why but never how,
  verifiable acceptance criteria, explicit out-of-scope, and evidence — and
  dispatches. Generated work cannot leave Triage un-groomed, with one
  exception: an optimization node's proposer files attempts straight to ready,
  because grooming the node's objective and budget is the dispatch decision for
  them (see [optimization nodes](references/optimization-nodes.md#proposer-phase)). The dispatcher
  claims tickets that pass the `[tickets]` ready
  gate — by level, `urgent`, `high`, `normal`, then `low`, each level in the
  source's order —
  chooses a short immutable slug from the final conforming spec, and
  starts builds up to the top-level `capacity` bound, after slots reserved for
  integration nodes awaiting verification, reconcile or propose, for finished builds
  waiting to re-verify or reconcile, and for builds resuming after an answered
  escalation, a resumed pause or an ended ticket wait.
  Free slots go to `manual` start requests, then, for each level from
  urgent to low, that level's waiting work, then its start requests and
  ready tickets. A build takes its ticket's level, decided at claim (a
  non-`manual` start request sets the request's level instead), and
  `ab priority <slug> urgent|high|normal|low` changes an active build's
  level. An optimization node's attempts claim at the node's current
  level instead, so `ab priority <node> urgent` speeds up its attempts
  claimed afterwards. Priority orders free slots only.
  `capacity` counts slots. A build takes one by admission and holds it while
  Autobuild owes its next move, runner or not. It holds none while it waits on
  the outside world (paused, blocked on a question, waiting for a merge
  decision, merge gates or other tickets), though it keeps its workspace. A
  question does not release the slot while work Autobuild started goes on:
  other steps of its verify stage, or a recorded launch and its execution.
  Such a build keeps its slot through the answer and requests nothing. When
  a wait ends it waits for a slot again ahead of ticket claims at its level, so
  occupancy never exceeds `capacity`. In a hosted invocation whose intake does
  not finish, a parked leaf build held back for higher-level tickets is
  carried, and a later invocation decides it without waiting for intake,
  against the last recorded ticket demand. Waiting nodes and proposals are not
  carried. Priority never preempts a running build.
  With `[policy].maxOpenPrs` set, open-PR backpressure pauses new ordinary
  claims of `high`, `normal` and `low` tickets (not `ab start` requests) once that many root PRs are open and unmerged, until
  the count drains to `resumeOpenPrs` (below `maxOpenPrs` when the two are
  equal); urgent claims and in-flight work continue, and capacity is
  unchanged.
- **Ticket waits.** A work build that cannot proceed until other tickets
  complete parks without a slot. A phase agent ends its session with
  `ab wait-on <ticket-id>... --reason <text>`, a terminal that needs no
  ticket credential. In `implement` it requires a clean worktree and first
  publishes the build's commits; a failed local push writes nothing, and a
  lost remote publication refuses the wait. The dispatcher checks the ids on its next tick, while the
  build keeps its slot: an unknown id, the build's own ticket or an already
  completed ticket is refused, nothing is written to the ticket, and the
  declaring phase re-runs with the refusal as its guidance. Accepted, the ids
  join the build ticket's `blockedBy`, the build is blocked on an escalation
  whose question begins `Waiting on`, and it holds no slot while keeping its
  branch, workspace and completed phase work. That escalation alone is not
  attention: `ab wait --for attention` and default `ab watch` stay quiet,
  while status surfaces show the wait. An unbounded dispatcher checks open waits
  on every tick and ends the wait (cause `automatic`) on its first tick after
  every named ticket completes; a bounded (hosted) dispatcher checks open waits
  in Place 4 (`waits`) on the `ticketScanIntervalSeconds` cadence (tracked via
  `waitsCheckedAt`, independent of intake) and ends the wait on the first
  cadence-due invocation after every named ticket completes. While any named
  ticket is still open the wait stays in place. A named ticket that is
  rejected or deleted can never complete: the dispatcher instead raises an
  ordinary policy escalation, `wait-unresolvable`, naming the ticket and why.
  It ends the wait (cause `unresolvable`), shows in the default attention
  filter, and its answer resumes the declaring phase like a wait answer. An
  operator may still end a wait early by answering its escalation (cause
  `operator`). A build whose runner has stopped then waits as a `resume`
  request and takes a slot ahead of ticket claims at its level (higher levels first). If its target moved, it first restacks onto the
  target's current head (published work is replayed as one change, and a
  conflict reconciles first unless it is confined to declared `[generated]`
  files, which the kernel regenerates; with nothing published, the branch fast-forwards
  only when it has no commits the target lacks and no uncommitted tracked
  changes, and otherwise the restack fails without discarding them), so the
  resumed phase sees the merged blockers; an unchanged target resumes without
  a restack. The declaring phase then re-runs at the same round or attempt,
  except that a verify or finalize wait whose restack replayed cleanly
  re-verifies every step from the first, at a new attempt, before finalize or
  merge. `ab build status` shows a `waiting on:` line naming the tickets,
  and `ab builds` and both dashboards show the build as `WAITING` on them.
  Node builds cannot declare waits.
- **Failed preparation.** Durable preparation facts protect the claim-to-build
  interval. Caught failures return tickets to Ready (invalid specs to Triage),
  after build-ownership readback at the selected slug and, for a keyed attempt,
  the canonical slug its creation key derives. Unresolved attempts stay withheld
  and retry before intake, even at full capacity or with intake disabled. Unsafe
  ownership, an unprovable creation outcome, or externally changed/missing
  tickets end automatic recovery with a diagnostic `abandoned` resolution,
  reported once in that tick's dispatcher diagnostics and once as default
  `ab watch` repository attention, leaving the ticket unchanged. The resolution
  records whether the claim was confirmed; an unconfirmed claim's provider
  outcome is unknown. See
  [Ticket preparation recovery](references/restacking.md#ticket-preparation-before-build-creation).
- **Ticket assets** — files or folders attached to a ticket (see
  [Ticket assets](#ticket-assets)) are frozen into the build at claim and
  appear under `$AB_CONTEXT_DIR/assets/` in every phase, as inputs alongside the spec.
  A `design` asset is part of the contract: `plan`, `plan-review`, `implement`,
  `code-review`, and agent verify steps judge against it, as a contract on
  observable visual and reference outcomes, not on implementation. Other kinds
  are reference material.
- **`spec`** — the ticket's spec becomes the build's contract. The `ab-spec`
  skill is the human-interactive surface for producing it, and it runs *before*
  a build exists.
- **`plan ⇄ plan-review`** — the planner turns the spec into a plan and may
  select configured optional verify steps in its opening front matter; a fresh
  reviewer (no memory of prior rounds, by design) reviews both together and
  approves, asks for a revision, or escalates. The loop repeats until approval
  or a policy limit. Both phases check [implement-session fit](references/spec-standard.md#fit-one-implement-session)
  and escalate clearly oversized required work with a proposed split; see
  `ab-plan` and `ab-plan-review` for the evidence and split requirements.
- **`implement ⇄ code-review`** — the implementer executes the approved plan,
  committing locally; a fresh reviewer reads the diff against spec and plan.
  Same loop shape.
- **`verify:*`** — ordered stages, each containing one or more step phases.
  Members run concurrently and the next stage waits for every pass or skip.
  Normal transitions drain agent session settlement before stage-local shutdown;
  parent shutdown and session budgets remain active. A member's session is
  ended once its step has an outcome, before the next stage or finalize.
  A failed stage sends every failed report to `implement` after its siblings
  settle; an optional `failFast` failure cancels unfinished siblings.
- **`finalize`** — the agent writes the PR description; the kernel opens the
  PR, sealing the build's [issue links](#issue-links-in-builds) first and
  writing their `Closes #N` / `Refs #N` lines when the forge supports them
  (a node child's own PR gets `Refs` lines only; its closing lines go into the
  root node's PR).
  `[finalize].steps` run afterward and are failure-tolerant. A
  content-producing step commits selected files locally and finishes clean;
  the runner pushes the exact descendant SHA and confirms forge readback before recording success.
- **Restacking and epilogue.** The kernel replays one net leaf change at verify
  entry, when a ticket wait ends and its destination moved, and when its
  destination moves while awaiting merge. Clean replay
  starts no agent; conflicts enter `reconcile`, then verification, except
  that conflicts only in declared [`[generated]`](#generated) files are
  regenerated by their commands with no agent. A clean
  replay after a verify or finalize wait re-verifies on the restacked base, and
  a clean awaiting-merge restack of a root-targeting leaf re-runs the steps
  opted in by `afterCleanRestack` before it lands. The leaf
  terminates **merged** or **closed**. Transient leaf publication failures park
  on a durable six-retry schedule, independently of agent phase attempts.
  See the [replay reference](references/restacking.md).

Integration builds use collect → verify → merge → close, with demand-driven node restacking,
repair children and source-aware reconcile as needed. Their exact-head/parent
verification differs from clean awaiting-merge leaf rewrites. See the
[node lifecycle](references/integration-tree.md#collect-verify-and-merge).
An optimization node measures its starting value and then alternates `propose`
and collecting: an `ab-propose` session reads the attempt ledger and deposits
proposals with `ab propose`, and the dispatcher files each as an attempt
ticket. See the [proposer phase](references/optimization-nodes.md#proposer-phase).

**Optimization nodes.** A node becomes an optimization node only when its spec
carries exactly one fenced block whose info string is exactly
`autobuild-objective`. A heading named "Objective", a plain `toml` block, a block
nested inside another fence, or prose describing an objective never counts. Two
blocks, a block that fails to parse or validate, an objective with no budget
limit, or a ticket source with no rejected role refuse the opening and name the
reason; the node never opens as a plain node instead. A work ticket carrying the
block is refused at dispatch. A spec revision of an open optimization node may
change the objective but cannot add or remove the block, and a plain node never
gains one. Grooming the objective is the dispatch decision for the node's
attempts: once the node is measured, its proposer files attempts straight to
ready, within the groomed budget, and each must pass the ratchet before it
lands. The marker rules and the objective schema are in
[optimization nodes](references/optimization-nodes.md).

To groom an optimization node, follow
the [grooming guidance](references/optimization-nodes.md#grooming-an-optimization-node):
measure the evidence, threshold and ε where builds run, and choose a budget
whose `maxHours` counts [active hours](references/optimization-nodes.md#active-hours),
the time attempts, the proposer and measurements actually run.

**Optimization attempts.** A child is an attempt when its ticket came from one
of the node's recorded proposals; it runs the ordinary work grammar. In every
phase of an attempt, `ab context` writes a derived `objective.md` and a manifest
`attempt` block: the purpose, the measurement command or judge panel, the
harness, ε, any threshold and the node's current value. In implement, `ab done`
refuses a contribution that changes a harness path, naming each path, before
anything is deposited or published, so code review never sees it.
`ab done --no-improvement "<reason>"` declines instead: it needs no commits,
skips review, verification and measurement, completes the build
`closed-unmerged`, and the dispatcher settles the attempt `declined` on the
node with the reason as the ledger note. A branch that an earlier implement
round published is deleted by the node before the ticket moves to rejected.
The flag is refused outside an attempt's implement phase. An attempt claims
at its node's current priority; nothing is reserved for it. See
[attempts](references/optimization-nodes.md#attempts).

**Judge panels.** A panel objective is measured by a panel of judge sessions
under the `judge` role. Each judge compares two harness-pinned variants,
labeled `A/` and `B/` in an order drawn per judge, in its own root outside
any repository, and ends with `ab judge prefer <A|B|tie> --reason "…"`. The
kernel records each judgment with its order in `panel.judged`; the candidate's
win rate counts ties as half. Judges can read nothing: with a remote store
they hold a write-only credential, and with a local store they save the
preference for the runner to record. Nothing they are given, including their
self-contained `ab`, names the repository or reveals which variant is the
candidate. Each judge follows the `judge` role's provider alternates, each
target a separate judge session with its own stream in the same root and
order; only the chain's last failure counts. A resumed run reuses recorded
preferences and reruns only judges without one. An attempt on a panel objective is accepted when its win rate
against the current node head reaches 0.5 + ε; otherwise it settles
`no-improvement`. A panel node judges its opening head against itself for its noise
check (its starting value is 0.5), and after each accepted attempt judges the
landed head against the starting head, recording that win rate as progress;
a panel threshold compares it. Its next child waits to land while a progress
panel is owed. See
[judge panels](references/optimization-nodes.md#judge-panels).

**Optimization landing.** A child of an optimization node lands only with a
fresh measurement of its exact head against the node's exact current head: an
attempt must improve by at least ε, any other child must not regress by more
than ε (for a panel, its win rate must reach 0.5 + ε or 0.5 − ε), and an attempt that edits a harness path escalates instead. Each
attempt settles once. An attempt that does not land, including one an operator
aborts, has its ticket moved to the rejected role: the one case in which the
dispatcher moves a ticket there. A declined or no-improvement attempt's
published branch is deleted first, and a failed deletion stays pending and
visible. A human forge merge whose merged head was never measured does not
count as accepted. The attempt stays in flight, holding its slot, until an
operator runs `ab objective <node> --settle-unmeasured <attempt> --policy
release-unmeasured`, which settles it `merged-unmeasured` and moves no value.
See
[landing and settlement](references/optimization-nodes.md#landing-and-settlement).

An optimization node stops once: automatically on a threshold, plateau or
budget cause, when the proposer is exhausted, or by hand with
`ab objective <node> --stop [--drain | --abort]`. Its stop mode then aborts or
drains the attempts in flight. It completes only after it has stopped with no
attempt running or waiting to land, and stopping is not consent: land it with
`ab merge <node>`. See
[stopping and completion](references/optimization-nodes.md#stopping-and-completion).

**Review severity is proportion to the spec.** Both review loops rate a
finding by what the defect costs against the spec's acceptance criteria and
the realistic operating conditions of the work under review, not by how
certainly it is a defect: `blocking` names an acceptance criterion the defect
defeats, `important` names a criterion or stated invariant it puts at material
risk. A true defect that puts no acceptance criterion at risk, breaks no
stated invariant, and is unreachable under realistic input is `ab observe`,
not a finding, and work carrying such observations is approvable. A reviewer
does not raise a bar the spec set: where the spec bounds a failure model or an
operating condition, a stricter model is not a defect, and hostile or
pathological input that the surface's contract does not promise to handle is
`minor` or an observation, unless a security boundary, an acceptance
criterion, or a stated invariant makes it material.

**The grammar is fixed.** `verify:*` and `finalize:*` are the *only* extension
points. There are no custom phases, no DAGs, no reordering — a repo extends
Autobuild by configuring verify stages and serial finalize steps. Ordered verify
groups do not add workflow phases or arbitrary dependency graphs.
If a request seems to need a new phase, say so rather than improvising one.

**Observation harvest is not a build phase.** On each dispatch tick, dispatch
measures both unclaimed observation count and drift: distinct other builds
merged after the oldest unclaimed observation. It starts when count reaches
`[policy].harvestThreshold` **or** drift reaches
`[policy].harvestMaxDrift`; zero disables drift. The originating build is
excluded even if it later merges, and only durable same-repository `pr.merged`
facts count. Either trigger claims the whole current accumulation and records
`count`, `drift`, or `both` on `harvest.started`, then dispatch runs one
repository-scoped workflow: deterministic `scan`, agent `synthesize`
⇄ fresh adversarial `review`, then deterministic `file`. Only approved
spec-standard proposals are created, in `[tickets].proposalState` — the triage
state unless this repository has named another one. The scan context exposes
existence and resolution for each distinct observation-origin ticket. Ledger
lifecycle is also scan-time context: filing refreshes existence and resolution
before allowing a join. Each same-source ledger ticket uses one fresh lookup;
hosted alias resolution shares that response. Missing, resolved, and foreign-source
ledger tickets cannot be joined. At filing,
matching-source origins are refreshed and every still-existing unresolved one
is unioned with the agent-declared `blockedBy` ids; missing, resolved, foreign,
and absent origins are dropped. Filing records declared and origin-derived
blockers separately, while duplicate ids appear only once on the created ticket.
If the ticket is already visible as ready while that create is still unfinished,
dispatch correlates its source creation key with the durable reservation and
withholds it without consuming capacity; it remains in queue depth with a
distinct durable diagnostic, then proceeds normally after filing settles or the
owning workflow stops. A repository journal, artifact stream, dedup ledger, and lease make every step
queryable and crash-safe without polluting `ab builds` or the fixed phase grammar. Claims
exclude observations until they are dispositioned or selectively released;
idle ticks launch no harvest agent. A non-retrying infrastructure failure parks
its run at the durable boundary. Before any new scan, dispatch recovers every
ordinary parked run in start order, even when later runs shadow it, with a
fixed two-attempt budget applied independently per run. Automatic and human
reopening share `harvest.resumed`; one human acknowledgement reopens every
ordinary parked run and acknowledges every exhaustion barrier. Claims,
artifacts, attempts, reservations, and filing facts stay intact, so completed
work is not repeated. After a run's bound, one atomic fact commits only
classifiable filed creates, still-valid frozen joins, and suppressions; missing
creates, tombstone/unknown joins, and otherwise unclassifiable members are
released as pending. A rejected store read remains retryable infrastructure,
while successfully read malformed content fails safe toward release. The same
fact raises a human-attention barrier. Acknowledging it permits a future scan
but never resurrects an exhausted run. Existing journals gain these semantics
on replay without migration; completed and deliberate escalated runs remain
terminal.

**Slug naming is not a phase.** For each new build, a tool-free one-shot call
proposes a lowercase kebab base of at most three meaningful spec-derived words.
The dispatcher owns a hard deadline, strict validation, and `-2`, `-3`, …
collision suffixes that skip this store's slugs, `ab/` or `ab-node/` build
branches already on the remote, and, for a workspace provider that creates
branches in the local checkout (git-worktree), branches that already exist
there, checked once at claim time. A forge without the remote capability
deduplicates against the store (and local branches) only and says so in a
startup warning. A missing or failed model proposal falls back to the first
three words of the kebab-cased title, so the proposal never blocks dispatch.
The branch check is not optional: if a remote or local lookup fails, or the base and its
`-2` … `-100` suffixes are all taken, the claim fails, no build is created, and
the ticket is handed back to ready for a later tick. The slug
and `ab/<slug>` (or `ab-node/<slug>` for a node) branch are chosen once;
existing builds are never renamed.
Naming inherits `[roles.default]` and can be overridden by `[roles.slug]`.

## Who does what

The **operator** is the role driving Autobuild through `ab` or MCP, normally
an agent. The **operator agent** operates the builds the repository's dispatcher dispatches, adopting new builds as they appear; a human may drive the same
interface directly. The human is **you**, or the **maintainer**. Human actor
identities and session ownership attribute authority to the authorizing account,
not to the agent driving the tools.

The distinctions that change an administrator's answer:

- **Agents supply judgment** — planning, reviewing, implementing, verifying,
  and narrow non-phase proposals such as slug naming or skill-conflict text. An
  agent never decides a transition or whether any proposal is valid enough to
  apply.
- **The kernel owns determinism** — phase transitions, gating, deduplication,
  convergence and stall detection. Outcomes come from the typed `ab` CLI, never
  from parsing an agent's stdout.
- **The BuildStore is append-only event logs.** The kernel reduces build status
  from each build stream; dispatcher settings and harvest state are reduced
  independently from the repository journal. Snapshots are never authoritative.
  Events record facts, never derived state.
- **The interactive dashboard is a Store-only frontend.** It owns the terminal
  and supervises a private child that owns dispatcher ticks, build runners,
  Harvest, config/plugins, and ticket/forge/workspace/runtime adapters. Effective
  config, standing queue depth, diagnostics, reload outcomes, runner outcomes,
  and child health are run-correlated repository facts. Controls append directly
  to the Store, so a slow claim or agent turn cannot delay a keypress. Repository
  reads advance incrementally. SIGINT, SIGHUP, SIGQUIT, and SIGTERM restore the
  terminal immediately, drain and reap the child, and keep repeated signals
  graceful until an open claim tick reaches a recoverable boundary; after that
  drain SIGHUP and SIGTERM are replayed, while SIGQUIT exits 131 instead of
  dumping core. Durable normal/forced/abnormal
  evidence retains available process detail, and parent-death detection prevents
  a detached kernel. Resident checkout dispatch selects viewer or local execution before running a filesystem-only
  launcher that snapshots the invoking installation and its installed production
  dependencies offline into `.autobuild/runtime/`. The generation's frontend,
  kernel, later local runners and agent PATH CLI execute from that immutable
  root. The launcher owns no Store/lease and uses the versioned v1 process
  contract with an optional independently versioned conditional `--read-upgrade`
  environment extension. Its current successful answer and pre-read repository
  change position are scoped to the exact reader runtime, journal, run, lineage
  and recovery context. An unchanged runtime helper makes one position request,
  with zero metadata/reducer/event reads; it revalidates target cache identity
  and rollback retention locally on every check. Full refresh samples position
  before projection reads, so concurrent appends invalidate the following check.
  Errors discard conditional state; unloadable targets retain the healthy
  predecessor reader fallback with the active query. Old peers still exchange
  full v1 answers. Polling remains 1 second idle / 250 ms pending, and cached
  answers still drive pending actions, child exits and recovery expiry. While
  the active run's durably detected upgrade has no prepared target, failure,
  request or handoff yet, the reader reports it as advisory `preparing` and the
  launcher checks every 50 ms, at most 600 times per detection, then returns to
  the idle cadence. Older readers omit the field and keep the ordinary cadence;
  operator shutdown ends any pause.
  Automatic upgrades default on: the kernel checks immediately and every
  60 seconds, resolving a declared Autobuild dependency and Bun lock from the same
  authoritative base-branch commit. Unpinned repositories reread the original
  installation pathname, retained across handoffs. Launching from a source root
  sharing the dispatched repository's Git common directory selects source mode
  first; that eligibility and the initial packaged baseline stay frozen across
  successors. Source mode follows the forge-authoritative base commit, exported
  into private cache staging with a frozen-lockfile, script-free install of the
  root package's production dependencies only; each must resolve inside the
  export. The immutable runtime records the exact commit. Adoption compares
  actual packaged contents and production-reachable lock records, so same-version
  changes adopt while excluded-file and unrelated workspace-lock advances do not.
  Shipped documentation counts as packaged content. The advisory successful
  target-resolution fact exposes mode/base/SHA independently of the running
  commit and earlier failures or handoffs; identical polls append nothing.
  Feature branches and checkout pins never choose the target. Preparation validates an exact runtime in isolation;
  failures retain the current generation and raise repository attention, suppressed
  for the same input until target or selected-store compatibility evidence changes or a fresh operator launch. The successor
  preflights config, selected-store compatibility and durable protocol writes before
  requesting yield. SQLite compares semantic schema requirements, accepting equivalent
  migrated catalogs without initializing the live store. A failed request cannot be
  accepted or revived by detection; a newly prepared attempt must pass preflight.
  Compatible generations drain: the predecessor releases terminal
  input/rendering and repository authority, then supervises only captured local
  executions while the successor owns ticks and launches. The presenting input
  subscription reasserts raw termios on activation and every 100 ms, repairing
  retired processes' exit-time restores on the next maintenance turn (subject
  to event-loop delays). It cancels maintenance before release, suspension or
  shutdown and restores prior raw/flow state, leaving the shell cooked. Local and remote runners finish
  their current phase, compare their immutable attach runtime with the accepted
  target using existing boundary facts, and durably request relaunch on mismatch.
  Remote recovery confirms whole-sandbox stop before recording an execution end
  or releasing its lease; command exit alone is insufficient. Stop failure defers
  publication and replacement until teardown succeeds.
  Confirmed teardown has the neutral `relaunch` outcome; the current repository
  owner resumes from durable state on its runtime, even after an ownership gap.
  Equal or absent targets preserve normal execution. Unknown/incompatible
  provider evidence selects immediate-suspension cutover. Rejected protocol writes
  fail preflight and preserve the predecessor. The hot `policy.upgradeDrainSeconds`
  defaults to 900; remaining local sessions suspend at that deadline and resume
  natively where eligible, with reasoned fresh fallback otherwise. Remote runners
  detach with leases and heartbeats intact. Their exact instances and guest runtimes
  are captured separately, authorize boundary relaunch even after local retirement,
  and never delay predecessor exit. Recovery reads only open-execution builds,
  once per build per tick, so ended historical captures add no build reads.
  Re-attachment reinstalls the target archive.
  Cached registry generations resolve and cache their version’s validated GitHub
  release asset on first guest use; local launch requires no GitHub fetch.
  Source generations deliver their exact packed code. Repository-owned harvest/provisioning work joins before lease release.
  Durable takeover and retirement completion are separate; status exposes both
  runtimes, outstanding draining executions and deadline. The launcher keeps live
  runtimes reserved and joins all children on operator stop.

  With rollback-capable launcher and generation peers, three failed successor exits
  within ten minutes of the original durable takeover restore the immediately previous
  cached runtime. The first two failures restart the same runtime without repeating
  preflight. Preflight failures never count; outside that window ordinary failure
  exit behavior applies. Rollback goes back one runtime only. The launcher opens no
  store: it passes a validated, versioned recovery context to the restored generation,
  which records `dispatcher.runtime-rolled-back` under repository authority and holds
  the failed target for that launcher lineage. Store compatibility changes, resolution
  errors and disabling/re-enabling upgrades do not clear this hold. A successfully
  resolved different target records `dispatcher.rollback-hold-cleared`; a fresh operator
  launch starts a new lineage. Both previous and held runtimes remain protected from
  cache pruning. Existing phase executions keep their leases and continue on the
  restored runtime at the next boundary; unreadable decisive facts defer a build with
  attention before any action. Peers without negotiated rollback capability retain
  existing failure behavior and report that capable runtimes are required.
  `[upgrade] automatic = false` disables preparation. A target or launcher without negotiated preflight/overlap capability, or a changed
  launcher contract, requires manual restart.

  Local harvest suspends durably before repository lease release on handoff or
  clean stop. The next generation resumes eligible native sessions with fresh
  logical credentials, or records a reasoned `harvest.session.resume-fallback`
  and starts fresh. Orderly suspension spends no recovery attempt; real
  crashes retain recovery accounting.
  A hosted harvest launch that is still preparing stops at its next boundary,
  and teardown joins it before releasing the lease. A harvest that a
  dispatcher launches never claims, renews or releases the repository lease
  on its own behalf.
  Current, distinct previous, held and live-process runtimes survive pruning.
  Cached Bun entries disable auto-install and explicitly pin a neutral compiler
  config. Third-party files remain as installed. `--plain`/non-TTY run directly
  within the generation; `--once`, origin-mode and hot development paths bypass
  the launcher. `--once` remains one tick plus drain.
- **Live configuration** has two explicit contexts. A running dispatcher owns
  the last valid snapshot from the **main checkout**: its `autobuild.toml`
  layered with `.autobuild/local.toml`, read together as one candidate before
  every tick. Dispatch, setup, and each
  pipeline step capture it at their action boundary, without interrupting an
  agent turn or command already running. Missing, unreadable, malformed, and
  routing-invalid candidates retain that snapshot with deduplicated operator
  notice, and restoring a valid file resumes reload. Scoped phase CLI processes
  still read the build worktree's branch-owned file, which never has a local
  override layer. Dispatcher merge readiness,
  resume, and execution recovery use the runner's pinned commands, verify, and
  finalize configuration through the cycle capture's exact artifact revision.
  Lease sweeps reuse at most 128 parsed effective-config pins in a disposable
  LRU, probing the latest metadata revision on every lookup. Artifact-only
  deposits invalidate reuse. Current facts, live settings and cycle captures
  are recomputed; launch, resume and merge boundaries keep fresh artifact reads.
  Restart or eviction costs a full reread. Legacy stores without metadata support
  retain full artifact reads; invalid pins still withhold decisions and retry repair.
  At every verify-cycle entry, after restack or reconcile settles, the runner
  reads `autobuild.toml` from the execution checkout at resolved `HEAD` (including
  detached integration heads). `verify.config-captured` cites an immutable
  `verify-cycle-config` artifact revision, checkout head, build-owned content
  identity and truthful source metadata. Dirty worktree bytes carry
  `worktree-dirty` without a commit. A settled stage boundary rechecks the
  build-owned sections and the known source commit's ancestry. A change or
  non-ancestor source records `verify.config-superseded` and starts a fresh cycle
  before constructing any further member. Already launched siblings settle first.
  A waiting leaf with completed verification retains its receipts after a clean
  rewrite when build-owned config is unchanged, even when the rewrite replaces
  the pin commit's ancestry. Two clean restacks instead start a new cycle that
  the earlier receipts cannot satisfy: a root-targeting leaf's clean landing
  restack whose frozen `afterCleanRestack` policy enables any step re-verifies
  on the restacked base and head, and a clean wait-resume restack after a
  verify or finalize ticket wait re-verifies on the resumed base. Changed config still supersedes while waiting; a
  future verification cycle always captures fresh config before running steps.
  Old pass/skip receipts cannot satisfy that cycle, and supersession creates no
  failure or failure-budget charge. Unchanged config on a descendant head retains
  its pin; every new cycle still rereads the checkout. Read, parse and Git evidence
  failures block verification as infrastructure failures. Recovery and readiness
  read the capture's exact revision, so a concurrent deployment reload cannot
  replace its build-owned sections. Historical streams capture before further
  verification. Deployment-owned reloads remain live; environments are not
  re-provisioned.
- **Workspaces** are provisioned per build and remain the locally reachable
  execution context for that build.
- **Ticket providers** (`file`, `linear`, `hosted`, `github`) sit behind one port; the dispatcher
  does not know which is configured.
- **Forge operations and pushes are kernel-side plumbing.** Agents commit
  locally and never push, never touch a remote, never open the PR. The forge
  acknowledges the exact intended SHA; local refs are caches refreshed after
  confirmation. Local implementation publication failures write no completion or
  pending request and leave the same session retryable. A push
  happens at the implement terminal boundary or after the runner validates a
  successful content-producing finalize post-step. History rewrites (reconcile,
  leaf verify-entry, wait-resume and waiting restacks, and node restacks on demand; see
  [restacking](references/restacking.md)) replace a branch only with an exact
  expected-head guard after retaining every recorded Git tip. Leaf rewrites and
  node writes retain best effort: the immutable
  `refs/autobuild/archive/<slug>/<sha>` ref where the forge accepts it, else a
  BuildStore `history-objects-<sha>` copy, else one `history-unretained` warning
  per build, and the write proceeds; `history.retained` (leaf) and
  `node.history-retained` (node) record the non-forge outcomes. Workspace
  preservation of unpublished commits is strict: archive ref, else store copy
  (`workspace.commits-retained`), else the release is refused. Abort cleanup
  is one exception: when preservation fails it records
  `workspace.commits-lost` and releases. Merged completion is the other: a
  merged build completes first and its workspace is released without
  preservation, since the merged commit is on the target.
  `github` publishes through GitHub. `local-git` performs no remote/network/`gh`
  operation: durable PR records live under private Git refs, and the review
  locator is `refs/heads/ab/<slug>`. Once merge authorization (auto or consent;
  see [merge policy](references/merge-policy.md)) applies, a root-target leaf
  lands as a local guarded, unsigned squash whose message is the deposited PR
  description and whose author and committer come from the repository's
  ordinary Git identity; node children and local-git root nodes land by guarded
  fast-forward instead (see [merge methods](references/merge-policy.md#merge-methods)).
  `local-git` writes no issue keyword lines; a build's issue links stay in build
  state. If Git cannot resolve the squash identity, the PR remains open with
  actionable `user.name` / `user.email` guidance and later dispatcher ticks
  retry. Until authorized it remains open for ordinary `git diff` inspection; it
  has no review UI or image host.

For moving a project between sources, follow the [ticket migration procedure](references/ticket-migration.md).

## Independent hosted tickets

Hosted tickets support local builds. Configure `[tickets] source = "hosted"`,
`teamKey`, and `url`, or run `ab connect --tickets URL` to register the project,
save its credential and publish ticket policy without changing the build store.
Without `tickets.url`, tickets use the selected remote build service; local builds
require an explicit ticket URL. No dispatcher is needed for ticket commands.
Hosted defaults are `triage`, `ready`, `doing`, `done`; create/proposal use triage.
Other sources still require readyState. Explicit state names retain their spelling.
Legacy clients without independent policy retain uploaded configuration defaults.
Harvest ticket grants are service-bound read/create authority; child phases are
read-only and cannot publish policy. See [setup](references/setup.md) and the
[ticket protocol](references/remote-ticket-protocol.md).

## `autobuild.toml` reference

One declarative file at the repo root. **Declarative, not executable** —
commands are plain shell strings that the kernel runs; nothing in this file is
evaluated as config logic.

**Strictness:** unknown top-level keys/tables and unknown keys inside known
tables are **errors**, not warnings — a typo must not silently disable a
verifier. The open maps are `[accounts]`, `[commands]`, `[hooks]`, `[roles]`, `[profiles]`,
`[profiles.<name>.roles]`, `[workspace.config]`,
`[workspace.config.runtimeProvisioning]`, `[verify.<step>]`, and
`[finalize.<step>]`. Autobuild strictly validates the
repository-defined command, role, and step entries. `[workspace.config]` is
plugin-owned and passed through unchanged for plugins; the builtin `git-worktree` provider requires it to be
empty, while `vercel-sandbox`
interprets it as a closed typed table.
Every other known table is closed to unknown keys. The removed `[dashboardFrames]`, `[project]`,
`[dispatcher]`, `[harvest]`, and `[outer]` tables have no aliases or migration
shims; they fail as ordinary unknown top-level keys.

Ticket-source ready scans run immediately when no completed measurement exists,
then every
`ticketScanIntervalSeconds` (default 60 seconds, a positive integer). Actual
tick spacing is the floor when the configured interval is shorter. A
same-repository `pr.merged`, `build.completed`, or `build.aborted` fact forces
another scan on the next tick; changed ready criteria also force a scan.
Housekeeping keeps its ordinary tick cadence. Between scans, queue depth and
standing diagnostics repeat the last completed measurement, including across
process restarts. Tickets groomed directly in the tracker are picked up within
one scan interval plus one tick when capacity permits. Observation while intake
is off shares the cadence; an observation measurement cannot suppress a fresh
admission scan when intake is enabled. In bounded (hosted) passes,
`ticketScanIntervalSeconds` also sets how often open ticket waits are checked
in Place 4 (`waits`, tracked via `waitsCheckedAt` in `dispatcher.pass-state`,
independent of whether intake is enabled); pending wait requests on woken builds
are still validated without waiting for the cadence.

The readiness fingerprint is the version-tagged repository readiness head,
read once by key, including deferred builds. Checkpoints do not enumerate build
digests or read event rows. A legacy fingerprint permits one safe extra scan.

Only changed scan outcomes append `dispatcher.ticket-scan-completed`; comparison
includes counts, ordered diagnostics, readiness and criteria fingerprints, and
mode. Its `startedAt` is the measurement time of the last recorded outcome,
not a last-scanned heartbeat. A single replaceable, repository-keyed cadence
cache survives fresh dispatcher processes and acknowledges that canonical fact
by sequence. It contains scheduling metadata only, never counts or lifecycle
state, and is distinct from reducer checkpoints. Missing or stale metadata
falls back to the recorded fact and can cause one safe extra scan without
reconstructing history. Successful unchanged scans advance this cache only.
While less than one interval has elapsed since the recorded fact's
measurement, with unchanged readiness and criteria fingerprints and no
admission following an observation measurement, a tick defers without reading
the cache, because the cache only acknowledges that measurement or a later one.
If the wall clock moved backwards, a cache entry dated later than the current
clock is therefore consulted only once that window ends, at most one scan
interval after the recorded measurement; the dispatcher then treats it as a
clock rollback, rescans, and resets the cache to the current clock.

### Local overrides

`.autobuild/local.toml`, beside `autobuild.toml` in a checkout, overrides
personal settings for every `ab` command that reads configuration from that
checkout, including a checkout-mode dispatcher. `ab init` ignores `.autobuild/`,
so the file is never committed. Edit overrides by hand; use
`ab operator dispatcher [human|agent] [--json]` to read or save ownership.
Saving may normalize local TOML formatting.

- **Allowed:** `capacity`, `ticketScanIntervalSeconds`, `[upgrade]`, `[hooks]`,
  `[roles]`, `[accounts]`, `[operator]`.
- **Local only:** `[operator] dispatcher = "human" | "agent"` is optional, with no
  default. Even an empty `[operator]` is rejected in `autobuild.toml`, with advice
  to use `.autobuild/local.toml`. Preference changes are hot and never command a
  dispatcher. Repository instructions take precedence.
- **Committed only:** every other section — store, forge, plugins, tickets,
  orchestrator, PR, merge, policy, base branch, generated files and profiles
  must agree across everyone sharing the store and ticket source, and the
  build-owned `[verify]`, `[finalize]`, `[commands]` and `[workspace]` come from
  the build's own branch. A local file that sets one is rejected with
  `<path>: <key> can only be set in autobuild.toml`; an unknown key is
  rejected with `<path>: "<key>" is not a configuration setting`. Both messages
  then list the allowed sections.
- **Merge:** tables merge key by key; scalars and arrays replace whole. A local
  file adds or changes keys but cannot remove a committed role, hook or key.
  Invalid local values get the `autobuild.toml` message, naming the local file.
- **Reload:** a running dispatcher picks up edits with the same hot or
  restart treatment per field; a rejected file keeps the last accepted
  configuration running.
- **Visibility:** `ab repository status` prints
  `dispatcher local overrides (<path>): <settings>` (`localOverrides` in
  `--json`) when the held dispatcher took settings from its local file.
- Build worktrees, origin-mode and hosted dispatchers never read it.

### `[operator]`

This table is local-only: put it in `.autobuild/local.toml`. Committed input
rejects even an empty table. `ab operator dispatcher [human|agent] [--json]`
reads or saves the preference; it never starts or stops a dispatcher.

| Field | Default | Allowed / constraints | Effect |
|---|---|---|---|
| `dispatcher` | unset | `"human"` or `"agent"` | Who runs a dispatcher when fresh status proves none is running; repository instructions take precedence. Hot, with no process action. |

### Root scalars

Root scalars must appear before the first TOML table; TOML otherwise nests them
under the preceding table.

| Field | Default | Allowed / constraints | Effect |
|---|---|---|---|
| `baseBranch` | `"main"` | nonempty string | The branch builds branch from and target with their PR; what `reconcile` replays the build change onto. |
| `ticketScanIntervalSeconds` | `60` | positive integer seconds | Hot-reloaded ready scan cadence (and, in bounded passes, open ticket-wait check cadence in Place 4 `waits`, independent of intake); tick spacing is the floor, and same-repository merge/completion/abort forces an early ready scan. |
| `capacity` | `1` | positive integer | Slots for this repository. A build holds one from admission until it waits on a human, another ticket, the forge or its children, or ends; occupancy never exceeds it. |
| `forge` | `"github"` | nonblank string | Selects shipped `github` or `local-git`, or a plugin-registered Forge adapter. `github` authenticates with `GITHUB_TOKEN`, then `GH_TOKEN`, then the gh CLI's stored login. |
| `plugins` | `[]` | array of unique nonblank module specifiers | Trusted Bun plugin modules loaded before dispatch, `ab ticket`, and scoped phase wiring. |

Repository-path specifiers resolve from the config-bearing root, which is the
immutable build worktree in scoped phases. npm package specifiers resolve from
the consuming main checkout's installed dependencies first, then from the
Autobuild installation the CLI runs from as a fallback. Install extensions in
the consuming repository with `bun add -d --exact @defrex/autobuild-<extension>`;
a repository copy wins over an installed one, and missing
packages fail and are never installed automatically. Specifier strings must be
unique: an exact repeat fails config
validation before resolution or evaluation, identifies the repeated value and
both positions, and tells the operator to remove or deduplicate it. Distinct
specifiers remain separate declarations; if they register the same adapter
name, the collision error still identifies that adapter and both plugin owners.
Modules are trusted, in-process Bun code and cannot shadow builtin or previously
registered names. All four registration maps have production selectors:
`[tickets].source`, the root `forge` scalar, `[workspace].provider`,
and `[roles.*].runtime`. BuildStore uses the remote HTTP protocol, not this
manifest, and TelemetrySource has no registration map.

For the complete author workflow—from choosing one of the four open ports,
through the strict versioned manifest and secrets supplied through the environment, to the
unchanged shared contract suite and optional npm publication—read
[`references/plugin-authoring.md`](references/plugin-authoring.md).

### `[store]`

| Key | Required | Values / purpose |
|---|---|---|
| `url` | When `[store]` exists | Absolute HTTPS service base URL; loopback HTTP is allowed for development. No credentials, query or fragment. Trailing slashes are normalized. |

Selection is explicit `--store` > nonblank `AB_STORE` > `[store] url` > the main
checkout's `.autobuild/`. A configured service without a user credential fails
with `ab connect` guidance. `AB_TOKEN` overrides the saved service/project
credential. See [repository setup](references/setup.md#connect-a-project).
Changing the store requires restarting dispatch.


### `[merge]`

Declare an ordered array of rules with `[[merge]]` headers. Each rule ANDs
its predicates; the first match wins. Omitted predicates are wildcards.
An unmatched leaf defaults to `auto`; an unmatched node defaults to `consent`.
Rules are strict and blank predicates are rejected with their array index.

| Field | Required | Values / purpose |
|---|---|---|
| `into` | No | `root`, any `node`, or an exact frozen destination node ticket id. |
| `from` | No | `leaf` or `node`. |
| `label` | No | Exact, case-sensitive source ticket label sampled at readiness. |
| `paths` | No | Globs; matches when at least one path the candidate head changes matches. |
| `within` | No | Globs; matches when every changed path matches and at least one changed. |
| `mode` | Yes | `auto` or `consent`. |

`paths` and `within` use the `[verify.<step>].paths` selector grammar, and
each candidate head is decided on its own recorded changed paths. When
evaluation reaches a path rule and the head's paths are not recorded, the
decision is deferred and `ab build status` says why; it is never treated as an
empty change. Put protective path rules first: a `paths` rule holding
sensitive files belongs ahead of a `within` rule releasing documentation. See
[merge policy](references/merge-policy.md#changed-paths).

Help the human choose policy around their release process. A solo team can
use one catch-all `mode = "auto"` rule. A team requiring a human's review
for every merge can use one catch-all `mode = "consent"` rule. For release
nodes that collect work automatically but require a final click, put an
`into = "root"`, `mode = "consent"` rule first, followed by a catch-all
`mode = "auto"` rule. A broad rule placed first shadows narrower rules below
it. Use `from = "node"` or a release label to narrow that root decision when
ordinary leaves should follow a different release process.

Specific-node matching uses the claimed build's immutable destination, never
the source ticket's current parent. Decisions retain the sampled labels,
matched rule index and snapshot (or explicit default). Policy is live
dispatcher configuration, excluded from pinned pipeline settings and
integration verification inputs; later config edits do not rewrite an earlier
decision's provenance.

### `[pr]`

Optional PR-projection settings. Omission leaves artifact attachments text-only.

| Field | Default | Allowed / constraints | Effect |
|---|---|---|---|
| `imageHost` | — | optional `[pr.imageHost]` table | Opts attached images into temporary public hosting and inline PR rendering. |

### `[pr.imageHost]`

Optional and **off by default**. Any agent session may explicitly designate an
exact deposited artifact with `ab artifact put <kind> <file> --attach`. Every
attachment receives a pinned BuildStore download command in the PR summary.
When this table is configured, only attachments whose normalized media type is
`image/*` are copied to an existing public GitHub release and rendered inline;
non-images remain text-download-only. The release must already be published and
mutable; Autobuild creates no release or tag. A private source repository must
name a separate public asset repository because GitHub's image proxy cannot
fetch authenticated assets. This is an explicit temporary-public-disclosure
opt-in.

| Field | Default | Allowed / constraints | Effect |
|---|---|---|---|
| `provider` | — | required literal `"github-release"` | Selects the only image host implemented in this release. |
| `repository` | — | required nonblank `"owner/repo"` pair | Public repository that owns the pre-existing release. |
| `releaseId` | — | required positive integer | Numeric GitHub release id used for upload and deletion. |

The `gh` identity running Autobuild needs Contents write permission on the host
repository. Obtain an existing release's numeric id with, for example,
`gh api repos/owner/repo/releases/tags/<tag> --jq .id`. Upload, validation, or
timeout failure records a follow-up observation and preserves every exact text
retrieval command; it never changes verification or blocks finalize. Hosted
copies are deleted after `build.completed` (404 is already clean), and failed
deletions remain durable and retry on later dispatcher ticks. Their inline URLs
therefore intentionally stop working after the review window. The authoritative
BuildStore artifacts remain queryable under the store's separate retention
policy.

### `[workspace]`

Optional and backward-compatible: omission selects the builtin `git-worktree`
provider. The selector envelope is strict; only `[workspace.config]` is an open,
plugin-owned table.

| Field | Default | Allowed / constraints | Effect |
|---|---|---|---|
| `provider` | `"git-worktree"` | nonblank builtin or plugin-registered name | Selects the one provider used by dispatch, recovery, PR polling, and cleanup. |
| `config` | `{}` | open nested table; must be empty for `git-worktree` | Passed unchanged to the selected plugin factory. |

A selected plugin factory receives the nested config, process environment, and
absolute repository root. Unknown names fail before claims and list all
available providers. A handle's `path` is absolute in its execution environment,
`ref` is provider-scoped, and optional `localPath` alone promises dispatcher
reachability.

`provider = "vercel-sandbox"` runs the complete build in a persistent Vercel VM
and requires a remote store that speaks the remote BuildStore protocol over HTTPS and a scoped token, GitHub HTTPS origin, GitHub
forge, a dispatcher-side push-capable `GITHUB_TOKEN` or `GH_TOKEN`, and either
`VERCEL_OIDC_TOKEN` or the `VERCEL_TOKEN`/`VERCEL_TEAM_ID`/
`VERCEL_PROJECT_ID` tuple. These credentials are validated before claims:

```toml
[workspace]
provider = "vercel-sandbox"
[workspace.config]
timeoutSeconds = 2700
image = "vercel/sandbox/universal:latest"
vcpus = 4
environmentVariables = ["AI_GATEWAY_API_KEY"]
# private repository only; dedicated contents-read/no-write identity:
gitUsernameEnv = "AB_GIT_READ_USER"
gitPasswordEnv = "AB_GIT_READ_TOKEN"

[workspace.config.runtimeProvisioning.pi]
install = "npm install --global --ignore-scripts @earendil-works/pi-coding-agent@0.84.4"
preflight = "test \"$(pi --version)\" = \"0.84.4\" && pi update --models"
```

`timeoutSeconds` is required (60–86400; Hobby currently caps at 2700), `vcpus`
is 1–32, and optional `region`/unique `failoverRegions` select placement. Only
the named runtime variables, declared account placeholders, and scoped `AB_STORE`/`AB_TOKEN` enter guest
commands. Never list Store, Forge, Vercel, or private-clone credentials there.
Every effective primary/alternate runtime needs a strict
`runtimeProvisioning` entry with pinned `install` and exact-version `preflight`
commands; runtime names remain open for plugins. Install/preflight runs before
the marker in every fresh/replacement/readiness sandbox, and preflight reruns
before every child. A relaunch whose preflight fails installs that runtime in
place and preflights again, so a `[roles]` change takes effect in existing
workspaces at their next launch; only a failure after that install fails the
launch. Failures name the runtime, role/alternate, and field (`install` or
`preflight`) with the command output and start no agent. Keep runtime installation out of `commands.setup`. Pi over
`vercel-ai-gateway/...` uses `AI_GATEWAY_API_KEY`; never copy Pi state or Pi OAuth refresh tokens. Claude Code can select named [accounts](references/accounts.md): subscription tokens or region-bound Kimi Code keys stay on the dispatcher, with placeholders in the guest and exact-host/header egress transforms. Use the unmodified runtime, your own subscription and ordinary individual usage. Provision Claude/Kimi credentials manually; Autobuild never invokes `claude setup-token`. Codex can explicitly select a ChatGPT Plus/Pro account authorized with `bun ab accounts login NAME [--local|--project]`; exactly one dispatcher or hosted refreshing secret owns its renewal. The clone identity is upload-pack-only and
scrubbed from Git config before an agent starts. Agents cannot push. Remote phase terminals deposit a durable
publication request and park; that successful `ab done` is the one terminal and
must not be repeated. An implement round with no commits over its contribution
base escalates at `implement` instead of requesting publication. After VM stop and lease release, the local kernel
publishes the exact SHA/branch through a temporary narrow firewall transform,
verifies it, and performs PR work locally. Ordinary completion deletes the VM.
The guest runner records its exit on the sandbox filesystem, so a session that
finished before its VM stopped still settles and publishes: recovery resumes a
stopped sandbox explicitly, with `recoveryTimeoutMs` (default 120000, the cold
resume plus guest git and push) as its ceiling. A hosted invocation starts it
only while a realistic resume (about 45 s) plus the cleanup reserve fits, never
runs it past the deadline, and never stops a sandbox the provider already
reports stopped. `operationTimeoutMs` bounds each metadata acknowledgement.
Branch config, installed skills, relative/package plugins, setup, and phase CLI
commands resolve from the guest checkout, never dispatcher paths.

### `[commands]`

An **open map** of name → shell string. Both the key and the value must be
nonempty strings. Keys are user-chosen: `setup`, `lint`, `type-check`, and
`test` are *conventions*, not required keys, and a repo may define any verb it
likes.

| Field | Default | Allowed / constraints | Effect |
|---|---|---|---|
| `<name>` | — | nonempty string → nonempty shell string | Names a deterministic verb the kernel may run. Referenced by name from check steps in `[verify.<step>]` or `[finalize.<step>]`. |

`setup` is special by convention: it runs at every runner attachment (workspace
provision, sandbox rehydrate, resume). Local worktrees do not inherit the
checkout's installed dependencies, so `setup` installs them. It runs again before
the next phase,
check, verify, finalize or measurement step whenever a restack, wait-resume
advance or completed reconcile moves the build onto a new base. Autobuild cannot
see which files setup reads, so every base move counts as a dependency change;
commits the build's own agents make do not move the base. Setup does not run
while a reconcile resolver works on a replay: a resolver that needs the new
dependencies to check its resolution runs the repository's setup itself.
Failures, at attachment or after a base move, are durable, remain visible in
build status and the dashboard, stop dependent work, and retry up to
`[policy].maxSetupAttempts`; exhaustion raises a setup-targeted escalation
without manufacturing a pipeline phase or verdict. An answer from your operator
agent or you re-arms the budget, and only a later successful setup, recorded as
a new `runner.attached`, clears the current error. Setup must not modify
tracked files: paths it newly changes outside `[[generated]]` raise a
`policy/dirty-worktree` escalation naming them before the next phase runs;
declared generated outputs are tolerated. The check is skipped when that phase
is a `reconcile`, whose resolver works on its own in-progress replay, and while
an answered dirty-worktree recovery is pending; restack and reconcile
preparation still classify tracked dirt before replaying. Values are never evaluated as config — they are handed to a
shell as written.

Fresh init config deliberately leaves this map empty. The setup agent follows
the installed [repository setup reference](references/setup.md), derives commands
from the repository's actual toolchain, and asks the user about choices source
cannot answer; deterministic init code never guesses a language or package
manager.

Setup configures an **acceptance check** in every repository: a repository-owned
agent verify step that runs the built software, exercises each acceptance
criterion in the spec, attaches evidence, and returns a typed verdict. It is
not a test suite and leaves no test files behind. Wire an existing maintained
end-to-end or browser test suite into an ordinary `check` step. If none exists,
do not create one during setup. The acceptance check neither substitutes for
nor seeds a suite.

### `[generated]`

An optional ordered array of tables, written `[[generated]]`, declaring files a
deterministic command rebuilds. Omitting it declares nothing and changes no
behavior.

| Field | Default | Allowed / constraints | Effect |
|---|---|---|---|
| `paths` | — (required) | nonempty array of path selectors (the `[verify.<step>].paths` grammar); a selector string may appear in only one entry | Files this entry owns. When several entries match a file, the first in declaration order owns it. |
| `command` | — (required) | nonblank shell string | Run with `sh -c` from the workspace root, after `[commands].setup`, to rebuild every file the entry owns. It must write only declared paths and leave the Git index unchanged; the kernel stages the output. |

When a restack replay (a leaf's automatic restack, or one item of a node
restack) conflicts only in declared files, the kernel regenerates them instead
of starting a reconcile session: it takes the target's side of each conflicted
file, runs each owning command once, and commits the result as the change's
replay. A non-zero exit, a write outside the declarations, a change to the Git
index, or leftover conflict markers fails the regeneration; nothing is committed and the replay goes to an
ordinary reconcile with the failure reason in its context. A replay that also
conflicts in undeclared files goes straight to reconcile, whose context lists
the generated files and commands to run after the other files are resolved.
Uncommitted changes to declared files, such as outputs setup rewrote, are
restored to `HEAD` before any restack or reconcile replay; an undeclared
tracked change refuses preparation with `policy/dirty-worktree` naming it.
Declarations come from the dispatcher's live configuration, like `[policy]`.
See [Restacking](references/restacking.md) for the recorded facts.

### `[verify]`

Post-reconcile verification defaults to enabled: `[verify].afterReconcile = true`.
Set it to `false` to retain pre-reconcile verification and skip all steps after
reconciliation. An optional boolean `[verify.<step>].afterReconcile` overrides
the repository setting in either direction; overrides require a configured step.
For example, set `afterReconcile = false` in `[verify]` and
`afterReconcile = true` in `[verify.types]` to keep only that step re-running.

The kernel freezes the resolved ordered policy in
`verify.reconcile-policy-captured` at the next engine action after reconcile
completion. A cycle already started keeps its policy through recovery.
Configuration supersession starts a fresh cycle and captures a new policy for
its configured universe, retaining the original reconcile identity. Historical cycles already started
without a captured policy retain the rerun-all behavior. Initial verification
and verification after subsequent code review always use ordinary applicability.
Policy exclusion precedes plan selection and paths, including `always = true`.
Enabled steps still follow plan selection and path rules. Excluded steps record
`verify.completed` with outcome `skipped`, `skipCause = "post-reconcile-policy"`,
and a reason naming the setting. Dashboards and PR summaries call this
"skipped by post-reconcile policy"; it is never a pass. Forge-side required
checks and branch protections still gate merge. For excluded steps, merged code
is not re-verified, so breakage that only exists in the combination can merge.

Clean-restack re-verification defaults to disabled: omitting
`[verify].afterCleanRestack` means `false`. An optional boolean
`[verify.<step>].afterCleanRestack` overrides it in either direction. When a
root-targeting leaf waiting to land restacks cleanly (including a
`[[generated]]` regeneration), opted-in steps re-run on the restacked head
before it lands; the rest record `skipped` with
`skipCause = "clean-restack-policy"` ("skipped by clean-restack policy").
A failure routes through the ordinary repair loop. Opt in per step on cheap
deterministic checks, for example `afterCleanRestack = true` in
`[verify.lint]`: every target move under a waiting leaf re-runs them. Leaves
targeting an integration node rely on the node's verification instead. See
[Restacking](references/restacking.md#clean-restack-re-verification).


`steps` orders stages: a name is a singleton, an array groups concurrent
members. Every name becomes a `verify:<step>` phase with its own table. Those
subtables are part of this section — their fields are listed here.

| Field | Default | Allowed / constraints | Effect |
|---|---|---|---|
| `steps` | `[]` | strings or nonempty arrays of names; no duplicate names | Ordered stages. Members start together; every pass or skip is required before the next stage. Each name needs a matching table. |
| `failFast` | `false` | optional boolean on either verify kind | A failure cancels unfinished members of its stage, then tears down and relaunches the whole execution before implement. |
| `kind` | — | **required**, `"check"` \| `"agent"` | Discriminator. `check` is deterministic (command + pass/fail, never an agent); `agent` runs a skill that returns `pass`, `fail`, or `skip`. |
| `command` | — | **required when `kind = "check"`**, nonempty string | Ref into `[commands]` — the key, not a shell string. Pass/fail is the command's exit status. A command killed by a signal names the signal in its report and whether the runner's own shutdown was in effect; a check the runner's shutdown stops leaves an uncounted report and reruns. Runs with `AB_VERIFY_BASE` set to the verify diff base when one exists. |
| `skill` | — | **required when `kind = "agent"`**, nonempty string | Installed skill name to run (e.g. a repository-authored `"verify-acceptance"`). |
| `paths` | — | optional nonempty array of positive repository-relative globs | Makes either step kind apply when any changed path matches any selector. Omitted means unconditional. |
| `afterReconcile` | repository: `true`; step: inherited | boolean | Step override wins over `[verify].afterReconcile`; false skips this step after reconciliation only. |
| `afterCleanRestack` | repository: `false`; step: inherited | boolean | Step override wins over `[verify].afterCleanRestack`; true re-runs this step on the restacked head after a clean awaiting-landing restack of a root-targeting leaf, false records it skipped. |
| `always` | — | optional boolean | `true` makes the step unconditional and mandatory (a plan cannot deselect it); `false` is equivalent to omission. |

### Choosing verify stages

Run cheap gates early, and put deterministic checks before agents. Agent runs
spend model budget, and an agent examining software that cannot build can produce misleading reports. Group
independent failures to collect useful reports in one round trip. Keep steps
that share mutable ports, databases, output directories or caches apart unless
they are isolated; if they cannot run together in a developer terminal, they
cannot run together here. CPU demand multiplies by build `capacity`; no cap
limits stage size, so configuration is the entire concurrency budget.

Use `failFast` when a failure invalidates sibling results, or when a failing
step usually finishes much sooner than its siblings. Waiting costs the chance
of this failure multiplied by siblings' remaining time; it saves the chance of
an independent sibling failure multiplied by an implement/review/reverify round
trip. Decide using actual failure and duration history, including checks that
implementers already run before `done`. Give every agent its own inputs through
`$AB_CONTEXT_DIR`, never fixed `.ab/` paths; concurrent verifiers share the
workspace, not their context directories.

Default failure waits for all siblings, including an escalated verifier's
answer and rerun. Fail-fast cancellation supersedes only that occurrence's
agent escalation, including late raises/answers; it is no longer answer-required
and never delivers guidance into another occurrence. A cancelled member is not
run, never passing evidence. Whole-execution teardown and replacement add a
relaunch cost but prevent cancelled descendants from writing during implement.
Restart reruns only members without outcomes, keeping the same attempt and every
recorded outcome. One failed cycle spends one verify-attempt unit.
On normal transitions, terminal-reached agent turns finish their trailing artifacts,
transcript and session settlement before stage-local interruption. A member's
session is ended once its step has an outcome, before the next stage or finalize
starts — `reclaimed` when the adapter yields no transcript. Fail-fast and
actual execution shutdown still interrupt promptly; session budgets remain enforced.

`verify.stage-failed` is the decisive full-feedback receipt. The legacy
`feedback.verify` object still names the first failed report; the implement
manifest also lists all reports and not-run cancellations through its receipt
reference, including on guidance rounds. Rounds without a referenced receipt
have no cancellation list. Finalize receives historical reports but no
`cancelledVerify` list; its evidence is the satisfied current cycle.

A plan may begin with strict TOML front matter selecting the complete set of
optional verification it warrants:

```toml
+++
verifySteps = ["types", "acceptance"]
+++
```

Names must already exist in `[verify].steps` with matching tables; duplicates,
blanks, unknown names, malformed metadata, and omission of an `always = true`
step make the planner's `ab done` fail before `plan.completed` is appended.

Repository-authored verify and finalize skills must run `ab context`, then read
`"$AB_CONTEXT_DIR/context.json"` and the inputs under `$AB_CONTEXT_DIR`.
Materialized keys are directory-relative; manifest path fields are workspace-relative.
Scratch output, downloaded references, probes, and temporary scripts belong under `.ab/`
(prefer the current `$AB_CONTEXT_DIR` when appropriate), never at the worktree
root, and must not be committed. Manifest-directed artifact paths remain authoritative.

Large scratch belongs under the session's `.ab/` directory (prefer `$AB_CONTEXT_DIR`),
not `/tmp`: this includes ad-hoc PostgreSQL data/cluster directories, Cargo target
directories, browser profiles, and database copies. Configure `PGDATA`,
`CARGO_TARGET_DIR`, and explicit browser profile paths for those resources.
Keep `TMPDIR` outside the worktree for test suites and commands that discover
repositories or configuration through parent directories, including focused tests
and Git probes. Do not relocate required installed tooling or retained evidence;
manifest-directed artifact paths remain authoritative. Never commit scratch.

Stop only processes the session started, by recorded PID or process group;
see [process ownership](references/process-ownership.md).

Keep concurrent verifiers in their distinct context directories.

An agent verify step is handed the build's pinned ticket assets under
`$AB_CONTEXT_DIR/assets/` (listed in `$AB_CONTEXT_DIR/context.json`) as well as the spec. A verify skill
should treat a `design` asset as part of the contract, a contract on observable
visual and reference outcomes, not on implementation, and judge the result
against it.

Node `verify:*` context additionally exposes `nodeVerification`: frozen
contribution specs, a commit provenance index and owned `handPushedCommits`,
prepared by the dispatcher for the exact cycle. Judge hand-pushed commits on
their messages and other changes against the node spec or the introducing
contribution's spec. See
[node verification context](references/integration-tree.md#node-verification-context)
for the fields, the authorization rule, and preparation and failure behavior.
Leaf context is unchanged.

An agent verify step selects `[roles.<step>]` by its **logical step name** —
the name in `[verify].steps`, not the skill it runs. An agent finalize
post-step follows the same rule.

```toml
[verify]
steps = ["acceptance"]

[verify.acceptance]
kind = "agent"
skill = "verify-acceptance" # repository-authored skill

[roles.acceptance]        # the STEP name — not "verify-acceptance"
runtime = "pi"
model = "openai-codex/gpt-5.6-sol"
```

The step's configured skill name remains a deprecated alias for existing
configurations and will be removed in a future release. It applies only when
`[roles.<step>]` is undeclared, so the step name always wins when both are
present, and `ab dispatch` reports the alias with the step name to rename it to.
A [role profile](#profiles) the build selected can override the step's role
for that build.
Written order never reorders execution: the event records the canonical config
order. No front matter means all configured steps, preserving old plans and
logs; an explicit empty list is valid only when all steps are optional. The
selection from the exact plan completion approved by `plan-review` is
authoritative. A spec restart replaces it with the newly approved plan; a
reconcile reuses it.

If the approved selection later names any step absent from the cycle's pinned
configured universe, the entire selection falls back to all configured optional
steps. The kernel records one observation per cycle and plan revision naming
the unknown steps. Mandatory steps, path applicability and post-reconcile and
clean-restack policies still apply. A valid selection continues to skip
genuinely omitted optional steps. Strict validation when depositing a new plan
is unchanged.

Cross-field rules the validator actually enforces — each is an **error**:

- A step listed in `steps` with no `[verify.<step>]` table.
- A `[verify.<step>]` table whose step is not listed in `steps` (add it to
  `steps` or remove the table — a defined-but-unlisted step never runs, so this
  is never silently tolerated).
- `command` naming a key that does not exist in `[commands]`.
- An empty or malformed `paths` list. Matching is case-sensitive over Git's
  `/`-separated paths; supported syntax is literals, `*`, `?`, and `**` only as
  a whole segment. Absolute/traversing/empty segments, negation, escapes,
  character classes, brace expansion, extglobs, and malformed `**` are errors.
  `always = true` does not hide selector errors.

For each step, the kernel evaluates the approved plan selection first, then
`paths`: both must include the step for it to run. A selection exclusion records
`excluded by approved plan selection (plan@<rev>): verify step "<step>" was not selected`.
A selected step's `paths` are evaluated immediately before the step against
current `HEAD`, relative to the initial branch-cut SHA or the refreshed base
from the latest completed reconcile. It uses a NUL-delimited, no-rename Git diff, so
adds/modifications/deletions and both rename sides participate. A reconcile
starts a fresh cycle and evaluation repeats for policy-enabled steps; upstream-only merged paths are
excluded while build-owned resolutions remain visible. A miss starts no
command, agent, or session and records `skipped` with
`excluded by [verify.<step>].paths: no changed path matched <JSON paths>`.
Git/base failures fail closed as infrastructure rather than becoming skips.
A `check` command receives that same base as `AB_VERIFY_BASE` (a node's is its
integration cycle parent), so it can judge the change relative to the base.
The variable is absent outside a build, under an older runtime, and for a leaf
with no provisioned base; a check that needs it must handle its absence.

Agent verifiers may also use `ab verdict pass`,
`ab verdict fail --report <file>`, or `ab verdict skip --reason <text>`. The
skip reason is required and
must be non-blank; no failure report is required. Either kind of skip satisfies
that step for the current cycle and advances, but it is not a pass and never
masks another step's failure. For leaves, failures return the build to `implement` and
consume `[policy].maxVerifyAttempts` once per distinct failed cycle since the
latest spec revision. Passing target-movement cycles cost zero; cycle identifiers
remain monotonic across restacks and reconciles. Skips retain the cycle's attempt number
without consuming that budget. The budget is build-wide, not per step: its policy
escalation lists each counted failed attempt with its failed steps, says a step
failed in every counted cycle only when it did, and otherwise names the latest
failed cycle's steps. The escalation targets the last failed `verify:<step>`.


Classified session deferrals consume no phase failures. Unsupported decisive
facts retain the mixed-version wait gate and durable compatibility diagnostic.
During an accepted drain, an unsettled build-log authorization suppresses restart
attention only for the exact predecessor runtime and execution instance. The old
runner records relaunch intent when the accepted target is known and exits
without crossing the decisive-fact fence; a later execution never inherits
authorization.
When the scoped `ab context` initial own-build read fails, the CLI best-effort
writes `session.build-read-failed` with exact session, phase, round, operation
`context`, reason `own-build-read`, and diagnostic. A valid terminal from that
session, or from its native continuation, wins if the agent recovers; a
continuation inherits its predecessor's pending deferral, so a chain parks at
most once. A later successful own-build read in the same session records
`session.build-read-recovered`, which a newer classified failure invalidates. A
finalize post-step, which has no terminal, settles as recovered only with that
evidence and a completed turn, and the kernel then records its
`finalize.step-completed`. Otherwise settlement records `phase.deferred`
and `phase.deferral-escalated`, immediately projecting ordinary blocked attention.
The raise cites `own-build-read:<evidenceSeq>`; replay repairs either settlement
crash gap before launching another agent. An `escalation.answered` retry or
guidance authorizes one fresh session without resetting genuine phase failures;
a new classified failure parks again. There are zero automatic paid retries
after this deferral. If evidence cannot be written, ordinary recovery applies;
agent output and `no-terminal` alone never classify a read failure or settle
one as recovered.

A kernel store write rejected with HTTP 413 raises `StoreWriteTooLargeError`
and records `phase.failed {willRetry:false}` on its first attempt, including
for automatic restack and session preparation. Its diagnostic names an oversized
store write, the HTTP method and route, exact UTF-8 request bytes, and the
server message (including any reported ceiling). It parks with
`non-retryable-phase-failure`; an operator answer authorizes a fresh attempt,
which parks immediately again if still rejected. Store failures never select an
alternate provider. After a successful durable terminal, an oversized transcript
deposition during optional cleanup preserves that terminal without recording a
phase failure or retrying the completed phase. Without a terminal, the oversized
write follows the parking policy above. Other store statuses retain their
existing retry policy.

Before releasing or replacing a build workspace, other than completing a
merged build, the dispatcher confirms a non-destructive execution fence for the exact workspace and execution generation.
It preserves unpublished branch commits and distinct detached producer candidates
under immutable `refs/autobuild/archive/<build>/<sha>` refs, verifies their exact
readback, and records `workspace.commits-preserved` before cleanup. Where the
forge refuses an archive ref, the head is kept as a BuildStore copy instead
and the receipt is the decisive `workspace.commits-retained`, whose heads each
name either `remoteRef` or `storeBase`; a head kept by neither refuses the
release. Replacement provisioning restores those exact commits before starting
an agent, reading archive refs from the local repository with the local-git forge
and fetching each exact ref from the remote otherwise, and restoring store copies
through a dispatcher-side callback on any host, so a remote guest never holds
store credentials. A preserved
branch head that the build's latest 64 replaced heads cover, as the replaced
head itself or one of its ancestors, is kept only as archived objects: it is
never preserved or restored as the branch, and provisioning records the skip as
`restorationSkipped` on `workspace.provisioned`. Rewrites older than that bound,
and unpublished divergent branch work, are still refused. Preservation
never advances the public build branch. A confirmed absent environment, or one
that exists without a provisioned checkout, records `workspace.commits-lost`,
naming known candidates and explicitly noting that any additional unpublished
SHAs could not be inspected. An environment that never started executing holds
no unpublished work: objects its checkout lacks mean nothing to preserve, so
cleanup records `workspace.commits-preserved` (or `workspace.commits-retained`)
carrying forward earlier preserved heads, then releases and replaces it. Unknown fencing, inspection, transport, or
receipt-write outcomes leave the workspace and snapshots intact, except under
abort cleanup, which records `workspace.commits-lost` and tears the workspace
down. Merged completion skips this ordering: the janitor records
`build.completed` first, then releases the workspace without a fence,
preservation or resume, since the merged commit is on the target. A pending
publication still passes the merged pre-release guard before cleanup, and a
cleanup the pass cannot finish stays pending (`releasePending`) and retries
on later janitor visits. A workspace
flagged by `workspace.cleanup-required` is never launched into: the dispatcher
releases it and provisions the next generation. Provisioning cut off by a
recorded dispatcher teardown is the exception: the next invocation asks the
provider to verify and finish the same generation (the Vercel provider resumes
after its last completed stage, at the commit it cloned), and if it cannot,
the replacement consumes no infrastructure attempt. Its `dispatch.failed`
names the stage cut off and how long it ran (`provisioning abandoned at
dispatcher teardown during <stage> after <N>s`). A Vercel `provisioning` step
that exceeds its `timeoutSeconds` is instead an ordinary, charged
infrastructure failure. Its message, like every failed sandbox provisioning
command's, carries the stage, redacted argv and stderr/stdout tails. A preservation or release
failure is recorded against its build, as an infrastructure failure or janitor
attention, and never stops the dispatcher from advancing other builds. The
recorded error and the infrastructure-limit escalation name the failed recovery
step: `resume`, `fence`, `preserve` or `cleanup`. Work a hosted invocation's
deadline cuts short or cannot fit charges no infrastructure attempt: a resume it
cut short is stopped or left uncertain for a later fence. The tick counts the
build as `recoveryDeferred` (or `provisioningDeferred` for a provision that
needs about 150 s), logs `build <slug>: <step> deferred by the invocation
budget`, never reports idle, and records it in unified `placePending` on
`dispatcher.pass-state`, so the next invocation serves carried continuations
and recovery work first in `continuations` using all time before the admission
and intake floor (and carried open-execution observations first in `settlement`).
Every start a bounded invocation admits but does not finish is carried this
way. That includes the first provision of a build intake just claimed, which
the next invocation runs first in `continuations` by completing the build's
dispatch. It also includes a launch the work deadline cuts after its execution
lease was claimed, logged as step `launch`. Teardown releases that lease, after
fencing the sandbox when the provider start was already requested. When
teardown cannot confirm the fence or the release, the entry keeps the cut
execution's instance, and the next invocation finishes a release-only cut in
`store-settlement` (Place 1) or a fence/launch in `continuations` (Place 2)
before anything else. It also includes an integration node's restack conflict
runner, whose deferred provision or launch the next pass runs first in
`continuations`. A carried build keeps its slot. Its entry retires without
launching anything when the build is aborted, discarded, paused or no longer
needs the start.
Ticket preparations are carried too. Intake starts a preparation only with
about 30 s left before the work deadline. Otherwise it records the admission
without claiming, logs `ticket <id>: preparation carried by the invocation
budget`, counts it as `preparationsCarried` and stops claiming. A preparation
the deadline cuts before its build exists is carried the same way. The next
invocation resumes carried urgent/manual start-answering attempts in
`early-starts` (Place 7) and all other carried attempts in `admission` (Place 9)
inside the floor, from where each stopped, without re-checking capacity. A
carried ticket keeps its slot and is held from other claims until its
preparation resolves, even across several invocations, and is never handed back
to Ready for the interruption. It is released untouched if it left Ready or
gained unresolved blockers before its claim.
Parked leaf admissions are carried too; waiting nodes and proposals are not.
Below urgent, a parked leaf build that fits a free slot waits for the pass's
intake to rank higher-level tickets first. When that intake does not finish,
the build is logged as `build <slug> (<level>): parked admission carried to the
next pass` and recorded in top-level `parked` on `dispatcher.pass-state` with
the occupancy the pass measured. A later invocation decides it in `admission`
(Place 9) without waiting for intake: rebuilding occupancy from that record and
the builds changed since when usable, otherwise on `admission`'s ordinary
visit. It is admitted only into a free slot that recorded higher-level ticket
demand, start requests and higher-level waiters do not take.
A bounded pass serves work in ten priority-ordered **places** divided at the
admission and intake floor, `F = min(max(4p, W/3), W/2)` for work window `W`
and preparation estimate `p` (30 s by default), with intake's reserve
`I = min(F/2, p + 15 s)` inside it; a 210 s window gives `F = 105 s`
(`floorAt` at 105 s) and `I = 45 s` (`intakeAt` at 165 s, `intakeCut` at 205 s).
Before `floorAt`, six places run in priority order:
1. `store-settlement` (store-only settlement of ended executions — release-only
   cut-launch leases, open sessions, awaiting-PR settlement; zero provider or
   forge calls; uses all time before `floorAt`);
2. `continuations` (running or queued builds holding a slot that owe their next
   phase, provision, fence, or relaunch, including held builds with an expired
   non-observable execution lease and admitted conflicted/verification/proposer
   nodes; uses all time before `floorAt`);
3. `settlement` (provider-observable open executions, open harvest executions,
   idle orchestrator sandboxes, build hand-backs, and daily webhook ping; runs
   until half the time left before `floorAt`);
4. `waits` (pending wait requests and open ticket waits on the
   `ticketScanIntervalSeconds` cadence via `waitsCheckedAt`, independent of
   intake; starts its first item while before `floorAt` and continues until
   half the time left before `floorAt`);
5. `woken` (repository-scoped wake work and newly woken builds plus fanned-out
   `nodeTargets`, ordered by `BuildDigest.priority` while preserving wake
   arrival order within each priority tier; runs until half
   the time left before `floorAt`);
6. `due` (due, safety-poll, owed sweep, and retry janitor visits; runs until
   half the time left before `floorAt`).
Inside the floor, four places run: `early-starts` (carried urgent/manual start
preparations and pending urgent/manual start requests), `floor-continuations`
(continuations revealed late or mid-pass), and `admission` (carried late and
ordinary preparations, carried parked admissions, preparation recovery, waiting
nodes/proposers, priority-ordered waiting leaves, and late start tiers when
intake is off) run until `intakeAt`; `intake` runs ready-ticket scans, claims,
and deferred parked retries (including urgent waiting leaves skipped if a
pre-floor overrun crossed `intakeAt`) until `intakeCut` (5 s before the work
deadline), followed by harvest triggers and agent-context capture.
Between work items (never on an idle pass with zero started items), the
dispatcher polls `getRepoWakeHead` (one constant read). When the head moved, it
reads newly woken builds and their `nodeTargets`, checks
`refreshJournalIfChanged()` independently for repository wakes (refreshing live
`paused`, `intake`, and `config` settings and scheduling an owed sweep when
`repositoryWakeSeq` advanced), suppresses self-wake janitor loops via each
finished visit's `lastSeq`, and before `floorAt` re-enters the highest-priority
pre-floor place that received newly woken work and still has budget.
In a bounded pass a pending start request reserves a slot only while the pass
has evaluated it or can still evaluate it, so it never holds back waiting work
the pass can't honor it ahead of: work turned away by an unevaluated request is
decided again after intake. `early-starts` looks up and claims each urgent or
manual request in turn; a claim whose preparation won't fit is journaled and
resumed first in the next pass's `early-starts` (bounded by the
`intakeAt − floorAt` journal budget), settling the request without reading it
again. Requests a pass doesn't evaluate (at most eight) are carried in
top-level `starts` on `dispatcher.pass-state` and read first next pass. So a
request is decided in the first pass that reads it and honored by the end of
the next.
Any item cut by a place limit, the floor, or the work deadline is recorded as
pending for its place in `dispatcher.pass-state` and served first in that place
next pass, with no cursor rotation; completed or disappeared identities drain.
Legacy `dispatcher.work-deferred`, `dispatcher.pass-cursors`, and legacy
`deferred`/`cursors`/`owed` fields remain replayable for historical logs only.
Selected continuation, store-settlement, and waiting-leaf candidates come from
named wakes, due builds (including cached lease-due slugs), pending/retry
visits, and durable carries, with work-index expansion on cold/reset passes,
owed sweeps, and backstops. Outstanding work survives watermark advancement;
unrelated parked builds need no reads. Startup resume explicitly expands work
builds; hand-backs resolve only their named build identities.
Refresh starts a lazy epoch and refreshes repository facts without listing
builds. Named entry reads resolve only wake, due, pending/retry, duty, locally
changed and due safety candidates. Full/reset/repository-wake, backstop, owed,
identity-coverage and degraded sweeps share a work-index expansion, including
terminal cleanup work but excluding settled history. Every nonterminal build
qualifies for safety polling. Full discovery seeds the durable schedule;
targeted passes retain future polls for entries they did not resolve, and
schedule overflow owes a sweep. An idle pass with zero started items reads zero
event rows, makes zero mid-pass wake reads, writes nothing, and has constant
store-read cost across fresh processes regardless of parked or settled
population. Explicit operator listing APIs remain complete.
The janitor does not walk every build. Newly woken builds (plus carried
`placePending.woken` and fanned-out `nodeTargets`, ordered by build priority)
run in `woken`; pending due builds, work builds due by now, forge safety polls
(every pass, or once per `policy.forgeSafetyPollSeconds`, 600 by default, while
GitHub webhook delivery is verified; see "Webhook delivery health" below), owed
sweep expansion, and retries of visits started and not finished run in `due`. A
visit's own bookkeeping writes never wake its build again. A full pass queues
every work build and drains them over as many passes as it takes; it follows
missing pass state, a wake head below the watermark (a reset or reconnected
store) and a repository wake (pause, resume, settings, configuration reload, a
cleared repository condition). A backstop sweep visits every work build from
digests at least once per `policy.dispatchBackstopSeconds` (3600 by default).
When the wake reads fail, the pass visits every work build and keeps its
watermark. An idle pass makes no janitor visit. The watermark,
`waitsCheckedAt`, pending and retried builds, safety-poll schedule, unified
`placePending`, and floor carries (`tickets`, `parked`, `starts`) are one
latest-only `dispatcher.pass-state` fact that a pass reads once and writes at
most once, only when it changed; a bounded invocation writes it in teardown.
Each pass logs `stages:` with per-place duration, `started/finished/carried`
counts (plus any carried ticket IDs), stop reason (`limit`, `floor`, or
`deadline`), and any parked admissions decided (`admitted`, `deferred`, or
`carried`); a pass the work deadline cuts short logs
`tick: work deadline reached during <place> (started S, finished F, carried C)`,
and `ab repository status` shows the latest as `last pass stages:`. Every pass,
bounded or not, also measures each janitor visit per named operation (`PR check`,
`target observation`, `target distance`, `merge settlement`, and so on): its time,
its forge, store, git, provider and tracker calls, and whether it found a change
and wrote. Forge counts are the adapter's observed requests where it reports
them, port calls otherwise. The pass logs the aggregate as `janitor:` (after
`stages:` in a bounded pass; beside its `tick:` line otherwise), and `ab
repository status` shows the latest as `last pass janitor:`. Each pass also
deposits its per-build visits as one `dispatcher-janitor-visits` repository
artifact, at most one a minute in a watch loop, retention-bounded like other
dispatcher artifacts; `ab build status <slug>` lists the build's newest visits
(`janitorVisits` in JSON). Recording adds no store read. A hosted store service's
request logs attribute each store request to its caller and active pass place
through the
[`X-Autobuild-Caller` header](references/remote-store-protocol.md#1-transport-and-conventions).
Fencing is revalidated after restart; a saved receipt alone never authorizes
cleanup of a newer execution. Current recovery notes are linked by the session
manifest's `workspaceRecovery` field. Recovery notes apply to the next session
and repeat hydration within it; empty checkpoints produce no note. Checkpoints survive
repeated replacement until a published reconcile or restack rewrite retires them,
so an old preserved branch cannot overwrite that rewrite. Before the first
branch publication, preservation compares against the recorded workspace base.
A confirmed `snapshot_not_found` lookup, or a resume refused because no
snapshot is available, means the sandbox filesystem is gone; cleanup records
loss and deletes its stale name before replacement. A snapshot purge refused
as expired or deleted counts that snapshot as already purged, so cleanup
completes.

Ordinary silence, provider failures and session timeouts retain the runner's
phase failure limit (`BuildRunnerOpts.maxPhaseAttempts`, default 2). This is
an internal runner option, not an accepted `[policy]` TOML key. Reconcile
execution and unchanged-base progress budgets retain their existing accounting.
Classified transient leaf restack/reconcile publication uses its own six-retry
budget and durable deadlines; answering `publication-retry-limit` resets only
that publication episode.

### `[finalize]`

`steps` orders the post-PR actions; every name requires a matching
`[finalize.<step>]` table. Finalize has its own narrow union: verify-only
`paths` and `always` fields are errors.

| Field | Default | Allowed / constraints | Effect |
|---|---|---|---|
| `steps` | `[]` | array of nonempty step names | Ordered post-steps that run after the PR is opened. Each name must have a matching table. |
| `kind` | — | **required**, `"check"` \| `"agent"` | Selects deterministic command execution or an agent skill. |
| `command` | — | **required when `kind = "check"`**, nonempty string | Ref into `[commands]`. The kernel runs the resolved shell command in the workspace with no agent session. |
| `skill` | — | **required when `kind = "agent"`**, nonempty string | Exact installed skill name passed to the runtime; no implicit `ab-` prefix is added. |

```toml
[finalize]
steps = ["publish", "release-notes"]

[finalize.publish]
kind = "check"
command = "publish"

[finalize.release-notes]
kind = "agent"
skill = "ab-release-notes"
```

The logical step name selects `[roles.<step>]` for agent routing — the same
rule an agent verify step follows, so one convention covers both:

```toml
[verify]
steps = ["acceptance"]

[verify.acceptance]
kind = "agent"
skill = "verify-acceptance" # repository-authored skill

[finalize]
steps = ["release-notes"]

[finalize.release-notes]
kind = "agent"
skill = "ab-release-notes"

[roles.acceptance]              # verify STEP name — not "verify-acceptance"
runtime = "pi"

[roles.release-notes]    # finalize step name
runtime = "pi"
```

For an agent *verify* step, the step's configured skill name remains a
deprecated alias for existing configurations and will be removed in a future
release. Finalize has never had such an alias.

Checks
write their completion and any follow-up with kernel attribution; agents retain
their session actor and transcript. Nonzero command exits, execution/launch
exceptions, and structured agent failures all produce `ok = false` plus a
follow-up observation. Either `ok = true` or `ok = false` drains the step, so
neither kind can turn an otherwise green build red.

Validation rejects a listed name with no table, a table whose name is not in
`steps`, a check command absent from `[commands]`, an unknown kind, or any
field outside the selected strict variant. Diagnostics name the logical step.

A post-step that produces repository content must select and commit its files
locally and leave a clean worktree. The runner proves the last published head
is an ancestor and performs the regular, non-force push through the Forge port
of the frozen SHA, confirming exact authoritative readback;
the agent never pushes. An unchanged `HEAD` creates and pushes no commit. Dirty
output, rewritten history, Git errors, and publication failures record the
step as failed and file an observation while the green build continues.

### `[accounts]`

Local dispatch refuses missing selected primary/alternate credentials before
claiming the repository lease. Selected internal and agent-step routes count;
unused descriptors are readiness-only. Sources are nonempty environment slots
or safely owned local refreshing logins. Local worktree Claude routes can use
the host login without a token; sandbox and hosted routes require the slot.
Startup inspects local records without claiming them before the repository lease. Successor preflight inspects transferable
sources without taking ownership; a missing source keeps the predecessor active
and raises upgrade attention. Config reloads hold account-dependent launches.
Hosted account slots use project secrets exclusively, including empty snapshots:
no deployment environment fallback. One durable repository condition per missing
account names its source and `ab secrets set VARIABLE` remedy (ChatGPT renewal:
`ab accounts login NAME --project`). The next tick recovers without per-build
retry or infrastructure-attempt consumption. Existing execution observation,
policy repair, controls and cleanup continue. Presence checks make no inference
request; present rejected credentials keep account-specific attention. Local
remedies are `claude setup-token` plus setting the configured variable, replacing
the Kimi membership key, or `ab accounts login NAME --local` for ChatGPT.
See [account admission](references/accounts.md#dispatcher-admission).


An open map of account name to a strict, nonsecret descriptor. Claude and Kimi
accounts use Claude Code; ChatGPT subscriptions require explicit Codex selection.
Provision Claude/Kimi credentials manually; authorize ChatGPT with
`bun ab accounts login NAME [--local|--project]`. Exactly one local dispatcher
or hosted refreshing secret owns renewal; guests only hold placeholders. Full
examples, remedies and regional routing are in [billing accounts](references/accounts.md).

| Field | Meaning |
|---|---|
| `kind` | `claude-subscription` for a setup token, `kimi-code` for a membership key, or `chatgpt-subscription` for a Plus/Pro plan through OpenAI sign-in. |
| `credentialEnv` | Portable dispatcher environment variable identifier, excluding reserved `AB_` control names. |
| `region` | Kimi only: `overseas` (default) or `china`; endpoint and egress host are selected together. |

### `[roles]`

An **open map** of role name → `{ runtime?, model?, account?, args?, extensions?, sessionBudgetSeconds?, alternates? }`.
These are the repository's roles for every build; a ticket label can select a
[`[profiles]`](#profiles) entry that overrides some of them for that build.
The four primary axes, session budget, and ordered alternate list inherit independently. The reserved `default` role must explicitly name a
runtime, is the raw inheritance base for every other role, and is **never
dispatched as a phase**. Its absence fails eager resolution before a session,
with a copyable fix and all registered runtime names. Four runtimes ship:
Named `[accounts]` are deployment-owned nonsecret descriptors, adopted atomically
with `[roles]`. The `account` axis inherits independently on primary and alternate
routes. A Claude route defaults to the sole Claude subscription account, and
ambiguity or incompatible runtimes fail validation. See [billing accounts](references/accounts.md)
for provisioning, ChatGPT sign-in destinations, Kimi regions, placeholders, single-owner renewal and metadata-only hosted readiness.

**`claude`** (local Claude Code CLI), **`codex`** (local Codex CLI; unqualified
`gpt-*` ids), **`pi`** (local Pi CLI 0.84.3 or newer; provider-qualified ids
such as the independent `openai-codex/gpt-5.6-sol` route), and **`antigravity`**
(local Antigravity CLI `agy`; unqualified `gemini-*`, `claude-*` and `gpt-*`
slugs). Pi runs headlessly
through RPC and uses that local installation's login and model catalog;
Autobuild does not install it. `ab models [query]` lists the local catalog, and
`ab models --available` filters it to configured credentials. Antigravity runs
headless `agy` turns with the operator's ambient agy authentication (keyring
sign-in, `GEMINI_API_KEY` with `modelProvider = "gemini"`, or ADC); Autobuild
does not install it and has no named accounts for it. Claude, Codex and
Antigravity delegate an omitted model to their CLI default; a Claude route selecting a Kimi Code account defaults to `kimi-for-coding`; Pi declares `kimi-coding/k3`.
Antigravity declares no tool-free one-shot, so slug naming uses the title
fallback and upgrade conflicts stay manual on Antigravity routes.
Trusted plugins may register additional runtime names;
they use the same role inheritance, default-model compatibility validation,
session event attribution, and optional one-shot capability path as builtins.

The pipeline resolves `plan`, `plan-review`, `implement`, `code-review`,
`finalize`, `reconcile` and an optimization node's `propose`, plus each **agent** verify and finalize step by
its logical step name. A verify step's configured skill name remains a
deprecated alias for existing configurations and will be removed in a future
release. The repository workflow resolves `harvest` and `harvest-review`. Each
judge session of an optimization objective's judge panel resolves `judge`. Two
non-phase judgments use the same runtime/model/args resolver: `slug` optionally
proposes pre-build naming, and `upgrade` proposes a resolution only when a
vendored skill merge conflicts. Both are tool-free one-shots and receive the
role's effective `args` and selected account. Missing slug capability uses the deterministic title fallback;
unavailable upgrade judgment retains the conflict for manual resolution.

A declared key that none of those routes requests is resolved and validated
like any other, and then never used — `ab dispatch` reports it at startup,
naming the key and the keys valid for this configuration, and reports a
deprecated skill-name key with the step name to rename it to. Both stay
warnings; neither blocks a session or changes which runtime and model run. A
`kind = "check"` step starts no session and so is not a route: naming a role
after one does not make it consumed. It is reported only when that check step is
its sole apparent route — a check step named `plan` leaves `[roles.plan]`
consumed by the core `plan` phase, and nothing is reported.

| Field | Default | Allowed / constraints | Effect |
|---|---|---|---|
| `runtime` | — | required on `default`; otherwise optional, nonempty string | Runtime for this role. A child that omits it inherits `[roles.default].runtime`. Must name a registered runtime. |
| `account` | — | optional, nonblank string naming a declared `[accounts]` entry whose kind matches the route's runtime | Named billing account for this role; inherits independently on primaries and alternates. Omission selects the sole Claude subscription account for a Claude route. |
| `model` | — | optional, nonempty string | Model for this role. A role that omits it inherits `[roles.default].model`; when neither names a model, a Claude route selecting a Kimi Code account uses `kimi-for-coding`, and every other route uses its runtime's own default. |
| `args` | `[]` | optional, array of nonempty strings | Ordered extra CLI argv tokens for every phase and tool-free one-shot invocation. Omitted ⇒ inherit `[roles.default].args`; a set list, including `[]`, replaces it wholesale. Each string is one token, without shell parsing. Model and parsed protocol/output-mode spellings are rejected eagerly; Claude routes with a selected account additionally reject `--settings`, `--setting-sources`, and `--bare` because Autobuild owns their authentication settings. Codex routes selecting a ChatGPT subscription account additionally reject `-c`, `--config`, `--profile`, `-p`, `--enable`, and `--disable` because Autobuild owns their provider and configuration routing. |
| `extensions` | no effect | deprecated optional array of nonempty strings | Compatibility-only field. Dispatch warns for each declaring role and directs migration to `args`. |
| `sessionBudgetSeconds` | policy fallback | optional positive integer | Active-time budget for each build phase session on this logical role; suspended intervals are excluded and native continuation retains the original ceiling. Omitted ⇒ inherit `[roles.default].sessionBudgetSeconds`; absent there too ⇒ `[policy].sessionBudgetSeconds`. One value covers the primary and every alternate. |
| `alternates` | `[]` | optional ordered array of strict `{ runtime?, model?, account?, args?, extensions? }` entries | Failure-triggered targets. Omitted ⇒ inherit `[roles.default].alternates`; a role list, including `[]`, replaces it wholesale. Each entry overlays that role's effective primary axes and is eagerly validated. `extensions` remains only the deprecated no-op. |

Inheritance is mechanical and **independent per field**: merge each configured
role over the raw `default` entry, then validate the exact runtime/model pair.
The named runtime must serve the named model. A model-only role never searches
for another runtime, and an incompatible inherited model is never replaced by
the selected runtime's default. The one implicit fill-in is benign: if neither
the phase role nor `default` names a model, a Claude route selecting a Kimi Code
account uses `kimi-for-coding`; every other route uses its runtime's own default.
Alternates overlay the primary runtime, model, account, and args before model
defaults are applied, so an alternate without an explicit or inherited model uses
the default for its own selected account and runtime. Compatibility failures name the role, runtime, model, and served
model families; all problems in `default` and every declared role are
aggregated by one eager resolver construction before judgment runs. Runtime
adapters reject the model and parsed protocol/output-mode options they
emit: Claude rejects `-p`/`--print`, `--output-format`, and `--model`; Codex
rejects `--json` and `--model`/`-m`; Pi rejects `--mode` and `--model`;
Antigravity rejects `-p`/`--print`/`--prompt`, `--output-format`,
`--input-format`, and `--model`. Claude
routes with a selected account additionally reject `--settings`,
`--setting-sources`, and `--bare` because Autobuild owns their authentication
settings. Codex routes selecting a ChatGPT subscription account additionally
reject `-c`, `--config`, `--profile`, `-p`, `--enable`, and `--disable`
because Autobuild owns their provider and configuration routing. This includes
using `-c` to set reasoning effort. Routes without an account retain the existing
argument behavior. Exact
spellings, `--option=value` forms, and documented compact short aliases join
that same role-naming aggregate. Antigravity also owns conversation
selection: `--conversation`, `--continue`/`-c`, and `--prompt-interactive`/`-i`
(including `=` forms) in `args` fail each turn as a configuration failure
before `agy` launches rather than at startup. Every other option passes through without
Autobuild validation, including sandbox, approval, session, tool, skill,
thinking, extension, lifecycle, and unknown options, even when it supplements
another adapter-emitted occurrence. Pi always
disables ambient extension discovery and explicitly loads the Autobuild bridge;
`--extension <path>` in `args` loads an explicit extension alongside it and
activates all tools that extension registers. With no such args, Pi loads no
operator-installed extensions. Effective args are recorded on session-start
facts. Dispatch
constructs it before any build launches; upgrade constructs it lazily on the
first conflict and converts a construction failure to the safe `conflicted`
outcome.

Each attempt starts from the primary. Overload, rate-limit, 5xx, timeout,
transport, unknown provider failures, and quota/usage/billing exhaustion try
alternates in order without consuming extra phase attempts. Authentication,
permission, and local runtime-configuration failures do not, with one
exception: a target whose runtime CLI executable is not installed falls through
to the next declared alternate, so the phase runs on the first declared target
whose CLI is present. An installed CLI with an unsupported version still stops
the chain, as does every other local runtime-configuration failure. When no
declared target has its CLI installed, the phase ends in one non-retried
`configuration` failure carrying the last target's missing-CLI message. Every
target has its own session/transcript; a continuation fallback starts fresh
from durable context. Selection is not sticky, so the next phase, continuation, or retry
starts from the primary. A suspended Harvest turn first retries its recorded
route, then tries the remaining configured targets in order. Its substitution
and failure evidence retain configured indexes even when that order starts at
an alternate; only a successful primary can remain live for producer revisions.
Only chain exhaustion writes the phase failure, and
the final failure controls retry behavior. Substitution starts and exhausted
failures retain the targets and verbatim errors durably. Core phases, agent
verify/finalize, Harvest and judge sessions use the chain; tool-free one-shots
do not.

A build phase session that reaches its captured budget is aborted and ended
best-effort. The kernel records retryable `phase.failed` with `phase session
budget expired after <seconds> seconds`, retries from the primary under the
existing phase-attempt cap, and raises an answerable policy escalation when
exhausted. Kernel expiry never selects an alternate. Operator cancellation does
not disable the captured deadline: cooperative adapters return promptly, while
the deadline releases a turn that ignores cancellation. If operator abort
arrived first, that release remains an abort control outcome with no alternate
or `phase.failed`. A typed terminal racing either boundary remains authoritative.
Agent finalize post-step expiry is failure-tolerant; Harvest and direct check
commands are outside this budget.

### `[profiles]`

An **open map** of profile name → `{ label, roles }`, for tickets that justify
different role settings without changing the roles every other build reads.

```toml
[profiles.deep]
label = "deep"

[profiles.deep.roles.plan-review]
model = "claude-opus-5-5"

[profiles.deep.roles.implement]
args = ["--effort", "high"]
```

- **Overlay.** A `[profiles.<name>.roles.<role>]` entry accepts the
  `[roles.<role>]` fields and may name any role, including agent verify and
  finalize step names and roles `[roles]` does not declare. Each declared
  field overrides; each omitted field comes from `[roles.<role>]`, then
  `[roles.default]`. A declared `alternates` list, including `[]`, replaces the
  inherited list. Key selection walks the step name, then its deprecated
  skill-name alias, against profile entries and `[roles]` together. An entry
  named `default` is refused.
- **Selection is fixed at claim.** `label` matches ticket labels
  case-insensitively after trimming. The dispatcher records the selected
  profile on `build.created`; relabelling later has no effect. A node and each
  child select from their own ticket. A ready ticket carrying two profiles'
  labels is not claimed and appears as a `queue:` line in
  `ab repository status` until it carries at most one. A ticket can only
  select a profile; it never supplies a model, runtime or argument itself.
- **Contents are live.** Every agent session of the build (plan, plan
  review, implement, code review, agent verify and finalize steps, reconcile,
  and the judges of a panel run on the build) resolves through the profile read from the current configuration, so an
  edit reaches only the builds that selected it, at their next session.
  `session.started.profile` records `{ name, configured }`. If a reload removes
  the profile, those builds continue on the repository roles and
  `ab build status` says the profile is no longer configured.
- **Validation.** Duplicate labels, a missing or blank label, and an entry
  whose effective runtime, model, args or account would be refused for a
  `[roles]` entry fail config load, `ab init --validate` and a live reload.
  Dispatch also warns at startup, never refuses, for a profile entry no build
  session requests (including `slug`, `upgrade`, `harvest` and
  `harvest-review`), a deprecated skill-name key, or deprecated `extensions`,
  naming the `[profiles.<name>.roles.<role>]` table.
- **Scope.** Sessions outside a build (`slug`, `upgrade`, `harvest`,
  `harvest-review`) never use a profile.

Mixing models across roles is **intentional**, not an inconsistency to clean
up: a reviewer that differs from the implementer catches more. The removed
legacy `[agent]` table is not an alias: config loading rejects it and directs
users to move its fields to `[roles.default]`.

### `[policy]`

Every field is a **positive integer** except `harvestMaxDrift`, which is a
nonnegative integer so zero can disable that trigger, and the open-PR
backpressure keys `maxOpenPrs` (no default; unset disables backpressure),
`resumeOpenPrs` and the boolean `excludeHeldOpenPrs`.

| Field | Default | Allowed / constraints | Effect |
|---|---|---|---|
| `upgradeDrainSeconds` | `900` | positive integer | Local generation drain deadline from handoff start; hot-reloaded while draining. |
| `dispatchLeaseTimeoutSeconds` | `60` | positive integer, greater than `dispatchLeaseRenewalSeconds` | How long the repository dispatch lease survives without renewal. A dispatcher that stalls longer reclaims it on waking unless another dispatcher took it, in which case it stops as `superseded`; a standby takes over a dead holder within this bound. Adopted at the dispatcher's next tick. |
| `dispatchLeaseRenewalSeconds` | `20` | positive integer, less than `dispatchLeaseTimeoutSeconds` | Interval between repository dispatch lease renewals; adopted together with the timeout. Configuration with renewal at or above the timeout is refused when it loads. |
| `sessionBudgetSeconds` | `3600` | positive integer | Active-time bound for each build agent session unless its logical role overrides it; native continuation retains accumulated time and excludes suspension. |
| `stallRounds` | `3` | positive integer | The same finding surviving this many review rounds auto-escalates for external judgment — the anti-loop guard. |
| `maxVerifyAttempts` | `3` | positive integer | Caps distinct failed verify cycles since the latest spec revision; passed and skipped cycles cost zero. |
| `maxDispatchAttempts` | `3` | positive integer | Caps consecutive dispatch failures before a setup-targeted `dispatch-failure-limit` escalation. |
| `maxSetupAttempts` | `3` | positive integer | Caps consecutive `[commands].setup` failures before a setup-targeted policy escalation. |
| `maxInfrastructureAttempts` | `3` | positive integer | Caps consecutive remote provider lifecycle failures before a setup-targeted policy escalation; a `retry` answer re-arms the budget. Teardown-abandoned provisioning does not count. |
| `maxReconcileAttempts` | `3` | positive integer | Caps completed reconciles that leave the PR conflicted against an unchanged authoritative base. Moving-base races do not consume the budget. |
| `maxReviewRounds` | `6` | positive integer | Default `maxRounds` for the `plan ⇄ plan-review` and `implement ⇄ code-review` convergence loops. When that cap parks a build, `ab answer <slug> --review-round-ceiling <n>` may replace it for only the escalation's loop and current spec revision. |
| `harvestThreshold` | `5` | positive integer | Newly unclaimed `observation.recorded` occurrences required to start one repository harvest run. |
| `janitorFailureAttentionSeconds` | `600` | positive integer | Consecutive janitor failure duration before build attention. |
| `janitorFailureEscalationSeconds` | `3600` | positive integer | Consecutive janitor failure duration before the build raises one escalation; the janitor keeps retrying. |
| `nodeIdleAfterSeconds` | `600` | positive integer | Quiet period before opened integration nodes enter idle polling. |
| `nodeIdlePollSeconds` | `120` | positive integer | Interval between idle node checks; durable activity wakes the next tick. |
| `janitorBackoffMaxSeconds` | `300` | positive integer | Cap on exponential janitor retry delay, starting at 30 seconds. |
| `dispatchBackstopSeconds` | `3600` | positive integer | Longest a work build goes without a janitor visit when nothing wakes it or makes it due; the dispatcher sweeps every work build from digests once per interval. |
| `forgeSafetyPollSeconds` | `600` | positive integer | Interval between forge safety polls of a build that waits on the forge, while the repository's GitHub webhook delivery is verified. Unverified, degraded or non-GitHub delivery polls every pass. |
| `harvestMaxDrift` | `3` | nonnegative integer | Other builds merged after the oldest unclaimed observation required to start a run; `0` disables drift. |
| `maxOpenPrs` | unset | positive integer | Open unmerged root PRs (leaves and integration nodes, not children of a node) at which the dispatcher stops claiming `high`, `normal` and `low` tickets. Urgent claims, in-flight builds, reconciles and landings continue. Unset disables open-PR backpressure. |
| `resumeOpenPrs` | `maxOpenPrs - 1` | nonnegative integer, at most `maxOpenPrs` | Once engaged, high, normal and low claims stay paused until the open root PR count is at or below this. Reaching `maxOpenPrs` takes precedence, so when this equals `maxOpenPrs` claims resume once the count falls below it. Inert without `maxOpenPrs`. |
| `excludeHeldOpenPrs` | `false` | boolean | Leave PRs whose active landing command is `hold` out of the count. Inert without `maxOpenPrs`. |

Dispatch failures share one budget across stages until runner attachment. At
exhaustion dispatch parks durably; bare `ab answer <slug>` and text guidance
both grant a fresh budget, while abort terminates without retrying. Workspace
failures owned by provider infrastructure recovery use only its existing budget.

The dispatcher also applies a fixed, non-configurable limit of three consecutive
executions that complete normally with exit code zero and no durable build
progress. Execution start/end, runner attachment and workspace lifecycle
bookkeeping do not count as progress. Pipeline, session, spec, publication/PR,
observation and acknowledged operator facts reset the streak; infrastructure,
budget and provider failures do not consume the allowance and retain their own
retry limits. Phase-boundary relaunch outcomes consume no allowance or failure
budget and raise no attention. Before a fourth actionable launch, the dispatcher raises one
setup-targeted `execution-no-progress` policy escalation naming the count and
the next action it expected the runner to take. Waiting, paused and terminal
builds are left parked, and pending operator commands remain executable.
Answering that escalation with guidance or a bare `ab answer <slug>` retry grants
three fresh executions. The guard is derived from durable facts, including on
supervisor restart, and uses the ordinary watch, dashboard and operator API
attention paths.

For each repeat conflict, Autobuild compares the target base of the latest
completed reconcile with a fresh authoritative base snapshot. An advanced base
proves the attempt lost a race and permits another reconcile regardless of the
attempt high-water. An unchanged base consumes `maxReconcileAttempts` and
escalates when the budget is exhausted. Ordinary current policy escalations carry
a closed `policyCause`; `phase.deferral-escalated` instead identifies an
own-build-read deferral and its answer resets no phase failures; reconcile no-progress uses `reconcile-no-progress`,
while `round` remains occurrence scope. Answering a runner-failure cause re-arms
only its matching phase and round. The phase-level `verify-failure-limit` cause
explicitly re-arms all rounds for its verify target, while
`reconcile-no-progress`, `publication-retry-limit`, `wait-unresolvable`,
`measurement-failed`, `target-rewritten`, `dirty-worktree` and the setup-only
cause reset no phase-runner failures.

`dirty-worktree` targets `implement`. Setup newly modifying tracked files
outside `[[generated]]` (except before a `reconcile` session), or a restack or
reconcile preparation finding them, raises it with the bounded paths. Guidance or a bare retry returns the build to
`implement` with those paths as feedback. A frozen preparation without a publish
intent is first superseded (`reconcile.superseded {cause: dirty-worktree}`) and
the files stay in the worktree. One with an intent settles first, with the
changes stored as artifact `dirty-worktree-<escalation>` for the agent to
re-apply. A superseded replay whose target also changed a dirty file stores
them the same way, because Git cannot carry them back to the build branch. Autobuild never commits or discards them itself, and the escalation
never needs an abort.
The closed cause map forces every future policy condition to choose one of these
semantics instead of inheriting behavior from a missing `round`. Runner failures
while checking progress or refreshing the base therefore remain counted after a
roundless no-progress answer. An already exhausted no-progress budget raises its
matching cause separately before another reconcile. Cause-less historical
raises retain their former round-shaped reset behavior, and roundless
policy/reconcile raises retain their former no-progress meaning, on replay
without migration. Post-reconcile verification follows the captured policy and remains
independently bounded by the distinct failed-cycle count in `maxVerifyAttempts`.

`stallRounds` counts *persistence chains*, which reviewers mark and the kernel
only follows. A finding's `persists` ids name prior-round findings whose defect
is still present in the work under review; a new instance of a defect class
whose reported instance was fixed is fresh work and starts its own chain,
however closely it resembles its predecessor. So the counter measures a
producer/reviewer stalemate rather than a defect category the loop keeps
converging on, and the kernel decides only whether a marked chain has survived
the threshold — never whether two findings are the same disagreement.

Harvest is driven by pressure inside `ab dispatch`, not by a wall clock, and
remains independent of build `capacity` and repository intake. Count reaching
`harvestThreshold` or drift reaching `harvestMaxDrift` starts a run. Drift is
measured from the oldest unclaimed observation and counts distinct later
same-repository merges from other builds; aborted and closed-unmerged builds do
not count. Once either limit is reached, the run claims the whole current
accumulation. Dispatch
tracks it without blocking watch ticks; a repository lease provides
cross-process single-flight. Recovery has its fixed per-run two-attempt budget,
separate from the configurable policy fields above.

### `[tickets]`

Names the TicketSource and owns its readiness/lifecycle state vocabulary.
Declarative only. The table is required: `readyState` has no default, and an
absent table fails clearly at `tickets.readyState` rather than making every
state eligible.

| Field | Default | Allowed / constraints | Effect |
|---|---|---|---|
| `source` | — | **required**, nonblank builtin or plugin registration name | Which provider backs all ticket operations. Unknown names report every available builtin and plugin source. |
| `readyLabels` | — (source-aware) | optional; array of nonempty strings | A ticket must carry **every** listed label to be dispatchable. `[]` = **no label gate**. Absent uses the source default below. Creation labels (`createLabels`) are ordinary labels and never satisfy this gate unless listed here; with the github/linear default `["autobuild"]`, `createLabels = ["autobuild"]` makes every Autobuild-filed ticket pass it. |
| `url` | selected build service | HTTPS URL (loopback HTTP allowed), no userinfo/query/fragment; hosted only | Ticket service independent of builds; required for local builds. |
| `readyState` | hosted, github: `ready` | non-blank string; required for other sources | The one workflow state a ticket must sit in to be dispatchable. Linear matches exactly and case-sensitively; file matches it case-insensitively to a state directory (`ready` → `ready/`); github matches the `autobuild:<state>` label ignoring case. There is no any-state mode. |
| `readyAssignee` | — | optional; sources that declare the capability: `linear` (`"me"` or an email), `github` (`"me"` or a username, managed-user `name_shortcode` logins included), declaring plugins; refused for `file`/`hosted` | Also require the ticket to be assigned to that user; unassigned tickets are never ready. With `github`, each ready scan reports ready issues that have no assignee in the ticket diagnostics; assign one to make it claimable. `me` is the credential owner: of `LINEAR_API_KEY` for `linear`, of the GitHub token for `github`. A `github` issue with several assignees matches any one of them. |
| `createAssignee` | — | optional; sources that declare the `assignees` capability: `github` (`"me"` or a username), declaring plugins; refused for `file`/`hosted`/`linear` | Assign every ticket Autobuild creates (`ab ticket create`, operator `tickets.create`, harvest proposals) to that user unless the create names its own assignees. `me` is the creating credential's owner, so a harvest proposal belongs to the filing dispatcher's owner. Pairs with `readyAssignee = "me"`. |
| `createLabels` | — | optional; array of nonblank label names with no surrounding whitespace; every source, with reserved names refused on `github` (`autobuild:<state>`, `autobuild-link:…`, `node`) and `linear` (`node`) | Add these labels to every ticket Autobuild creates (`ab ticket create`, operator `tickets.create`, harvest proposals, optimization attempts), unioned after the labels the create names, never replacing them. A harvest proposal carries `autobuild:proposal` plus these. `ab ticket import` never applies them. `[]` or absent adds none. |
| `teamKey` | — | required by `linear` and `hosted`, forbidden by `file` and `github`, allowed for plugins | The Linear team key (e.g. `"ENG"`), the captured prefix for new hosted ticket ids (`ENG-1`), or a plugin configuration field. Hosted numbers are project-local and continue across prefix changes; legacy ids remain aliases and readable inputs are case-insensitive. |
| `claimedState` | hosted, github: `doing` | optional nonempty string; forbidden by `file`, allowed for plugins | Workflow state `claim()` moves a ticket to when a build starts. |
| `doneState` | hosted, github: `"done"` | optional nonblank string | Project completion state and merged-ticket transition; hosted and github tickets only. A github ticket is done when its issue is closed as completed. |
| `createState` | — | optional, nonempty string | Default state for new tickets when a create does not name one. Absent = the provider's default (Linear: the team's default, e.g. Backlog; file: Triage; github: triage). |
| `triageState` | — | optional, nonempty string | State the dispatcher hands tickets back to for human triage — spec-gate bounces, aborted builds (unless `ab abort --to ready`), closed-unmerged PRs; an optimization attempt goes to the rejected role instead. Absent = Linear: Backlog; hosted, github: triage; file/plugin: Triage. Must name a state the tracker actually has — a Linear team only has "Triage" when its triage feature is enabled. |
| `proposalState` | — | optional, nonempty string | State observation harvest files approved proposals into. Absent = the resolved `triageState`, which keeps the human grooming gate. Setting it to `readyState` waives that gate: harvested proposals dispatch without being read. Keep it distinct from `triageState` — see below. |
| `backlogState` | — | optional nonblank string; every source | State that holds deliberately deferred work: the backlog role. Recommended (`ab init` writes `"backlog"` for file, hosted and github); unset means the role does not exist. Must differ, case-insensitively, from the ready, claimed, done, triage and proposal states and from `rejectedState`. |
| `rejectedState` | — | optional nonblank string; every source | State that holds considered-and-declined work: the rejected role. Recommended (`ab init` writes `"rejected"` for file, hosted and github). On github it is an issue closed as not planned or duplicate. A ticket in it never resolves a blocker, even if the source counts it complete, and never keeps a node incomplete. An [optimization node](references/optimization-nodes.md) is refused without it, and its attempts that settle `no-improvement`, `declined`, `stopped` or `aborted` move into it. Same distinctness rule. |
| `dir` | file: `.autobuild/tickets`; plugin: — | optional nonempty string; forbidden by `linear`, `hosted` and `github`, allowed for plugins | Root holding file state directories, or an existing plugin configuration field. |

`readyLabels` is the only source-aware readiness default. Dispatch resolves it
as follows:

| `[tickets].source` | `readyLabels` absent |
|---|---|
| `"linear"` | `["autobuild"]` — the historical label narrowing |
| `"github"` | `["autobuild"]` — the same narrowing, as an issue label |
| `"file"` | `[]` — no label narrowing; `readyState` selects the directory |
| plugin | `[]` — no host-imposed label convention |

An explicit `readyLabels` value always wins for every source.

`proposalState` is the one supported way to waive the grooming gate for
harvest, and it is deliberately not `triageState`. (An optimization node's
attempts are the only other generated work that reaches ready: grooming the
node's objective and budget is their dispatch decision.) Do not suggest pointing `triageState` at the
ready state to get auto-dispatched proposals: `triageState` is also where a
spec-gate bounce merges, so a nonconforming ticket would be claimed, bounced,
and reclaimed on every tick. `proposalState` moves only what harvest files.

Cross-field rules, each an **error**:

- `source = "linear"` without `teamKey`; or with `dir` set.
- `source = "github"` with `teamKey`, `dir` or `url` set. The forge
  repository is the tracker, so no other key is required.
- `readyAssignee` on a source that doesn't declare the capability (`file`,
  `hosted`, or a plugin source without it). The error names the source; for a
  plugin it comes at startup and `ab init --validate`, after plugins load, and
  a live reload that adds it is rejected.
- `createAssignee` on a source that can't store assignees (`file`, `hosted`,
  `linear`, or a plugin source without the `assignees` capability), the same
  way. `ab init --validate` also reports a `"me"` whose credential has no user
  and a user who can't be assigned issues in the repository.
- A `createLabels` entry a builtin source reserves: on `github` an
  `autobuild:<state>` label (the `autobuild:proposal` and `autobuild:aborted`
  markers are allowed), an `autobuild-link:` label, or `node`; on `linear`,
  `node`. A live reload that adds one is rejected.
- `source = "file"` with `teamKey` or `claimedState` set. `dir` is **optional**
  here — absent means the default above, which is why the schema leaves it
  optional rather than giving it a `.default()`: that is what keeps the
  linear-only rule above meaningful and lets the factory tell a defaulted `dir`
  from an explicit one.
- Every other name is plugin-selected after loading. The factory receives the
  existing ticket table, environment, and absolute repository root; no untyped
  plugin-options table is added. The selected dispatch instance serves
  readiness, dependencies, claim, comments/transitions, harvest creation, and
  janitor completion. Every source-agnostic `ab ticket` command loads and uses
  the same configured registration.

The file tracker is **directory-per-state**: `<dir>/<state>/<id>.md`, where
every directory directly under the root is a state: the four lifecycle
directories `triage/ ready/ doing/ done/` (always present, created on first use)
plus the configured backlog and rejected role states (created on the first role
move) and any others the repository adds. A state exists when its
directory exists; state names match directories case-insensitively, and a name
with no directory is an error listing those that exist. The directory *is* the
state, so a transition or
claim is a rename — frontmatter carries no `state`/`claimedBy`, and a ticket
body survives byte-exactly because a move never rewrites the file. A malformed
record in any state directory is diagnosed with its path and validation
problem, left untouched, and excluded from listing/claim so unrelated valid
ready work can continue. `ab ticket list` sends those diagnostics to stderr and
keeps JSON stdout as one bare valid-ticket array. Tracker-wide safety checks
remain fatal: the same id in two state dirs is a loud error naming both paths,
as are root-level ticket files with no state and filesystem failures. When
`dir` is defaulted, the backlog writes its own `.gitignore` of `*`, so git never sees it; an
explicit `dir` is the user's and is left alone. Operator agents and humans drive it
through the source-agnostic `ab ticket` commands rather than running `mv` or
`mkdir` by hand; `ab ticket state create` makes a new state.

The `github` source reads the issues of the forge repository, the GitHub
repository `origin` names. Ticket ids are issue numbers (`123` or `#123`), and
pull requests are never tickets. An open issue with one `autobuild:<state>`
label is in that state; an open issue with none is in triage, so issues filed
on GitHub arrive there; an open issue with two or more is excluded with a
diagnostic naming it and its labels. Closed as completed, or closed with no
recorded reason, is done. Closed as not planned or duplicate is the rejected
state, or a fixed `not-planned` state when `rejectedState` is unset, which is
never ready, never resolves a blocker and cannot be moved into. Reopening an
issue on GitHub returns it to triage: the first read strips a stale pre-reopen
state label. That check reads the issue's last 100 label and reopen events, so
an issue whose deciding event is older is excluded with a diagnostic until its
state label is removed and re-added. Blockers are native GitHub issue
dependencies; a blocker in another repository never resolves. Blocker reads use
the dependency list, not GitHub's lagging dependency summary, except broad
listings and export, which can miss a blocker recorded seconds earlier. Claim
re-reads blockers and leaves a ticket whose blocker was added after the
dependency check ready for the next scan, and a ready-bound create with
blockers opens in triage and moves to ready only after every blocker is
recorded. The ticket's own
issue is always a `closes` link. Links to other issues show on GitHub as
`autobuild-link:<intent> #<n>` labels, one repository label per linked issue
and intent, never deleted when unused; state and link labels are never ticket
labels, and writes naming them are refused. The `autobuild:proposal` and
`autobuild:aborted` labels that harvest and abort apply are ordinary labels,
so `proposal` and `aborted` cannot be states. Creation labels are ordinary
labels too, created on demand like any other. Dispatcher notices post as issue
comments, but tickets carry no comment history, so `ab ticket show` lists none;
export and import read it explicitly.
Assets live in the BuildStore. A node is an issue with the exact `node` label,
and a ticket targets a node by being a sub-issue of the node's issue; a parent
without that label, or in another repository, is grouping that gives no target
and is left untouched (see [integration trees](references/integration-tree.md)).
There are no guarded writes. Export and import are supported, and
import remaps every id to a new issue number (see the
[ticket migration procedure](references/ticket-migration.md)). Dispatcher reads are conditional requests whose validators
live under the local state root and are evicted after 7 days unused, so an
unchanged repository costs a tick no primary rate-limit budget. Rate limits
surface as the ticket-source rate-limit error. Each search page is one GitHub
search API request on its own 30-per-minute quota; exhausting that quota
refuses only searches until its reset, while a secondary rate limit pauses the
whole source, like any other GitHub request. A keyed create needs
`idempotencyKeyReservedAt`, the earliest time the key could first have been
used; harvest supplies it. Drive all of it through `ab ticket`, never by
hand-editing state or link labels.

State counts from the `github` source are display-only: each `countStates` or
`listStates` call sends one fresh GraphQL request, plus one more per further
page of 100 `autobuild:` labels, and nothing is cached; done and rejected follow GitHub's search-index lag. Three cases
approximate. A stale reopen label counts in its label's state until the first
read strips it. An issue with two or more state labels counts once in each of
them; the first read reports it, and counts correct once its labels are fixed.
A closure that predates GitHub's close reasons reads as done but may count as
rejected or `not-planned`, and never heals. Ticket reads, readiness and blocker
resolution are always exact.

**Secrets never live in this file.** `LINEAR_API_KEY` and plugin-declared
`requiredEnv` credentials are environment variables (a local `.env` works).
The `github` source reuses the forge credential: `GITHUB_TOKEN`, then `GH_TOKEN`,
then the gh CLI's `gh auth login`. It needs Issues read and write, and Metadata
read, on the repository, and a user token's user needs triage or write access,
because GitHub silently drops label changes below that. The source fails such a
write with a permission error, and `ab init --validate` reports it.
Missing plugin credentials name both the selected source and every missing
variable. If a user asks you to put an API key in `autobuild.toml`, use the
environment variable instead and say why.

### `[orchestrator]`

Enables credential-free sandbox environments per session owner and repository,
driven by external agents through `sandbox.*` tools: `sandbox.open`,
`sandbox.status`, `sandbox.close` and `sandbox.refresh` manage the
environment's lifecycle, and the remaining tools work inside it. Operators run in external
harnesses; the service never starts or resumes them. The table is strict and
restart-classified.

| Field | Default | Allowed / constraints | Effect |
|---|---|---|---|
| `enabled` | unset: on when hosted, off locally | boolean | Enables external sandbox tools, archive cleanup and dispatcher idle settlement. An explicit value wins on every host. |
| `sandbox` | — | strict subtable | The sandbox behavior knobs; absence reads as the defaults below. |

Unset `enabled` resolves per host: a hosted deployment serves the sandbox tools,
while local `ab mcp`, dispatch and `ab init` leave them off. Dispatcher releases
older than this default deposit an explicit `enabled = false`, so their
projects stay off until they upgrade.

The removed runner settings `model`, `invocationBudgetSeconds`, `approvals` and
repository-default `wake` are rejected in new config. Historical effective
config artifacts remain readable. New sessions have no inherited wake settings;
explicit session wake writes are durable facts and do not execute turns.

`[orchestrator.sandbox]` fields:

| Field | Default | Allowed / constraints | Effect |
|---|---|---|---|
| `idleMinutes` | `30` | positive integer | Minutes without a sandbox tool call after which the operator sandbox stops, keeping its snapshot; a later sandbox.open resumes it. On vercel-sandbox the provider's own timer stops it, and every tool call extends that timer, so no dispatcher tick is needed; the dispatcher tick's janitor also stops an environment whose journal evidence is older, so it is no longer the only idle stop. |
| `environmentVariables` | `[]` | array of nonblank names | Names of non-secret host variables forwarded into the sandbox — the only non-toolchain environment it ever sees, during provisioning/setup and tool exec/start alike. Unset means none. |

The credential-free rule is structural, not advisory: the environment receives
no store, forge, ticket-provider, or model credential, and naming any of
`AB_STORE`, `AB_TOKEN`, `GITHUB_TOKEN`, `GH_TOKEN`, `LINEAR_API_KEY`,
`VERCEL_OIDC_TOKEN`, `VERCEL_TOKEN`, `VERCEL_TEAM_ID`, `VERCEL_PROJECT_ID`, or
`AI_GATEWAY_API_KEY` in `environmentVariables` is a config error. The typed
operator tools remain the only route to build state from inside the sandbox.

Lifecycle an operator agent should follow:

- **Open, then poll.** `sandbox.open` returns at once with state
  `provisioning`, `resuming`, `ready` or `failed`; provisioning runs in the
  background of the serving process. On vercel-sandbox the slow tail
  (dependency install, runtimes, setup) runs detached inside the sandbox, so
  it is not bound by the serving request. Poll `sandbox.status` (safe to
  repeat; it also reports the checkout head and the recorded base head) until
  it reports `ready`. Its only write records a finished attempt's outcome,
  exactly once, whichever process observes it.
- **Not ready refuses.** Until then `sandbox.exec`, `start`, `read_file`,
  `write_file`, `publish` and `refresh` refuse with code `sandbox-not-ready`
  and a `state` field (`absent`, `provisioning`, `resuming`, `stopped` or
  `failed`); none of them provisions. A `failed` status carries the failing
  stage and a redacted message; open again to retry.
- **Close keeps work.** `sandbox.close` stops the environment and its detached
  commands, releases provider capacity and keeps the checkout; a later
  `sandbox.open` resumes it. Closing nothing succeeds and does nothing.
- **Refresh is not destructive.** `sandbox.refresh` fast-forwards a clean
  checkout to the current base-branch head and records it as the publication
  base. A dirty checkout refuses with `sandbox-refresh-dirty`, a diverged one
  with `sandbox-refresh-diverged`, and a refusal changes nothing.
- **Reset is.** `sandbox.reset` discards everything and re-provisions from the
  current base head in the background, returning the `sandbox.open` result;
  poll `sandbox.status` again.
- **Idle stops.** An idle environment stops after `idleMinutes` without a
  sandbox tool call, keeping its checkout. On vercel-sandbox the provider's
  own timer stops it and every tool call extends that timer, so no dispatcher
  tick is needed; the dispatcher janitor is a second stop, no longer the only
  one. A stopped environment refuses tools with `sandbox-not-ready` (`stopped`)
  until `sandbox.open` resumes it with its committed and uncommitted work
  intact. `sandbox.status` never resumes it, so a failure recorded inside a
  stopped sandbox surfaces through the next `sandbox.open`, which reports it
  with its original stage. A failed environment is kept (stopped by its timer
  or `sandbox.close`) until the next `sandbox.open` records the failure and
  re-provisions; if that record cannot be written, open refuses with "nothing
  was discarded; call sandbox.open again".
- A workspace provider without this lifecycle answers `sandbox.open`,
  `status`, `close`, `refresh` and `reset` with code `sandbox-unsupported`.

Tool bounds: `sandbox.exec` waits at most **300 seconds**; stdout and stderr
are each truncated at **65,536 bytes** with a
`[truncated by autobuild: output exceeded 65536 bytes]` marker; `sandbox.reset`
and archiving a session owner's last session are **destructive**; there is at
most **one** environment per session owner and repository.

Publication: `sandbox.publish` takes a title (1–200 characters), an optional
body (≤65,536 characters), and an optional explicit commit, and takes your
sandbox's current head commit to a pull request. It refuses when the checkout
has uncommitted changes — tracked or untracked (the sandbox's own provisioning
marker is excluded) — and when the commit is not a descendant of the base head
recorded when the sandbox was provisioned, last refreshed, or reset — a pre-existing environment without a recorded
base head asks you to run `sandbox.reset` first. The rule is PR only, never the
base branch: the sandbox itself never pushes and holds no credential — the push
and the PR creation are kernel plumbing through the workspace provider's
publication capability, to one deterministic operator branch per session owner and
repository, so a later publish updates the same PR's head. A publication is a
repository-journal fact naming the session owner (the `operator` field), the session, the branch, the
commit, and the PR; a refused or failed attempt is journaled too.

Where the tools are served:

- **Local `ab mcp`** reads the checkout's config at startup. It lists the
  `sandbox.*` tools only when `[orchestrator] enabled = true` and the backend
  builds; `sandbox.publish` also needs a forge and provider publication.
- **Hosted `/mcp`** lists every `sandbox.*` tool whenever the deployment can
  host operator sandboxes. Each call is checked against the repository's latest
  deposited effective config and refused with a typed code that names the
  reason:

  | Code | Reason |
  |---|---|
  | `sandbox-orchestrator-disabled` | The latest effective config sets `enabled = false` (older releases write it explicitly). |
  | `sandbox-no-effective-config` | No dispatcher has deposited an effective config for the repository. |
  | `sandbox-effective-config-invalid` | The latest deposited effective config cannot be read. |
  | `sandbox-credentials-missing` | The project's provider cannot host a sandbox and the deployment lacks Vercel or forge credentials; the message names which. |
  | `sandbox-backend-unavailable` | The sandbox backend could not be built. |

  A new deposit takes effect on the next call. Only `vercel-sandbox` can host
  a sandbox on a deployment, so a project with any other workspace provider,
  such as `git-worktree` dispatched locally, gets one from the deployment's
  Vercel Sandbox provider. That needs the deployment's Vercel credential and
  `GITHUB_TOKEN` or `GH_TOKEN`. The forge token is the git read credential,
  injected only by the host-side egress transform on upload-pack requests; the
  guest never sees it. `sandbox-not-ready` applies here as it does locally;
  the Vercel Sandbox provider implements the whole lifecycle, so
  `sandbox-unsupported` does not arise on a deployment.
- **A hosted per-repository URL** (`/mcp/<host><path>`) lists `sandbox.*` only
  when that repository's latest deposited effective config enables
  `[orchestrator]`. Calls keep the same typed codes.

### `[upgrade]`

| Field | Default | Meaning |
| --- | --- | --- |
| `automatic` | `true` | Check and adopt changed runtime targets automatically. |

`[upgrade] automatic` is a strict boolean, defaults to `true`, and hot-reloads.
Resident checkout dispatchers check every 60 seconds, independently of tick cadence.
Exact changed targets can include downgrades. Missing or inconsistent declared-pin
metadata never falls back to installed mode. Source-mode launches follow
the authoritative base commit using packaged-content and production-lock equality,
without modifying operator or build worktrees. Equal-content advances still record
the latest resolved target SHA. Compatible generations overlap through the durable draining handoff described above. `--once`, origin-mode and direct hot
presentation modes bypass automatic adoption. Operator stop wins over cutover.
Repository status shows the current upgrade condition: the live handoff (both
generations, takeover, outstanding draining builds and deadline), the current
generation's resolved target and latest outcome, and the latest settled outcome
from an earlier generation. A failure that a later different resolved target or a
later generation replaced is marked `(superseded)` and needs no action. The
`upgrades` value keeps a bounded window of 16 recent runs; full upgrade history
stays in the repository journal;
`dispatcher.upgrade-failed` and `dispatcher.runtime-rolled-back` are actionable attention. Status also exposes the last rollback and current-lineage hold. Unrelated base commits do not
retry an unchanged failed target. No registry credentials belong in these facts.

### `[hooks]`

An open map of hook name → observe-only hook. The lease-holding dispatcher
delivers each record that matches the hook's filter to its command or URL, so
tooling reacts to attention without keeping its own `ab watch` alive.

| Field | Default | Meaning |
| --- | --- | --- |
| `command` | one of `command`/`url` | Shell command run with `sh -c` from the checkout, once per record. |
| `url` | one of `command`/`url` | Endpoint that receives one signed JSON `POST` per record: `https`, or `http` only to loopback (`localhost`, `127.0.0.0/8`, `[::1]`); no credentials or fragment. |
| `secretEnv` | required with `url` | Name of the dispatcher environment variable holding the signing secret; rejected on a command hook. |
| `events` | absent | `ab watch --event` globs, catalog-validated; absent means the default watch attention set. |
| `timeoutSeconds` | `30` | Per-delivery limit; a timeout is a failure and kills a command's process group or abandons a request. |

- **Validation.** Names use ASCII letters, digits, `.`, `_` and `-`; a duplicate
  table, no target or both `command` and `url`, a bad `url`, a `url` without
  `secretEnv`, an empty `events` list, or a glob matching no build or repository
  event type (or `dispatcher.lost`) is rejected naming the hook, at startup and
  on reload. The dispatcher also rejects a `secretEnv` variable that is unset or
  blank in its own environment, naming the hook and the variable but never a
  value. `hooks` hot-reloads. The **hosted dispatcher rejects command hooks** as
  a config error, never silently ignored, and **delivers url hooks**.
- **Record.** stdin carries exactly one record per invocation: the line `ab watch
  --json` prints for the same event under the same filter, including derived
  observations such as `build.consent-ready`. The record's `id` is stable across
  redelivery; its `cursor` is the hook's position after it. The environment drops
  build and session identity and adds `AB_HOOK=<name>`.
- **Webhook.** A url hook gets one `POST` per record. The body is the record
  line without its newline (`Content-Type: application/json`), with headers
  `Autobuild-Hook` (hook name), `Autobuild-Delivery` (the record `id`, stable
  across redelivery), `Autobuild-Timestamp` (Unix seconds, per attempt) and
  `Autobuild-Signature: v1=<lowercase hex HMAC-SHA256 of "<timestamp>.<body>">`
  keyed by the secret. A 2xx response within the timeout is success; any other
  status, a redirect (never followed), a timeout or a connection error is a
  failure. Receivers recompute the signature over the raw body, compare in
  constant time, reject stale timestamps (five minutes is reasonable) and
  deduplicate on `Autobuild-Delivery`. The secret never appears in events,
  status, logs or errors.
- **Guarantee.** For a command, exit 0 within the timeout is success. Records arrive in order,
  one invocation at a time; delivery is at least once, so consumers deduplicate
  by `id`. Hooks run outside the dispatch tick and nothing reads their outcome:
  a hook never delays or changes a build, a tick or another hook.
- **Progress.** Durable per hook name (the latest `hook-progress.<name>`
  repository artifact) across restarts, hot upgrades and reloads. A new name
  starts when first loaded, without history; a renamed hook starts fresh; a
  changed command or filter resumes from saved progress. History too old to read
  resumes from the current position and records `hook.skipped`. `ab dispatch
  --once` makes one delivery pass per hook and stops at the first failure; a
  delivery in flight at a hosted invocation's deadline is stopped and
  redelivered next pass.
- **Failure.** Retries back off to one minute between attempts. Five minutes of
  continuous failure records `hook.failing` once per episode; the next success
  records `hook.recovered`. All three `hook.*` events are default watch
  attention. `ab repository status` lists each hook's last delivery, backlog or
  "caught up", and current failure.

## Setup and upgrades

For 0.x upgrades, first read the [migration reference](references/migration-1.0.md):
merge-policy conversion and resumed-build behavior are part of adoption.

**`ab init <target> [--force]`** runs *outside* build sessions — it takes a
repo path, needs no `AB_*` environment, and is safe to re-run. It:

- Probes every registered runtime and reports whether it is usable, including a
  diagnostic reason. Setup launch selection uses the fixed product order
  `claude`, `codex`, `pi`, then `antigravity`; it never depends on repository content or a user
  questionnaire.
- If config is absent, writes a valid stack-neutral skeleton with empty
  `[commands]`, no verify or finalize steps, a valid local ticket gate, and one
  explicit runtime solely as a schema placeholder. It reads no package or
  language manifest and invents no command.
- Vendors 14 skills before handoff, including the locally editable
  [repository setup reference](references/setup.md) in the installed `ab-guide`
  tree. On an interactive terminal it starts the selected coding-agent CLI in
  the target repository with a short prompt to read that reference and
  propagates that process's exit status. The direct child inherits terminal I/O
  but no ambient `AB_*` identity, and creates no build, session, event,
  transcript, or BuildStore record.
- Without an interactive terminal or usable shipped runtime, deterministic
  installation still succeeds. Init prints every probe reason and the exact
  setup prompt for the user to run in a coding agent.
- The setup agent inspects the repository, configures real commands and verify
  steps, independently chooses pipeline role runtimes/models, configures the
  ticket source and credentials supplied through the environment, arranges
  an acceptance check through a repository-owned agent verify skill in every
  repository. Wire an existing maintained end-to-end or browser test suite into an ordinary `check` step. If none exists, do not create one during setup. The acceptance check neither substitutes for nor seeds a suite. It completes `bun ab init --validate`, fixing failures
  and reviewing warnings. The human then starts `bun ab dispatch` and opens
  their operator agent with `ab-operate` to create and groom the first ticket,
  checking presence before taking the role; an existing operator picks up ready work.
- It never overwrites config once the file exists, even with `--force`; a rerun
  launches or prints a prompt that asks the agent to review and improve it.
- Idempotently adds the exact `.autobuild/` rule to the target's `.gitignore`,
  preserving every existing byte/rule and handling a missing trailing newline.
- **Copies each complete canonical skill directory** to
  `.agents/skills/ab-<name>/` — `SKILL.md` plus references/supporting files,
  not links. Every file is **editable**: per-repo customization is the point.
  Unknown repository-local support files are left alone.
- Links `.claude/skills/ab-<name>` → the `.agents` directory, so Claude, Codex,
  and Pi discover **one** editable tree rather than diverging copies. If the
  `.claude/skills` and `.agents/skills` roots already resolve to the same
  directory, that repository-level alias satisfies discovery: no per-skill
  link or legacy `.claude` pristine migration is attempted.
- Records the **pristine** installed tree at
  `.agents/skills/.ab-pristine/ab-<name>/` — repo-versioned, and the per-file
  base for `ab upgrade`'s three-way merges.
- Rewrites frontmatter on install: `name` → `ab-<name>`, and
  `disable-model-invocation: true` on every skill outside the model-invocable
  set (`ab-spec`, `ab-tickets`, `ab-guide`, `ab-operate`).

The final report states `autobuild.toml: written|skipped`, aggregates all skill
counts, names only attention-worthy `kept` and `overwritten` skills, and reports
every runtime probe result. A distinct real `.claude/skills/ab-*` directory is
not mistaken for an alias: init processes the remaining skills, accumulates all
such conflicts with move/remove guidance, skips setup, and exits nonzero. The
interactive path otherwise names the selected setup runtime; the fallback
prints its manual-run instruction and exact prompt. Non-TTY output is plain
text.

**`ab --version`** reports the installed package version, Bun-recorded commit
when available, and plugin API version using local distribution metadata only.
It works outside a repository, needs no config or `AB_*` session, and performs
no network request.

**`ab upgrade <target> [--no-self-update | --version <semver>]`** updates only
when explicitly invoked. By default it resolves the latest published version on
the installation's channel — the npm registry for a registry install, or the
latest full GitHub Release from the repository recorded by a Bun forge install
(including a fork) — installs it with the matching local/global Bun mechanism,
then hands off to that replacement binary. The fresh process therefore supplies both skill
defaults and merge logic. `--version` selects an exact release, including an
older one; `--no-self-update` merges against the installed distribution. Source
checkouts are never mutated and still merge installed skills, even with an
exact selector. For latest, unknown/contradictory provenance and lookup/install
failures warn and continue. For an exact release, mechanism, resolution, or
install failure stops before skill merge. No other command checks for or
installs a release.

A local Bun update changes the dependency in its owning project's
`package.json` and the matching `bun.lock` resolution. An existing global
install changes Bun's global package-manager state instead. Before either can
write, upgrade captures the target repository's Git baseline and carries it to
the replacement binary.

After that distribution decision, upgrade three-way merges every distributed
skill file as *pristine base × local edits × new default*, with a standing bias
toward **the local customization** — upstream is adopted only where it doesn't
collide with what the repo deliberately changed. New upstream files are
delivered; an upstream-removed unedited file is removed, while a customized
copy becomes a preserved repository-local support file.
Outcomes:

| Outcome | Meaning for the repo's files |
|---|---|
| `current` | Local already matches the new default, or the repo's edit stands as-is. Nothing written. |
| `adopted` | Upstream's version taken; pristine advanced. |
| `merged` | Clean three-way merge; live file and pristine both advanced. |
| `resolved` | Merge conflicted; a local-biased agent proposal passed deterministic validation, so that live file was resolved and its pristine base advanced to incoming. |
| `conflicted` | Resolution was unavailable, failed, declined as ambiguous, or failed validation. Both sides of that file stay **byte-untouched** for a human — **conflict markers are never written into a live skill**. |
| `installed` | In the distribution but not yet in the repo — installed fresh, like init. |
| `removed` | A fixed retired distribution skill had pristine provenance and either its unreferenced live tree matched pristine and was removed with its owned discovery link, or its canonical live tree was already missing and obsolete provenance plus any owned dangling link were removed. |
| `kept` | A fixed retired skill was customized, still configured, or unsafe to remove, so its live copy remains local; or an otherwise removable canonical copy was deleted while a user-owned Claude discovery entry was preserved and remains discoverable. Obsolete pristine ownership is cleared. |
| `unknown` | An installed `ab-*` skill absent from the distribution. **Left alone** — local skill additions are legitimate. |

The `removed`/`kept` classifications apply only to the fixed retirements
`ab-setup` and `ab-verify-e2e`. A pristine record proves Autobuild provenance;
a same-named repository-authored skill without one is untouched. Upgrade keeps
a retired skill named by an agent verify or finalize step, and parses config
conservatively so an inspection failure also keeps it. A user-owned
`.claude/skills/<name>` discovery entry — a distinct real directory or foreign
symlink — is preserved byte-for-byte, enters the structured discovery-conflict
report, and makes upgrade exit nonzero even when the corresponding
canonical/pristine trees are retired. A preserved symlink keeps its exact link
text and target. Every terminal classification clears obsolete pristine
ownership, making the retirement report one-time and preventing later link
recreation, resurrection, or re-reporting.

After a conflict-free merge, upgrade makes one local commit by default. It
includes only each reported skill's canonical tree, pristine record, and Claude
discovery path, plus `package.json` and `bun.lock` when this run's local Bun
update wrote those files inside the target repository. A global update adds no
path, and no owned change means no commit. Additions, modifications, links, and
deletions are included; unrelated staged, unstaged, and untracked work remains
untouched. The message identifies `ab upgrade` and lists every byte-changing
skill with its reported outcome. `--no-commit` disables this behavior and is
preserved through self-update handoff. If a replacement child receives the
handoff marker without the pre-self-update baseline — possible when an older
parent launches a newer child — it suppresses the entire automatic commit,
names the cross-version compatibility reason, and leaves all upgrade-owned
changes uncommitted for you. Skill-upgrade results and the report's
existing exit code remain unchanged.

Any content conflict, discovery conflict, pre-existing dirt in an owned path,
non-Git target, changed HEAD/worktree identity, or in-progress merge, rebase, or
cherry-pick likewise suppresses the whole commit with a named warning. If upgrade
cannot snapshot the worktree's Git index, it warns and declines to stage. A
staging or commit failure restores that exact pre-attempt index and reports the
original Git failure without touching merged worktree files. The report's
existing exit code is unchanged; upgrade never pushes or rewrites history.
With automatic upgrades enabled, pinned dispatchers adopt the changed version
once the commit reaches the configured base branch. Installed-mode dispatchers
follow their original installation when its version changes. Source-mode
dispatchers follow packaged changes merged to the base, including canonical skills
shipped by that distribution, without requiring a version bump. A consuming
repository's vendored-skill-only merge does not change the installed runtime.
The successor passes config/store and
protocol-write preflight before yield; compatible generations drain, otherwise
cutover suspends local sessions immediately. Existing runners keep execution leases while the
successor owns repository work. At completed phase boundaries local and remote runners
request relaunch onto the accepted target; the current owner resumes them from
durable state. Remaining local sessions suspend at the hot drain
deadline and resume through their durable session records. After an automatic runtime
rollback, phase work continues on the restored runtime at the next boundary;
unreadable decisive facts defer with attention. The held target waits for a changed
resolved target or a fresh operator launch, independently of store compatibility.

The agent gets a fixed per-file deadline of at least ten minutes. While it is
resolving and stdout is interactive, `ab upgrade` continuously redraws one line
with the skill and file path, elapsed time, and `Ctrl-C to cancel`. Ctrl-C then
aborts only that agent invocation, records the file as the usual byte-preserving
`conflicted` outcome, and continues through later files and skills. Ctrl-C when
no resolution is active retains ordinary process termination. Piped and other
non-TTY output has no indicator, cursor sequences, or changed bytes. Timeouts
and cancellations remain content conflicts with exit zero; only Claude
discovery conflicts make upgrade exit nonzero.

The agent output is only an untrusted proposal. Each merge uses unguessable
labels so marker-looking skill content cannot impersonate that merge's
structure. `ab upgrade` requires a
complete file with every region outside the uniquely labelled conflict hunks
unchanged and in order; `SKILL.md` additionally requires the same namespaced
frontmatter identity. Standard marker lines are rejected in agent-authored hunk
gaps but allowed when already protected as exact clean content. Validation
finishes before either file is written. A rejected proposal remains report-only alongside the marked merge diagnostic;
the CLI prints the exact pristine path to merge by hand. Distinct real Claude
skill directories are a separate discovery-conflict class: upgrade processes
all skills, reports every collision with move/remove guidance, and exits
nonzero, while content-level `conflicted` outcomes retain their exit-zero
contract. Local customization survives upgrades, and divergence is visible
instead of silent.

## Local state and store selection

By default, each Git repository owns one self-contained state tree at
`<main-repo>/.autobuild/`:

- `autobuild.sqlite` — build records, event logs, and repository journals.
- `blobs/` — content-addressed artifacts.
- `tickets/` — the default location for the `file` ticket source.

Build worktrees live outside the checkout, so tools that walk parent
directories for `node_modules` never reach the checkout's packages. A state
tree outside the checkout keeps them in its own `worktrees/`. Otherwise they
go to `$XDG_STATE_HOME/autobuild/worktrees/<checkout>-<hash>/`, which defaults
to `~/.local/state/…`. The destination is checked on real paths: it must not
resolve inside the checkout, and no directory from it up to `/` may hold
`node_modules`. When the check fails, each new build fails to provision with an
error naming the remedy, and dispatch shows the same message as a startup
notice. Builds already in a worktree continue and release. Builds whose
worktree is still at the old `<main-repo>/.autobuild/worktrees/` location
resume, clean up and release in place; nothing new is created there.

The main checkout comes from Git's absolute repository/worktree topology, not
blindly from the current worktree's top level or the parent of its Git common
directory. Commands run in an autobuild-created linked worktree therefore read
the main checkout's state and file tickets, while submodules and
separate-Git-dir checkouts keep distinct roots beneath their own working trees.
Store state has no home-directory fallback: a repository with no state tree
starts empty.

Every command uses the same precedence: explicit `--store <ref>` > nonempty
`AB_STORE` > `[store] url` > `<main-repo>/.autobuild`. Relative local overrides are normalized
against the main checkout. A local override relocates the whole state tree,
including default file tickets, and build worktrees follow it when it lies
outside the checkout; an explicit `[tickets].dir` remains repo-relative. An
HTTP(S) URL still selects the remote store unchanged, while default file
tickets remain under the repository-default `.autobuild/` directory and build
worktrees use the state-home location. The dispatcher passes its normalized selection to
every agent session as `AB_STORE`.

### Repository agent context

Every dispatcher, in checkout or origin mode, keeps one record of the
repository's agent context at the base-branch head in the store. It reads the
tree through the forge (`git` for `local-git`, the Git Data API for GitHub), so
both modes record identical content for the same commit. The record names its
base commit and captures:

- **Skills.** Every skill directory under `.agents/skills/` and
  `.claude/skills/` that holds a `SKILL.md`, with all its files. A skill present
  in both, symlinked or byte-identical, appears once with every install path.
  Repository-local skills without the `ab-` prefix are included; dot-directories
  such as `.ab-pristine` are not.
- **Agent instructions.** Every `AGENTS.md` and `CLAUDE.md`, root and nested,
  each with its directory. In one directory the two collapse into one entry
  when they are the same file or identical.
- **Imports.** Files the instructions import by `@path`, resolved relative to
  the importing file and followed transitively. Each is a separate entry, never
  inlined. A path outside the repository is listed as omitted.

| Repository artifact | Holds | Written |
| --- | --- | --- |
| `agent-context` | The record: gzip JSON, metadata `{ schema, commit, digest, bytes, rawBytes }` | Only when the content digest changes |
| `agent-context-head` | Pointer: last base head handled, input fingerprint, standing diagnostic | When the base head changes |
| `agent-context-cache.<i>` | Blob bytes an interrupted capture already fetched | Only when an invocation deadline cuts a capture short |

Each process reads the base head at most once a minute, always on its first
tick. An unchanged head then costs one small pointer read per fresh process and
no tree, blob, record or event reads. Readers take the latest `agent-context`
revision only.

Two bounds apply, and each has a typed tick-report diagnostic that `ab
dispatch` prints:

- `oversize`: the encoded record exceeds 2.25 MiB.
- `raw-oversize`: the record exceeds 32 MiB uncompressed, which is also every
  reader's decode ceiling, so a published record is always readable.

Both name the bound and the largest contributors. They, and `tree-unlistable`
(the forge cannot list one directory completely), keep the last good revision
and are reported once per base head. `capture-failed` is retried after five
minutes, or as soon as the base head moves, and reported once per distinct
failure; `unavailable` means the forge cannot read trees.

All three kinds are retention-managed like the dispatcher config artifacts: the
newest 200 revisions of each kind survive (`AB_ARTIFACT_RETENTION_MAX_REVISIONS`
overrides the bound). The dispatcher only writes the record. Connected agents
read it through the `context.list` and `context.read` operator tools, the MCP
prompt named for each skill, and the agent-context section of the MCP server
instructions; see [Serving the operator tools over
MCP](#serving-the-operator-tools-over-mcp).

### Several dispatchers on one repository

One repository driven by several dispatchers — for example each engineer
running `ab dispatch` locally — should share one store: connect every
dispatcher to the same service with `ab connect`. Assignee gating
(`[tickets].readyAssignee`, with `createAssignee = "me"` so each person's
tickets and harvest proposals are assigned to them) divides tickets between
dispatchers but not store-owned state. Separate local stores each see only their own builds:

- **Nodes are owned by one store.** A child ticket can target only a node built
  in its own store; elsewhere it stays queued with `target node … is being
  built by another store`.
- **Harvest observations are split.** Each store harvests only its own builds'
  observations.
- **No shared build history.** `ab builds`, status, dashboards and the operator
  API show only the local store's builds.
- **Branch collisions are only partly guarded.** A dispatcher skips any slug
  whose `ab/` or `ab-node/` branch already exists on the remote (when its forge
  supports `remoteBranchExists`) or locally in its checkout (when its workspace
  provider, such as git-worktree, supports `localBranchExists`), but two stores
  that claim the same name before either pushes can still collide. A leaf
  build's first provision never adopts an existing branch: it cuts from the
  base and keeps the old tip under `refs/autobuild/displaced/<branch>/<sha>`.
  A node's branch, which the kernel opens before any provision, is its own.

## Connect a project

From a checkout with an origin remote, run `ab connect https://YOUR_ORIGIN`.
The CLI prints a verification URL and short code and attempts to open a browser.
The code link opens approval directly; if sign-in is needed, it returns there.
Check the full repository identity and code, and approve or deny. For an
unassigned project, choose an eligible organization; a sole option is visibly
selected. Approval requires that destination even for previously registered
unassigned projects. Assigned projects show their organization as read-only;
moving them uses project management. With no eligible organization, approval is
unavailable until a super user creates one. Another device can open the printed
URL, or visit `/connect` and enter the code. Approval uses the instance’s browser
consent endpoint. Requests expire after ten minutes. Denial requires no
organization choice; denial and timeout leave local configuration unchanged.

On approval the service registers the project and issues a project credential.
The CLI keeps it in `$XDG_CONFIG_HOME/autobuild/credentials` (or
`~/.config/autobuild/credentials`), keyed by normalized service and origin,
with directory mode 0700 and file mode 0600. Credentials never belong in the
repository. It adds the non-secret `[store] url` to `autobuild.toml` when
absent; review and commit that change yourself. An existing different URL
must be changed explicitly before connecting. Reconnecting replaces the saved
credential only after approval and revokes the previous credential.

Connected project members can manage write-only project secrets in the web **Settings** tab (also available to super users), or with
`ab secrets list [--json]`, `ab secrets set NAME` and `ab secrets remove NAME`.
Set reads hidden terminal input or redirected stdin; values never appear in
arguments or responses. These sessionless commands use the saved owner
credential and recheck current membership. The current setter owns the value,
which serves every hosted build of that project. Hosted ticks resolve a fresh,
complete encrypted set and override matching deployment variables for that
project only; selected account slots never fall back to deployment variables,
even for an empty snapshot. Local dispatchers keep using their own environment. For projects
with saved secrets, failed configuration, decryption or refresh holds new work;
a ready subset may still repair running policies. A missing selected account
raises a durable repository condition and recovers automatically on the next
tick after its secret is set.
Projects without secrets continue with an empty set without encryption
configuration. Every secret write still requires valid encryption configuration.
List exposes only status, owner, timestamps and a keyed fingerprint. See the
[write-only protocol](references/remote-store-protocol.md#project-secrets-v1).
Sandbox forwarding rules remain separate; saving a secret does not grant
credential forwarding into an operator sandbox.

Register the forge webhook with `ab forge webhook` once the project is
connected. It uses the saved owner credential to fetch the project's webhook
URL and, once per key generation, its signing key. When the forge token can
manage repository webhooks, it creates, verifies or repairs the hook (exact
URL, `application/json`, SSL verification, active, the required events) and
requests a ping. Every hook write sets a known signing key, rotating when none
is in hand. On GitHub, classic `admin:repo_hook`, `write:repo_hook` or `repo`
qualify, as do `public_repo` on a public repository and fine-grained Webhooks
read and write; repository admin is required in every case. Otherwise, or
when a write is refused, it prints the payload URL, content type, events and
the signing key, shown once, for manual setup; later runs name
`ab forge webhook --rotate`, which issues a new key while the previous one
keeps verifying deliveries for 24 hours. A dispatcher on a hosted store then
pings the hook at most once a day: it records
`dispatcher.webhook-ping-reserved` before any forge call, so a fresh process
never pings twice in a day. See the
[webhook protocol](references/remote-store-protocol.md#webhooks-v1).

All worktrees share the main checkout's configuration and the user's saved
credential. A service manager running as that user uses the same HOME and
XDG_CONFIG_HOME, with no AB_STORE or AB_TOKEN exports. A fresh clone with
committed store configuration but no saved credential fails with `ab connect`
guidance; it never silently creates local state. Run connect on each host/user.

`ab connect` without a URL reports service, project, and credential status:
accepted, rejected, missing, or unreachable. `ab disconnect` revokes the saved
credential remotely before removing it locally, keeping the project registered,
its data, and store configuration. A network/server failure retains the local
entry for retry; an already revoked credential can be removed. If saving a new
connection fails, the CLI cancels/revokes it and retains the previous entry.
If remote cleanup cannot be confirmed, check the printed credential id with
the owner's administrative tools before retrying.

Store selection is `--store` > nonblank `AB_STORE` > `[store] url` > the
main checkout's `.autobuild/`. `AB_TOKEN` overrides the exact service/project's
saved credential for CI and other non-interactive hosts. A service override
never borrows another service's credential. Build and harvest sessions keep
their explicit scoped authority.

## Self-hosting the service

Connecting a project to an existing Autobuild service, as above, is the
supported path. Running your own service instance, store-only or with its
hosted dispatcher, is an unsupported, buyer-beware path: it is not fully
production-ready, and its packaging, variables and procedure may change without
notice. The deployment guide installs with the service package at
`node_modules/@defrex/autobuild-hosted-store-service/SELF-HOSTING.md` inside the
deployment folder; before that folder exists, read it at
https://github.com/defrex/autobuild/blob/main/packages/hosted-store-service/SELF-HOSTING.md.
Do not present self-hosting to users as a supported product feature.

## Source-agnostic ticket operations

The sessionless `ab ticket` namespace constructs whichever TicketSource the
repository's `[tickets]` table selects. These forms therefore work unchanged
with the file tracker, Linear, hosted tickets and GitHub issues, without
provider-specific API/MCP calls:

- `ab ticket create <title> --body <file> [--state <state>] [--labels a,b] [--blocked-by id,id] [--issues N[:refs],...] [--priority urgent|high|normal|low] [--assignees a,b] [--json]`
  files a ticket. Without `--state`, the source uses `[tickets].createState` or
  its own default. A named state is passed through unchanged and the selected
  source validates it before creating anything. Blocker ids belong to the same
  source and are also checked before the single create call.
- `ab ticket update <id> [--title <title>] [--body <file>] [--labels a,b] [--issues N[:refs],...] [--priority urgent|high|normal|low] [--assignees a,b] [--json]`
  partially replaces editable fields. At least one editable flag is required;
  `--json` alone is not an update.
- `ab ticket block <id> <blocker-id[,blocker-id...]> [--json]` adds one or more
  blocking relationships.
- `ab ticket unblock <id> <blocker-id[,blocker-id...]> [--json]` removes one or
  more blocking relationships.
- `ab ticket list [--state <state>] [--labels a,b] [--json]` lists tickets. With
  no filters it uses exactly dispatch's configured ready state and source-aware
  default labels. If either filter is present, only explicitly supplied
  criteria apply; every requested label must match.
- `ab ticket search <query> [--state <state>] [--labels a,b] [--limit <n>] [--cursor <cursor>] [--json]`
  finds tickets whose title or body contains every query word,
  case-insensitively, in every state unless `--state` is given; check it for
  duplicates before `create`. `--limit` (default 20, at most 100) sizes a page
  and `--cursor` continues from the previous page's cursor. `--json` emits
  `{tickets, cursor?, diagnostics}`, identical to MCP `tickets.search`. Sources
  without search exit nonzero naming themselves and list nothing. The file,
  hosted, Linear and GitHub sources search; GitHub matches whole words through
  GitHub issue search. The hosted source refuses against a service predating
  search.
- `ab ticket show <id> [--json]` reads one complete ticket. Human output includes
  labeled metadata and the body verbatim, so it can read a stored spec back.
- `ab ticket move <id> (<state> | --role triage|ready|backlog|rejected) [--json]`
  transitions one ticket and reports its post-transition value. `--role`
  resolves the configured native name; an unconfigured backlog or rejected role
  is refused naming its key, never mapped to a same-named state, and a source
  that creates states creates the role state on first use.
- `ab ticket states [--json]` lists every state of the configured source:
  role-holding states in workflow order (triage, create, proposal, backlog,
  ready, claimed, done, rejected), then the rest. Each row has the state name,
  the roles it plays under the current config (or none), its ticket count, and
  its purpose when set. `--json` emits one bare array of
  `{name, roles, tickets, about?}`.
- `ab ticket state create <name> [--about <text>] [--json]` makes a state, for
  example `needs-design`. It is idempotent: an existing state is reported as already
  existing, and `--about` (one line) records or replaces its purpose. A name is
  one to forty lowercase letters, digits, and hyphens starting with a letter,
  and may not match an existing state case-insensitively. There is no rename or
  delete. The file, hosted and github sources support `states` and `state create`
  (github states are `autobuild:<state>` labels, and the purpose is the label
  description); other sources exit nonzero naming the source and the
  unsupported operation.

State names and ids are source-local. For block and unblock, the first id is the
ticket being changed and the comma-separated second operand names its blockers.
Create validates every `--blocked-by` id before filing. The relationship forms
deduplicate their list and validate the target plus every blocker id before
writing any edge; block also rejects a direct self-block. An unknown id fails
the whole invocation without a partial write. Adding an existing relationship
and removing an absent relationship to an existing ticket both succeed as
no-ops, so either command is safe to retry.

Blockers gate a ticket when the dispatcher tries to claim it. Adding a blocker
to a ticket that has already been claimed into a build does not stop that build.
For dependent tickets, follow the
[safe blocker-filing workflow](references/ticket-dependencies.md): determine the
intended final destination, stage outside ready, verify all blocker relationships,
and move to ready last. Direct Linear creates the issue and its blockers
in separate requests; one `create --blocked-by` call is not atomic publication.
GitHub stages a ready-bound create in triage itself and publishes it to ready
after recording every blocker.
Harvest's creation reservations cover Harvest only, not interactive CLI creates.
Dependency order and JSON id extraction are still required, but do not alone
prevent an active dispatcher from claiming a partially created ready ticket.

On create, `--labels` is unioned with `[tickets].createLabels`: the configured
labels are added after the named ones, never replaced. `ab ticket import`
keeps the exported labels and never adds them.
Update is partial: omitted fields remain untouched, including labels, assignee,
and provider metadata. `--labels` is a complete replacement and an explicitly
empty value (`--labels ''`) clears the list. `--issues` records the forge issues
a ticket addresses: `N` (intent `closes`, the default) when the ticket fully
resolves the issue, `N:refs` when it only partly addresses it. Attach the
originating issue whenever a ticket comes from one. A build freezes the links
when it claims the ticket and turns them into PR and commit keywords; see
[issue links in builds](#issue-links-in-builds). On update `--issues` is a
complete replacement and `--issues ''` clears it. A source that cannot store
issue links refuses any write naming them, names itself, and writes nothing.
`--priority` takes `urgent`, `high`, `normal` (the default) or `low`; any
other value is refused before anything is written, and an update without it
leaves the level alone. Harvest files proposals at `normal`.

- **Dispatch.** Ready work is claimed by level, `urgent` first and `low`
  last, each level in source order, and each level goes ahead of lower-level
  builds waiting for a slot. Blockers and every other gate still apply, and
  nothing preempts a running build. Only urgent bypasses open-PR backpressure.
- **Builds.** A build takes its ticket's level.
  `ab priority <slug> urgent|high|normal|low` changes an existing build's
  level without touching its ticket. An optimization attempt ignores its
  ticket's priority and claims at its node's current level.
- **Storage.** File frontmatter `priority = "<level>"` (no key for normal);
  hosted stores all four. Linear maps Urgent, High and Low to the matching
  levels and Medium or No priority to `normal`; writing `normal` sets No
  priority only on an Urgent, High or Low issue. GitHub and plugin sources
  without the capability store one label, `priority:urgent`, `priority:high`
  or `priority:low` (none for normal), matched case-insensitively, highest
  wins. Priority labels show as `priority`, never in `labels`; `--labels`,
  label filters and `readyLabels`/`createLabels` entries naming one are
  refused, and labels replacements keep them.
- **Output.** JSON ticket output always names one of the four levels, and
  list output marks every level other than normal.
`--assignees a,b` names usernames, or `me` for the owner of the source's
credential, on a source that stores assignees (GitHub). On create it replaces
the `[tickets].createAssignee` default and `--assignees ''` files the ticket
unassigned; on update it replaces the whole set, `''` clears it, and omitting
it leaves them alone. A user who can't be assigned, or a write the provider
accepts without the assignees, fails naming the cause. `ab ticket show` prints
assignees and JSON reads carry an `assignees` array; sources that can't store
them (file, hosted, Linear) carry no field and refuse the option, naming
themselves and writing nothing.
Supplied title/body values must be
nonblank. State is intentionally not an update field — `transition()` remains its sole owner —
and every validation or unknown-ticket error occurs before
mutation and names the offending field or id. `--body` always names a file; a
missing file fails before a source write.

Quote multiword Linear states, for example `"In Progress"`; file and github
states are case-insensitive on input and canonical on output. The adapters validate
transitions, so an invalid state fails with the
source's known states. A missing id fails nonzero with an error naming both the
id and configured source.

Human-readable output is the default and must not be parsed for ids. The CRUD
subcommands accept `--json`, which emits one bare JSON value and no prose: a
`Ticket[]` for `list`, and the complete resulting `Ticket` for `create`,
`update`, `block`, `unblock`, `show`, or `move`.

Paged operator ticket listings may use the optional API 1.9 `TicketSource.listPage(criteria, page)` capability; without it, the operator reads the full listing and slices it. Native errors propagate. CLI ticket lists and dispatcher ready scans remain exhaustive through `listReady`/`listAll`. PostgreSQL pages natively, and the remote `HostedTicketSource` forwards pages to it through the service's `list-page` operation, falling back only against a service predating it; file, Linear and GitHub retain fallback. The POST list-ready protocol stays exhaustive. Completion filters (`since`/`until` over `resolvedAt`, `excludeLabels`, order `completed`) reach `listPage` only on sources declaring the API 1.13 `completionPaging`; the hosted source answers them with at most two range scans, each bounded at 5,001 rows, and refuses ranges over 5,000 tickets with `completion-range-too-broad`, while other sources are filtered over the full listing. See the [custom source contract](references/plugin-authoring.md) for types and contract coverage.

### Ticket assets

A ticket asset is a file or folder attached to a ticket: a design export,
reference screenshots, or a sample payload. Hosted tickets store assets in their
ticket service, independently of the build store; file tickets use native portable
assets composed with legacy BuildStore attachments. Sources without native assets
use the BuildStore. Existing service assets need no migration. Old local hosted-ticket
assets are not moved and are not a fallback. Each has a kind and a name.

- `ab ticket attach <id> <kind> <path> [--name <name>] [--json]`
  (`tickets.asset.attach`) stores `<path>`
  (default name: its basename). Attaching the same kind and name again makes a
  new revision; earlier ones stay retrievable. Over the store's size limit
  (25 MiB by default, lower when the instance advertises a request ceiling) it is refused. Attach and
  remove leave a note on the ticket naming the asset.
- `ab ticket show <id>` lists the current assets; with `--json` the ticket
  gains an `assets` array, as does `tickets.get`.
- `ab ticket asset get <id> <kind> <name> <dest> [--rev <n>]`
  (`tickets.asset.get`) downloads the exact bytes of the latest (or given)
  revision; `ab ticket asset rm <id> <kind> <name>` (`tickets.asset.remove`)
  drops it from the current assets.
- The operator tools carry bytes as base64 under the same rules, limits and
  notes; see the [operator API](references/operator-api.md#ticket-assets).
- **Frozen at claim.** A claim pins the current revisions into the build.
  Hosted revisions are copied into immutable snapshots in the build store,
  preserving revision numbers and allowing reads without the ticket service.
  Old pins without snapshots keep reading their original ticket rows. A
  later attach or remove leaves a running build alone; an answer from your operator
  agent or you with `--revise-spec-from-ticket` pins again. `ab build asset get <slug> <kind>
  <name> <dest> [--rev <n>]` downloads what the build froze, also after it ends.
- **Where phases find them.** `ab context` writes each pinned asset to
  `$AB_CONTEXT_DIR/assets/<kind>/<name>/` (a file asset is the single file inside that
  directory) and lists them under `assets` in `$AB_CONTEXT_DIR/context.json` with kind,
  name, revision, layout, size, and path. The key is absent when the build has
  none.

By convention the `design` kind is a visual or reference contract, exported to
static files when the ticket is groomed, so no build converts a link. The spec
cites it by kind and name. See [the lifecycle](#the-lifecycle) for how phases
judge against it.

### Issue links in builds

A ticket's [issue links](#source-agnostic-ticket-operations) reach the forge
through the build that claims it:

- **Frozen at claim.** `build.created` records the links. Later ticket edits
  and spec revisions leave a running build's links alone.
- **Where phases find them.** `ab context` lists them under `issueLinks` in
  `$AB_CONTEXT_DIR/context.json` with each effective `intent` and any
  `downgradeReason`, and the derived `ticket.md` gains an `- issues:` line. The
  key is absent when the build has none. `ab build status` shows an `issues:`
  line, and `--json` carries `issueLinks` and `issueLinksSealed`.
- **Downgrade.** An agent that finds the build only partly resolves a
  `closes` issue runs `ab issue downgrade <N> --reason <text>`. The issue
  becomes `refs` and the reason is recorded. Downgrading a `refs` or unlinked
  issue is refused, and nothing can upgrade a link.
- **Sealed at finalize.** Before the kernel opens the PR it seals the links
  (remote finalize is sealed by its publication request). A downgrade after
  the seal is refused and changes nothing; use `ab escalate` instead.
- **What is written.** On a leaf aimed at the configured base branch, a forge
  that declares issue-closing support (GitHub) ends the PR body with one
  `Closes #N` or `Refs #N` line per link, ascending by issue number, whatever
  the description says. The landed squash commit, including forge auto-merge,
  carries the same paragraph before its trailer block (`Co-authored-by`,
  `Autobuild-Build`). Any closing keyword aimed at a `refs` issue in the PR
  title, body or landing message, including `owner/name#N` and issue URLs for
  the same repository, is rewritten to `refs`, so prose can't close it. Merging
  closes each `closes` issue and leaves each `refs` issue open with a back-link.
- **Through a node.** GitHub closes issues only from the default branch, so a
  leaf aimed at an integration node, and a nested node's PR into its parent,
  end their PR body with one `Refs #N` line per linked issue, whatever its
  intent, so each issue shows the PR without closing; their landed commits
  carry no lines. When a leaf lands, its effective links, downgrades included,
  are recorded on the node; a nested node passes its own links merged with its
  children's union up to its parent the same way. The root node's PR into the default
  branch gets the closing lines for the node's own links and every
  contribution, kept current as children land and refreshed before the kernel
  lands it. Merging the node, by the kernel or a human, closes them. A downgrade by any child
  makes that issue `Refs`; otherwise any child's `closes` makes it `Closes`.
  Child commits keep their own messages and carry no lines.
- **What is not.** `local-git`, the fake forge and other forges without the
  capability record links and downgrades but write no lines; the build still
  succeeds.

## Retrieving build artifacts

`ab artifact download <build> <kind>[@rev] --output <file> [--store <ref>]`
is the read-only binary retrieval form. Operators need no session identity: it
works after a build is terminal, writes exact bytes (creating parent
directories), verifies that the build belongs to this repository, and uses the
standard explicit `--store` > nonblank `AB_STORE` > `[store] url` > repository-local selection.
Inside a phase, a complete ambient tuple permits only the ambient build; a
foreign build or malformed/partial identity is rejected. Use the exact pinned
`@rev` from a PR attachment command.

Repository-scoped streams have their own form:
`ab artifact download stream:<id>[@rev] --output <file> [--store <ref>]`. A
stream id is store-assigned and globally unique, so no build argument is
needed; the command resolves the stream, requires it to be repository-scoped
and owned by this repository, and retrieves the artifact its close finalized
(§7.6) — an open stream has no artifact yet. This form is strictly an operator
read: under any complete ambient build or Harvest identity it fails closed
(§8.2), since repository-scoped targets are never reachable by ambient
own-build or own-harvest authority. Find stream ids in the session rows of
`ab harvest status`.

In a build session, `ab artifact put <kind> <file> --attach` atomically deposits
the exact bytes and designates that revision for the PR. A later designation of
the same kind replaces it; distinct kinds remain distinct attachments. The
ordinary form without `--attach` remains a private BuildStore deposit, and
in-session `put|get` still require ambient phase auth.

## Dispatch dashboard

How a plain `ab dispatch` chooses between the viewer and local execution for a
hosted project — placement discovery, `--takeover`, explicit `--viewer`, and
the fail-closed behavior when placement is unreadable — is described once in
[hosted dispatch and local viewing](references/setup.md#hosted-dispatch-and-local-viewing).

The viewer reads its dashboard from the Store; its one ticket-source read is
the header's triage count, through the source's optional `countStates`.
The `github` source answers it with one fresh GraphQL request, plus one per
further page of 100 `autobuild:` labels, and caches nothing; see its display-only
count notes under `[tickets]`.

Humans may run `ab dispatch --viewer` from a local checkout to watch dispatch
elsewhere without taking a lease or starting any dispatch work. The optional
`--dispatched-by <label>` is descriptive input: every frame shows `viewer` or
`viewer · dispatched by <label>`. Plain/non-TTY output prints the same at startup
and emits state changes; with `--web` a TTY viewer shows the web UI's URL beside
its `viewer` line, and plain/non-TTY output prints only the URL. `--once`
reads one snapshot; `--interval <s>` sets the viewer polling cadence. Startup intake flags and explicit `--repository` are
rejected. With no recorded dispatcher run the viewer says no dispatcher has run
for this project yet; with a run whose effective configuration is not yet
durable it waits.

Viewer uses the dispatch frontend with canonical repository facts for status,
settings, harvest and migrations, bypassing the dispatch presentation event feed
and its checkpoints. That status, like the web dashboard's and the operator
queries', describes the run holding repository authority, or that held it last:
an overlapping run that starts, yields and stops never replaces it. A run
replaces it by recording a tick boundary, or by starting once it has stopped or
before it has ticked. Fresh viewers reuse server reductions; idle refreshes read
zero event rows. Its one ticket-source read is the header's triage count, at
most once per 60 s. It has no child, lease, execution wiring or upgrade-release timer.
All existing shared-store controls remain: merge/hold, build/global pause/resume,
blocked feedback/retry, intake/harvest gates, harvest resume/acknowledgement,
queued discard and confirmed abort. Navigation/session inspection also remain.
No current key requires a local dispatcher. Ctrl-C closes only the viewer.
The operator-agent no-dispatch boundary includes `--viewer` and `--takeover`.


Both dashboards also show the current authoritative dispatcher's unresolved
rollback: failed and restored runtime (version and commit), held failed runtime,
and rollback event timestamp. A matching durable different-target hold clearance
removes the notice. An operator restart hides the previous lineage's notice once
its new lineage commits an operational tick or accepted takeover. A run-started
fact or yielded tick alone cannot hide it; same-lineage generation changes retain
it. Historical rollbacks and other lineages' holds are never fallback notices.

Both dashboards show each accepted unfinished handoff: source and target runtime
version and abbreviated commit, mode, and drain deadline (unknown when unrecorded).
Outstanding predecessor executions in drain mode carry `(draining)` alongside
their lifecycle status. Matching durable settlement clears a build marker;
accepted completion clears its handoff banner. Takeover, an overdue deadline
and an empty outstanding set do not complete a handoff. Multiple unfinished
generations remain visible; cutover does not mark builds draining.

Terminal list headers show `slug → destination +N` with dim distance; work
steps follow immediately. Integration progress retains its bar and child counts.
Web views keep their layout and share the suffix vocabulary.
Integration list rows show children merged out of the
known total, with the remainder split into building and queued. Cancelled
children are excluded. Missing or diagnostic-bearing observations show
`children unknown`; a successful empty enumeration shows `no children yet`.
The five list steps are `spec`, `open`, `collect`, `verify`, and `merge`, with
verification progress or failure and the merge mode in parentheses. Before
a policy decision, label-dependent modes may read `policy pending`. A current
verified node adds `verified`. Only restack conflicts, current verification
failures (file a repair child targeting the node), a node waiting for a runner
slot ahead of ticket claims at its level, and readiness awaiting consent add a list
alert. Consent names `l` and `ab merge <slug>`. Branch,
restack state and conflicting files remain in detail, along with every child's
ticket id, title and live phase (or queued/merged), open-first counts, verification
steps and current outcomes, repair instructions, and the merge rule. Cancelled
children are omitted; historical missing titles or filenames are explicit.
A work build waiting for a slot, one that finished its pipeline and must
re-verify or reconcile or one resuming after an answered escalation, a resumed
pause or an ended ticket wait (`resume`), reads teal `QUEUED` with its request
as the note (`resume`, `urgent reconcile`), shows the same
slot-wait alert on its row, and `ab builds` appends it to the phase. A build
whose only open escalation is its open ticket wait shows amber `WAITING` with
an `on <ids>` note and a yellow (amber on the web)
`waiting on <ids> — <reason>` line, distinct from a red `BLOCKED` question;
`r` / RESUME answers the wait and ends it early.

**Status words.** Every nonterminal build row on both dashboards, `ab builds`
and `ab build status` shows one word from one closed vocabulary. Its color says
whether the build holds a slot: every green word holds one, teal `QUEUED` has
requested one, and every other word holds none. The word says why, and a short
parenthesized note beside it (`merge decision`) says which case. The header's
`active <occupied>/<limit>` counts the green rows.

| Color | Slot | Word | Shown when |
|---|---|---|---|
| green | held | `RUNNING` | a runner is working |
| green | held | `STARTING` | no runner works yet: provisioning a newly claimed build, a relaunch, spec publication, an upgrade drain, a suspended session |
| green | held | `PAUSING` | a pause was requested and the runner is still stopping |
| green | held | `ABORTING` | an abort was requested and the runner is still stopping |
| teal | requested | `QUEUED` | parked work waiting for admission; the note names the request (`resume`, `reconcile`, `verification`, `reopen`, `propose`) and marks urgent, high and low waiters |
| amber | none | `WAITING` | a finished pipeline waiting for a merge decision (`merge decision`) or on hold (`on hold`), an entered ticket wait (`on <ids>`), or a `revise-spec` answer waiting for its revision (`spec revision`) |
| amber | none | `MERGING` | a finished pipeline with merge consent, waiting for merge gates or the forge, or a merged PR whose completion is pending (`merged`) |
| amber | none | `PAUSED` | an acknowledged pause |
| amber | none | `COLLECTING` | an integration build collecting child work |
| red | none | `BLOCKED` | an open escalation other than a ticket wait's own, or a failed node verification waiting for a repair child; the note `done` marks a completed build whose open escalation awaits acknowledgement |
| dim | none | `CLEANING` | abort cleanup |

`BLOCKED` outranks `PAUSED`. Only a build holding a slot shows `PAUSING` or
`ABORTING`; a build without one keeps its word until the pause or abort is
acknowledged. A resumed pause reads `QUEUED` with a `resume` note until it is
admitted again. The reducer's lifecycle statuses (`queued`, `running`, `collecting`, …)
are not display words: a newly claimed `queued` build reads `STARTING`, and a
settled `running` build reads `WAITING` or `MERGING`. The Harvest row is never
green: `HARVESTING` (teal) while it works, `PAUSED` or `SUSPENDED` (amber)
while stopped, `ESCALATED` or `FAILED` (red) when it needs a human.


On a TTY, execution-mode `ab dispatch` renders one fixed interactive frame that fills the
terminal's height. Its header stays on the top row, the legend or prompt panel
is pinned to the bottom rows, and the build list fills the space between and
scrolls within it, following the selection; after a resize the legend moves to
the new bottom. On exit, the final frame is copied
to the normal screen and remains in scrollback. Its always-present two-line
process-global header has a selectable `Autobuild` summary with the repository
basename followed by the compact counters
`triage <count> | queue <depth> | active <current>/<limit>`, the same three
main counts the web operator app shows. `triage` is the number of tickets in
the configured triage state (`[tickets].triageState`, or the source's default).
The dispatcher samples it at most once per 60 s, outside dispatcher ticks,
only for an interactive dashboard, through one bounded state-count read
(`countStates`), never a ticket listing; it reads no events, and each tick
publishes the last good sample. It shows `–`
when the source has no bounded state counts (Linear) or no sample has succeeded
yet; a failed read keeps the last value, appends nothing, and never fails the
tick. The interactive frontend of a local dispatch takes it from the
dispatcher's published status and never reads the ticket source. A viewer
(`ab dispatch --viewer`, or the default placement for hosted dispatch) reads
the configured source's bounded state count itself, at most once per 60 s
while it runs. It keeps its last good value through failed reads and through
headless ticks that publish no count, and shows `–` until its first read
succeeds or when the source has no state counts (Linear). `queue` is the
ready-ticket queue depth measured by the latest completed ticket scan,
whichever dispatcher run recorded it (0 before any scan), so an overlapping
run that starts and yields cannot displace it. `active` is occupied capacity (builds holding a
slot; paused and waiting builds, and blocked ones with nothing still working
on them, hold none) against root `capacity`.
Each build's `slot` in `ab builds`, `ab build status` and the dashboard rows,
and `capacity.slots` in `ab repository status`, report the per-build state
behind that count: held, requested (with its request) or none; a missing value
is unknown, never none. Observation pressure is not a header counter: the
Harvest row shows a run's observations, and `ab harvest status` reports
Harvest state.
The execution-mode frontend checkpoints only the latest run start and the sampled
lease holder's start; dashboard facts render from the canonical reduced
repository value. Identity history stays partial and missing holders use a
bounded per-run lookup. Without a usable checkpoint, startup and recovery seed
from the canonical reduced repository value, never the journal. Unchanged written/refused checkpoints are not uploaded
again. Dirty saves run at most once per 30 seconds; transient failures retry
without new events after 30, 60, 120, 240, then 300 seconds (capped). Teardown
forces only dirty state. An equal-cursor refusal leaves correlation recoverable
by bounded lookup on restart; a later advancing checkpoint persists it.
Non-interactive execution-mode dispatch performs no frontend-only sampling, and the separate
drift trigger is not displayed. An indented controls line follows for
`intake ON`/`intake OFF` and `harvest ON`/`harvest OFF`, plus a conditional yellow `repository PAUSED` segment while
the durable repository-wide hold is set. The controls start in the title
column. From the top of the frame through the body, the two-column marker lane
stays empty except for the selected row's `> ` marker. These controls and the
pause segment are durable repository projections and converge across
dispatchers on the existing poll; harvest specifically reflects its
acknowledged gate, not pending intent. Routine tick
counts, dependency diagnostics, parked-build notices, harvest outcomes, and
action confirmations are suppressed in the interactive frame. The latest true
warning or error instead appears on a conditional row below the header, aligned
to the title; when none exists, that row consumes no space. A blank line
separates the global section from the first body row, and another separates the
body from the legend or feedback controls. When the list overflows, it shows
whole builds with `N more above` and `and N more below` notices, each separated
from the builds by one blank line. The duplicate startup banner is
suppressed; `--plain` and non-TTY output remain line-oriented and unchanged. A
satisfied verify skip carries the literal `skipped` qualifier, so it remains
distinct from a pass without color. Every nonterminal build has a row,
including `queued` builds that have not attached a runner. A done build with an
open escalation (a post-landing integration audit, or an escalation raised
during abort cleanup) also has a row, red `BLOCKED` with the note
`done` and its question, holding no slot, until `ab answer` acknowledges it. A newly claimed
build holds its slot from the claim, so its row shows its ticket, slug, green
`STARTING` status, and either the pending dispatch boundary or the latest
durable `dispatch.failed` stage, attempt, and error.
While the repository hold is set, only these queued rows gain a yellow `(held)`
modifier beside `STARTING`; intake being off without that hold shows neither
`repository PAUSED` nor `(held)`.

A build row previews each unresolved blocker and setup error as at most three
rendered rows, preserving authored newlines and one blank row between
paragraphs. Longer messages add the withheld-row count and name `Enter details`;
that existing detail view shows the setup error and every blocker in full.
Up/Down scrolls detail content, Left/Right selects a session, and Enter opens the
selected transcript. Harvest failure detail and each process warning use the
same three-row cap and count but advertise no unavailable expansion action.
These are display-only transformations: stored event and status text is
unchanged.

When the selected session carries a stream, Enter instead opens a read-only
session view, whether that session is still open or has already ended. For an
open session the view follows the stream live: the turn's prompt, the agent's
reasoning and answer text, each tool call with a one-line input summary, tool
output capped at eight rows (longer output names the withheld-row count), and
step separators appear as they land, within one dashboard poll interval, while
the view tracks the tail. For an ended session the view renders the session's
finalized content, including error and truncation markers where the runner
emitted them, and a final `Stream closed` line names the outcome. Up/Down
scrolls; scrolling up from the bottom pauses tail-following — the legend says
`paused` — and scrolling back to the bottom resumes it. The view is strictly
read-only: no key inside it answers, pauses, resumes, or aborts anything, the
abort confirmation cannot be opened from it, and its legend offers only
Up/Down, Esc, and quit. Escape returns to build detail with the same session
selected. Sessions without a stream keep the existing messages: the
open-session unavailable note, the reclaimed note, the no-deposit note, and the
existing transcript rendering.

Up/Down moves without wrapping through global first, optional `Harvest` second,
then slug-sorted builds. Stable discriminated identity preserves selection
through repaint, re-sort, and row appearance/disappearance. The legend is
contextual: every row offers navigation and quit; global offers `h harvest`,
`i intake`, `p pause all`, and `r resume all`; `Harvest` offers `p resume`
for ordinary failure or `p acknowledge` for exhaustion/escalation only when
available. Selected builds offer `l merge` and `o hold`, subject to command
eligibility, plus the state-specific `p pause`, `p cancel pause`, or `r resume`
action; queued builds offer `d discard`. Merge requires readiness; hold may be
recorded before readiness. There is no repository merge toggle.

A running build that holds its slot reads `PAUSING` after `p` appends its pause
request and before the live session stops and the kernel records its
suspension; a build without a slot, such as one waiting for its merge
decision, keeps its word until the acknowledgement. Pause interrupts
live agent work immediately; resume continues where it stopped when supported,
while remote or unsupported sessions rerun fresh with a recorded fallback reason.
Without a live agent, acknowledgement still waits for a safe boundary. During
that window `p` appends
the opposing resume request, cancels the stale pause, and the build
reads its previous word again. The cancelling resume holds back nothing, including merge
readiness and janitor retry backoff. An acknowledged paused build offers only `r resume` and reads
`QUEUED` with a `resume` note until it is admitted to a slot again; there is no gesture to
cancel a pending resume. Blocked takes visual precedence, including when the
build is also operator-paused, and `r` opens the existing feedback field. Keys
that are not offered for the current build state are no-ops and append no
control event.

Global-row `p` is the repository-wide version — the same walk `ab pause --all`
runs sessionless: it durably holds every queued build, turns intake off, and
appends `build.pause-requested` to every running build, so the repository
comes to rest before a machine, terminal, or dispatcher restart. The hold is the `dispatcher.pause-set` repository fact, written before
the intake fact; while it is set no dispatcher tick attaches a runner to a
queued build, whether through interrupted-dispatch recovery, startup resume, or
the lease sweep. The per-build walk skips a build whose pause is already
pending — the bulk control never cancels a pending pause, unlike build-row
`p` — and skips queued, paused, resume-pending, and blocked builds without
error; queued builds are covered by the hold
instead. Global-row `r` reverses all of it: the hold released,
`build.resume-requested` on every paused build (including builds paused by
hand beforehand), and intake back on. A released queued build becomes
launchable again on the next ordinary tick, with no further operator action. `r`
does not touch blocked builds, whose blockers still need the per-build `r`
feedback field. Both report the affected build count, the hold, and the new
intake value on the notice row. One carve-out remains: the harvest gate is
independent, so a harvest session can still start after a bulk pause (`h` stops
it). The janitor is likewise ungated, so an abort or discard on a held build is
still settled. Build work in this repository is otherwise genuinely at rest.

`--intake` and `--no-intake` are mutually exclusive durable repository setters.
Omitting both reuses stored state, falling back to ON only when no intake fact
exists. Global-row `i` re-reads current state and appends the opposite value.
Intake off skips only new ticket claims while janitor, stale-runner, harvest,
and in-flight work continue — it deliberately does **not** set the repository
hold, so a build the repository has already accepted still starts and finishes.
Every dispatcher samples the current value on each tick, so a change in one
process gates all dispatchers for that repository. Intake is not the only way
to claim a ticket: `ab start <ticket-id>` asks the running dispatcher to claim
one named ticket whether or not intake is on (see the controls table below).

The repository hold has no launch flag and no setter of its own: `p` and `r` on
the dashboard's global row and the `ab pause --all` / `ab resume --all` walk
they share are the only ways to set or clear it, and each of those moves intake
with it. Each dispatcher frame reads the hold from the repository journal
itself, so an already-paused repository shows `repository PAUSED` and `(held)`
on its first paint; clearing the hold removes both on the next poll. The hold
survives a restart and is not defeated by re-running `ab dispatch`.

`[[merge]]` rules in `autobuild.toml` determine merge policy. The
dispatcher records an immutable decision when each candidate becomes ready.
No rules means leaf auto / node consent. There is no claim-time default
seeding or fan-out over existing builds. `ab merge <slug>` supplies consent to
that merge and frozen destination; it survives replacement heads until hold
or completion, except that consent given under a rule with `paths` or `within`
predicates is revoked (`landing.consent-revoked`) when a reconcile's own edits,
or a leaf restack's generated-file regeneration, touch a file those predicates match. `--head <sha>` refuses with `head-mismatch`, recording nothing,
unless `<sha>` is the current candidate head. `ab hold <slug>` suppresses policy and withdraws consent;
`--reason <text>` (1–2000 characters after trimming) records why, and status, merges, builds and
both dashboards show it until a later hold or merge replaces it.
`ab reopen <slug>` also revokes consent (a hold stays): it sends a finished,
unmerged leaf back to implement with feedback, or to plan with a revised spec,
on its existing branch and PR. The old `--auto-merge` / `--no-auto-merge` flags and `ab auto-merge` command
are retired and return actionable errors; use merge rules and hold/merge.

Global-row `h` re-reads the repository journal and appends the existing human
pause/resume request. The newest pending command determines the next target, so
rapid presses issue opposing requests; the token changes only after the kernel's
`harvest.paused`/`harvest.resumed` acknowledgement.

`Harvest` uses the same marker, right-aligned status column, and status colors
as builds; its internal run id is not shown. One row selects the oldest
unresolved ordinary failure, exhaustion, or escalation attention before the
oldest open run, so later running/completed work cannot hide it. Completed runs,
an idle paused repository, acknowledged recovery exhaustion, and dismissed
escalation have no row. A working run reads teal `HARVESTING`; a harvest run
never holds a slot, so it is never green. A paused open run freezes and reads
amber `PAUSED`, and a suspended one `SUSPENDED`. Escalation reads red
`ESCALATED`. Ordinary
failure reads red `FAILED`, marks the stopped step, shows automatic progress,
and offers `p resume`. Exhaustion remains red, says `recovery exhausted — human
attention required`, shows stopped step/pending count, and offers `p
acknowledge`; escalation also offers `p acknowledge`. A request awaiting
acknowledgement has no duplicate action. Row `p` never pauses the gate. When the
gate is off it writes nothing and directs you to global `h`; the
eventual shared human acknowledgement reopens every ordinary parked run and
settles every exhaustion barrier. Exhaustion and escalation remain terminal.
Escalation's row is dismissed only by a post-terminal human resume request
followed by its later kernel acknowledgement, never by the request alone.

Every build row renders a `merge <state>` token. Cyan requested means
authorized but not yet applied natively; green enabled means the native request
is armed; yellow cancelling means cancellation is in flight; dim off means no
authorization. Cyan `merge polling` means GitHub GraphQL is unavailable to the
dispatcher, so Autobuild lands the gated PR itself when GitHub reports it clear
to merge, which needs a running dispatcher. Yellow `merge awaits a human merge`
means the landing settled and makes no further attempts: the base requires a
merge queue, or GitHub refused the guarded merge (its message is shown), and a
person merges the PR on GitHub. A recorded consent decision waiting for an operator reads
`merge awaiting consent`; an explicit hold reads `merge held`.
There is no red comparison with a repository default. Row and detail merge
explanations distinguish a pending policy decision, consent, and hold, and name
`ab merge <slug>` / `ab hold <slug>` where appropriate.
Merge conflicts recover automatically: the gate defers, the pipeline re-enters
reconcile, and verify re-runs before consent is re-examined — the reconcile
step on the build row is the only indication, and uncomputed mergeability
resolves the same way on a later poll. The auto-merge gate records a durable
observation only for a deferral a person must fix (disabled repository
auto-merge, a dirty local checkout, a missing Git identity, an unproven gate
state, a plan limitation) — never for a conflict the pipeline resolves itself.
A recorded deferral stops being shown once the PR merges or closes, or once a
reconcile or re-finalize supersedes it, until the gate re-examines consent.

### Durable build controls: CLI and dashboard

The CLI and dashboard are two surfaces over the same store-backed control
operations. Use the CLI from a non-TTY, a script, or an assistant; use the
keys while watching the interactive dashboard. Both append human-authored facts
to the build's event log and apply the same write-time checks.

| Intent | CLI | Dashboard | Durable event(s) |
|---|---|---|---|
| Discard interrupted dispatch | — | Select a queued build and press `d`. | `build.discard-requested` |
| Pause | `ab pause <slug> [--store <ref>]` | Select a running build and press `p`; press `p` again while its pause is pending to cancel it. | `build.pause-requested`; cancellation reuses `build.resume-requested` |
| Resume | `ab resume <slug> [--store <ref>]` | Select a paused build and press `r`. | `build.resume-requested` |
| Pause all | `ab pause --all [--store <ref>] [--json]` | Select the global row and press `p`. | `dispatcher.pause-set` (first), `dispatcher.intake-set`, then one `build.pause-requested` per running build |
| Resume all | `ab resume --all [--store <ref>] [--json]` | Select the global row and press `r`. | `dispatcher.pause-set` (first), `dispatcher.intake-set`, then one `build.resume-requested` per paused build |
| Consent to merge | `ab merge <slug> [--head <sha>] [--store <ref>]` | Select a ready build and press `l`. | `build.land-requested`, then `landing.command-acknowledged` |
| Restack node | `ab restack <node> [--store <ref>]` | CLI/tool request; normal safety gates apply. | `node.restack-requested`, then `node.restack-satisfied` |
| Show or revise an objective | `ab objective <node> [--threshold n] [--epsilon n\|n%] [--max-attempts n] [--max-hours n] [--plateau n] [--stop-mode abort\|drain] [--concurrency n] [--json] [--store <ref>]` | CLI/tool request (`optimization.revise`); without flags it only shows the effective objective and progress. Running attempts are unaffected; revised stop rules apply on the next tick. | `optimization.objective-revised` |
| Stop an optimization node | `ab objective <node> --stop [--drain\|--abort] [--json] [--store <ref>]` | CLI/tool request (`optimization.stop`). Without a flag the objective's stop mode applies (abort by default). Final, and not merge consent. | `optimization.stopped`; dispatcher `build.abort-requested` per aborted attempt, then `attempt.settled` |
| Settle an unmeasured merge | `ab objective <node> --settle-unmeasured <proposal\|build> --policy release-unmeasured [--note <text>] [--json] [--store <ref>]` | CLI/tool request (`optimization.settle-unmeasured`). Only for an attempt listed as an unmeasured merge; releases its slot once, never as accepted. | `attempt.settled {outcome: merged-unmeasured}` |
| Hold merge | `ab hold <slug> [--reason <text>] [--store <ref>]` | Select a build and press `o`, including before readiness. | `build.hold-requested` (optional `reason`), then `landing.command-acknowledged` after native cancellation |
| Set build priority | `ab priority <slug> urgent\|high\|normal\|low [--store <ref>]` | CLI/tool request (`builds.control` action `priority`); changes only the build's slot-admission level, never its ticket, and never preempts running work. On an optimization node it also sets the level its attempts claim at afterwards. `ab start`'s `manual` tier is admission-only, never a build level. | `build.priority-set` |
| Answer blockers with guidance | `ab answer <slug> <text> [--store <ref>]` | Select a blocked build, press `r`, enter text, then Enter. | One `escalation.answered` with `resolution: guidance` per applicable blocker. |
| Retry blockers without guidance | `ab answer <slug> [--store <ref>]` | Open the same `r` field and press Enter empty or whitespace-only. | One `escalation.answered` with `resolution: retry` per applicable blocker. |
| Dismiss cited finding chains | `ab answer <slug> --dismiss [--store <ref>]` | CLI only; build detail names the command. | One `escalation.answered` with `resolution: dismiss-finding` per blocker that cites a real review finding. |
| Accept a rewritten target | `ab answer <slug> --accept-target [--store <ref>]` | CLI or MCP `builds.answer` with `resolution: accept-target`; answers only a leaf's `policy/target-rewritten` escalation, which other answer forms skip. | One `escalation.answered` with `resolution: accept-target`, then kernel `target.rewrite-recovered {recovery: accepted}` and a restack onto the current target |
| Revise spec from a file | `ab answer <slug> --revise-spec <file> [--store <ref>]` | CLI only; build detail names the command. | For leaves, human `escalation.answered` then kernel `spec.revised`; eligible nodes publish `spec.revised` with operator provenance. |
| Re-import revised ticket spec | `ab answer <slug> --revise-spec-from-ticket [--store <ref>]` | CLI only; build detail names the command. | The same leaf answer or direct node `spec.revised` protocol. |
| Reopen a finished leaf | `ab reopen <slug> [--feedback <text>] [--revise-spec <file> \| --revise-spec-from-ticket] [--store <ref>]` | CLI/tool request (`builds.reopen`); only for a leaf waiting for its merge decision. Feedback alone returns to implement; a spec revision restarts from plan; the PR and branch are kept. | `build.reopened`; with a spec, kernel `spec.revised` with operator provenance |
| Start one ticket | `ab start <ticket-id> [--priority manual\|urgent\|high\|normal\|low] [--cancel] [--json] [--store <ref>]` | CLI/tool request (`tickets.start`, optional `priority`); works while intake is off or open-PR backpressure is engaged, takes a free slot in its priority's admission tier, and claims no other ticket. | `ticket.start-requested {priority, level?}` (or `ticket.start-cancelled`), then one dispatcher `ticket.start-settled` with its outcome and tier |
| Abort | `ab abort <slug> [--to triage\|ready] [--reason <text>] [--store <ref>]` | Select any non-terminal build and press `a`, then Enter to confirm (Escape cancels); the dashboard aborts to triage. | `build.abort-requested`, then repository `ticket.handed-back` after cleanup moves the ticket (an optimization attempt instead settles `aborted` and its ticket moves to the rejected role) |

`ab start <ticket-id>` is for working one ticket while intake stays off — a
single fix, or draining a backlog one ticket at a time. The id resolves through
the configured source (an unknown ticket is refused, and GitHub `#123` and `123`
are the same ticket); a repeat with the same priority while the request is
pending is a no-op, and one with another priority updates the pending request.
On its next tick with a free slot in the request's tier, the running
dispatcher — local or hosted — claims that ticket and nothing else, through
every ordinary gate: it must be in
the configured ready state, meet the spec standard (a nonconforming body is
bounced to triage as usual), have no unresolved `blockedBy` dependency and no
active build. Dispatch labels and the ready assignee are not applied, because
the ticket is named. Capacity and the repository pause are respected; the
request waits for a free slot and never preempts a build, and there is no
force. Each request settles exactly once with a dispatcher `ticket.start-settled`
(default `ab watch` attention): `started` names the build; `already-building`,
`blocked`, `invalid`, `missing`, `not-ready`, `terminal` and `claim-refused`
say why it could not start. While pending, the request is listed by
`ab repository status` with its priority; `ab start --cancel <ticket-id>`
withdraws it.

`--priority` picks the request's slot-admission tier. `manual`, the default, goes
ahead of every waiting build and ticket claim, urgent ones included. A level
tier, `urgent`, `high`, `normal` or `low`, waits for waiting work at that level
or above (nodes and finished or waiting builds that must run again) and for
every higher level's claims, then goes ahead of that level's ready tickets and
all lower-level work. A pending request reserves its slot ahead of the tiers it
outranks until it settles or is cancelled. Every tier bypasses intake off and
open-PR backpressure for the named ticket only, and none preempts a running
build. The claimed build takes the request's level, or its ticket's level for
a `manual` request; `manual` is never a build level.

The two `--all` forms and the global-row keys are one walk behind two surfaces.
The repository pause is written first and intake second, both absolutely —
setters, not toggles, so the values the command names are the values the
repository holds afterwards — and each per-build request is a compare-and-set
against a freshly reduced log, so a rerun adds no second pending pause and
never cancels one already in flight. Pause first is what makes every surviving
prefix of a failed walk at least as quiesced as asked: once it is recorded, no queued
build is launchable, whatever else fails after it. Output names every build that
received a request, the hold, and the intake value written; `--json` emits that
same summary for a script. A walk that fails partway exits nonzero and reports
which of the two repository facts landed, which builds were requested, which one
failed, and which were never attempted. Neither form starts a dispatcher, so
reaching for one to quiesce the repository does not launch the work it is trying
to park.

Discard is dashboard-only and queued-only. After any launching execution has
released its process-tree lease, the dispatcher releases a partial workspace,
returns the ticket to `[tickets].readyState`, reports one `ticket.handed-back`
(cause `discard`), and completes the old build as `discarded`; a later tick may
claim the ticket into a fresh build. This is not abort: abort hands the ticket
back to Triage unless it asks for ready.

Abort accepts queued, running, paused, or blocked builds. A live turn receives a
cancellation signal and the runner acknowledges the request. Its execution
supervisor signals the local runner leader and waits for it to finish persistence
and exit, then reaps remaining descendants with bounded TERM-then-KILL cleanup.
Only then does it release the lease. Graceful dispatcher shutdown likewise waits
for runner suspension without a wall-clock force-exit deadline. A queued, paused
or blocked build with no live execution is acknowledged by the dispatcher
directly, without provisioning a workspace or starting a runner. Acknowledging
the abort (`build.aborted`) closes every escalation then open, unanswered, so
nothing needs acknowledging afterwards unless cleanup or a later audit raises a
new one.
The dispatcher defers cleanup while that lease is live, then performs the
checkpointed, retry-safe cleanup: close an open unmerged PR, release the workspace,
delete the exact remote and local build branches, preserve existing ticket labels
while adding `autobuild:aborted`, hand the ticket back, and post an abort notice
before completing as `abandoned`. Releasing the workspace tries to preserve
unpublished commits; when it cannot, it records them as lost
(`workspace.commits-lost`) instead of stalling. The ticket moves once, straight to its
destination: configured Triage by default, or `[tickets].readyState` with
`ab abort --to ready` (or the registry's `to: "ready"`), with its `blockedBy`
list unchanged, so a build waiting on other work gives up its slot and
redispatches once its blockers merge. A ticket that no longer conforms to the
spec standard falls back to Triage; the notice says so and lists what is
missing. `--reason` is recorded on the request and quoted in the notice. A
repeated identical abort is a no-op; a different destination or reason is
refused. After the move is checkpointed the dispatcher appends one repository
`ticket.handed-back` event carrying the ticket, build, `cause: abort`,
destination `state` and `role`, `requested` when it fell back, `missing`, and
`reason`; no later dispatcher write for that hand-back touches the ticket, so
an operator may move it as soon as the event arrives. Act on that event, not on
`build.aborted` or the build leaving `ab builds`: cleanup is asynchronous. Every
other non-completion hand-back reports the same event once after its move —
spec-gate bounces (`spec-bounce`, with `missing`), preparation recovery
returning a confirmed claim to Ready (`preparation-failed`; never for a
preparation the work deadline cut or deferred, which is carried), closed-unmerged
PRs (`pr-closed`) and discards (`discard`). Missing
Forge cleanup capabilities or provider outages leave cleanup pending with an
actionable diagnostic for the next tick.

On the dashboard, `r` on a blocked build replaces the bottom legend with a
multi-line composer panel: the build being resumed, a note that guidance is
optional, the build's unresolved blocker questions, the field itself, and its
key bindings. All printable keys edit the field instead of triggering dashboard
actions. `Enter` submits (an empty field resumes without guidance), `Ctrl-J`
inserts a line break — as does `Shift+Enter` in terminals that report it
distinctly — `Backspace` deletes at the caret, `Left`/`Right`/`Up`/`Down` and
`Home`/`End` move the caret rather than the dashboard's row selection, and
`Escape` cancels without writing. Line breaks survive submission, so the
guidance the agent receives keeps the line structure as typed. Pasting
multi-line text inserts all of it in one step in terminals that support
bracketed paste; where they do not, a paste still submits at its first line
break.

`ab answer` answers every escalation that is open when the command runs,
regardless of `agent`, `stall`, or `policy` source. Its text is joined, trimmed,
and delivered as authoritative guidance. With no text (or only whitespace), it
requests a bare retry and supplies no agent guidance, except for a ticket wait
and a `dirty-worktree` escalation (below). Verify has two explicit
answer routes: guidance answering an agent verifier's own `ab escalate` returns
to that same `verify:<step>` on `verify.started.feedback` and materializes as
`$AB_CONTEXT_DIR/guidance.json`; the cited start carries it durably across any pre-launch
recovery, and the matching `session.started` consumes it once after launch.
Guidance answering the policy escalation after exhausted failed verify reports
instead goes to `implement` and outranks the pending report. A bare retry on either path carries
no guidance. The dashboard captures the blocker ids when its field opens, then
answers only those still open at submission; Escape cancels without writing. If
the build is also paused, both surfaces append all answers first and
`build.resume-requested` last. A plain
`ab resume` does not answer blockers; use `ab answer` for a blocked build.

An answer is not only recorded — it is delivered to the agent that can act on
it. An escalation from `plan` or `plan-review` feeds the next `plan` round.
An escalation from `implement` or `code-review` feeds the next `implement`
round. An agent verifier's own escalation feeds the next run of that same
`verify:<step>`. When a failed verify report exhausts policy, guidance answering
that policy escalation instead feeds the next `implement` round and takes
precedence over the failed report. When several answers are waiting for one
engine-routed destination (`plan`, `code`, or the same exact verifier), only the
newest is eligible: it durably supersedes older answers, which do not resurface
after the winner is delivered. Destinations remain independent, and a new
answer recorded after an earlier delivery is eligible for the next appropriate
run. `finalize` and `reconcile` receive their own answers on their next attempt.
An answer to a ticket wait's escalation, with any resolution, ends the wait
early; the dispatcher ends it on its own once every waited ticket completes,
or raises a `wait-unresolvable` escalation, whose answer routes the same way,
when one is rejected or deleted. Either way the phase that declared it resumes at the same round or attempt once it
holds a slot, on a checkout restacked onto the target's current head when the
target moved; a reviewer's wait resumes that review round and never feeds the
next producer. A verify or finalize wait whose target moved and replayed
cleanly instead re-verifies from the first step at a new attempt, because the
old base's results no longer count. Its `$AB_CONTEXT_DIR/guidance.json` carries a `wait` block
(`id`, `tickets`, `reason`, `outcome` `ended` or `refused`, `cause`,
`message`), even after a bare retry or a `wait.ended`, which leave a one-line
summary as the answer. A verifier re-run at a new attempt still receives the
answer as guidance, without the `wait` block. A refused wait writes the same file with the refusal.
In each of these routed cases, `ab context`
writes the answer to `$AB_CONTEXT_DIR/guidance.json` in the build's workspace, and the
receiving skill treats it as authoritative feedback for that round or attempt.
A producer round has one immediate feedback kind: on a guidance round,
`$AB_CONTEXT_DIR/guidance.json` takes precedence over findings or the legacy
single-report feedback. A referenced `verifyStageFailure` receipt remains
available alongside guidance, with every failed report and cancelled/not-run
member; it is not erased by feedback precedence. Except for a ticket wait and a
`dirty-worktree` escalation, a
bare retry writes no `$AB_CONTEXT_DIR/guidance.json` and displaces nothing: the resumed round still gets whatever
the loop was already routing, such as the last review round's findings. A bare
retry of a `dirty-worktree` escalation routes the next `implement` round the
dirty-file question, its paths, any set-aside artifact's recovery instructions
and a one-line retry summary as `$AB_CONTEXT_DIR/guidance.json`, exactly as
guidance would.

`--dismiss` is per escalation. It answers only blockers that cite at least one
real plan-review or code-review finding; blockers with no such citation remain
open. A dismissed finding id means a human retired that disagreement. The next
reviewer receives `$AB_CONTEXT_DIR/dismissed-findings.json`, must not re-raise the finding,
and must use a fresh id without `persists` if a genuinely different problem
touches the same code. Dismissal settles a chain, not a file or the reviewer's
ability to report new problems.

Leaf spec revision requires an open escalation. `--revise-spec` reads a conforming
replacement from a file; `--revise-spec-from-ticket` re-imports the build's
recorded ticket after an operator amends it. The human `escalation.answered`
fact names the exact deposited revision it authorizes, then kernel
`spec.revised` publishes it. If interrupted between those facts, a retry
completes the recorded body and does not use a newly supplied one. A
non-conforming body records nothing. The leaf restarts from `plan` on the new
revision and keeps any open PR. A build's spec can therefore change under it:
phase runs after the revision read the new revision, while historical runs
remain readable at the revision they actually saw.

If a leaf spec revision arrives during an unfinished reconcile, the same reconcile attempt resumes under the revised spec on its retained frozen target. Its replay and committed contribution remain owned by reconcile. Confirmed publication must settle before the fresh plan loop opens; prior approvals and verification remain invalidated.

Operators may explicitly revise an opened idle collecting node or a node blocked on failed
integration verification without an escalation. Use
`ab answer <node> --revise-spec replacement.md` or, after amending its ticket,
`ab answer <node> --revise-spec-from-ticket`. Ticket edits alone do not revise
the build. Both forms enforce the same spec standard as leaf revisions.
Each kernel `spec.revised` records the exact artifact and operator identity
(with optional transport provenance); earlier revisions remain readable.
Ticket-origin revisions re-pin assets; supplied bodies preserve asset pins.
The node recollects and verifies the new revision, including on the same head
and parent after a failed cycle. Earlier cycles remain historical evidence
and cannot block or authorize merge under the replacement. Children keep
their specs, claims and targets; contributions are not restarted.
Active verification/reconcile or writer work, restack/reparent work, pause,
pending controls, merge intent and ended PRs refuse the no-escalation path.
A concurrent state change refuses publication with a retry explanation;
uncited artifacts are inert. Leaves still require an open escalation and
restart from `plan` after any unfinished reconcile resumes under the revised
spec and its publication is confirmed. A settled, unmerged leaf awaiting merge
revises without an escalation through `ab reopen`.
A revision of an optimization node may change its `autobuild-objective` block
but cannot remove it, and a revision of a plain node or a leaf cannot add one;
both refusals record nothing.

Every command requires an applicable target in this repository. Pause and
resume require an active build; abort and hold also accept queued builds.
Merge requires a ready candidate and cannot bypass verification or merge gates;
a merge that is not ready is refused with code `merge-not-ready` (or
`node-incomplete` for an incomplete node) and a reason. A refusal records no
merge consent and no landing; a node's live completeness check may still save
an `integration.observed` diagnostic before it refuses. `ab answer` requires an open escalation except for eligible node spec revisions. On a done
build with an open escalation, such as a post-landing integration audit, guidance or a bare
answer only acknowledges it: status stays done, nothing resumes, and every other answer form is
refused. A stale, missing, aborted, or otherwise inapplicable target, or a done build with nothing
open, is an error and gets no new event. Attribution uses `USER`, then `USERNAME`, then the
same stable fallback on both surfaces. These commands run sessionless and
accept `--store <ref>` with the usual explicit flag > `AB_STORE` > `[store] url` > repository
local precedence. If nonblank `AB_SESSION` and matching `AB_BUILD` identify the
caller's own phase build, the command refuses it; a phase cannot pause, resume,
hold, merge, answer, or abort itself. `ab pause --all` and `ab resume --all`
accept `--store` on the same precedence and are refused for the same reason
whenever `AB_SESSION` and `AB_BUILD` are both nonblank — the caller's own build
is inside the walk.

These commands request normal kernel work; they do not wake a runner, operate
the forge, or bypass the lease sweep. Resume is therefore an attempt, not a
guarantee: if the condition still fails, a phase may raise a new escalation and
block again. Every open phase and policy escalation, including all setup causes,
survives `ab dispatch` and `ab dispatch --once` startup until your operator agent or you
answer it. A janitor escalation is the exception: ordinary janitor retries continue
across startup, a successful attempt closes it unanswered, and a bare retry only
brings the next attempt forward. Startup still recovers actionable builds and
delivers pending operator commands, but it never records an answer or re-arms a budget.

Durable repository intake has launch-flag setters and a global-row toggle;
`ab start` claims one ticket without changing it.
Merge policy is configured through ordered rules, with per-merge hold/merge
commands; no writable repository auto-merge default remains.
Abort is available through both its CLI command and the confirmed build-row/detail
`a` key. Global-row `h` owns the durable harvest gate. Global-row `p`/`r` and
`ab pause --all` / `ab resume --all` are two surfaces over the one walk described
above: from the same repository state they write the same events. Neither the
repository hold nor intake has a standalone sessionless setter of its own, but
the bulk commands write both as part of quiescing — the hold first. On the
optional repository-scoped
`Harvest` run row, `p` only resumes or acknowledges the represented run; `i`
and `h` are no-ops; `l` and `o` apply only to selected builds. On build
rows, `i` and `h` are also no-ops.

## Checking build status

The read-only status commands answer "what is happening?" without inspecting
SQLite, worktrees, or OS processes. Operators need no phase-session `AB_*`
identity; those invocations remain repository-wide. Inside a phase, a complete
ambient tuple permits `ab build status` only for the ambient build and denies
`ab builds` because it requires repository-wide collection access. Any partial,
malformed, shared-only, or mixed build/Harvest identity is rejected rather than
falling back to operator access. The commands append no events, take no leases,
and are safe to run at any time.

**`ab repository status [--json] [--store <ref>]`** reports ticket intake
(`intake`, default `true`) and repository-wide pause (`paused`, default
`false`), alongside dispatcher and infrastructure status, plus `ticketStarts`
(pending start requests and the most recent settlements, each with its
`priority`) when either is nonempty. Its historical
`defaultAutoMerge` field remains an inert compatibility value; it is not
claim-time policy or a writable setting. Merge decisions and command state
are queried on the build. A repository with no journal row uses the defaults
without creating a row. Human output is the default. `--json` emits one bare
object including the canonical `repo`, and `--store` follows the usual explicit
flag > `AB_STORE` > `[store] url` >
repository-local precedence. The command uses the same reducer as the
dispatcher and dashboard, writes no state, claims no ticket, attaches no runner,
and starts no dispatcher work. Dispatcher identity includes the held run’s recorded
runtime; historical starts without metadata display `runtime unrecorded`.
With `[policy].maxOpenPrs` configured and a dispatcher holding the
repository, an `open-PR backpressure:` line (`capacity.backpressure` in JSON:
`active`, `openPrs`, `maxOpenPrs`, `resumeOpenPrs`, `excludeHeld`) says whether
high, normal and low intake is paused. With a readable held configuration, a `slots:` line
after `capacity:` groups the builds the dispatcher counts as `held`,
`requested` (with each request and an `urgent`, `high` or `low` marker) and `none`
(`capacity.slots` in JSON, by slug); `occupied` counts the held entries. The
dispatcher records
`dispatcher.open-pr-backpressure-engaged` and `-cleared` only on transitions.
It also lists the latest ticket scan's ticket and dependency diagnostics
(`queue:` lines, `ticketDiagnostics` and `dependencyDiagnostics` in JSON),
including ready tickets whose labels select more than one role profile and
tickets held because their target
node is being built by another store, and dispatcher startup warnings
(`warningLines`). Each hook configured by the latest dispatcher run is listed
with its last successful delivery, pending backlog or "caught up", and current
failure (`hook <name> — …` lines; `hooks` in JSON, empty when none, each with its
`command` or `url`).

**`ab builds`** summarizes this repository's builds, one row each. It reports
**active** builds by default — `running`, `paused`, `blocked` — because those
are the ones something can still be done about. `HEARTBEAT` is mutable runner
liveness; `PROGRESS` is the age of the latest durable event. A literal
`diverged` suffix means a nonterminal build still holds a live lease but its
heartbeat is at least one hour newer than its latest event. It is a visibility
signal, not a stalled/dead verdict. `SLOT` (`slot` in JSON) is the build's
slot state by the rules the dispatcher admits work by: `held`,
`requested <request>` with an `urgent`, `high` or `low` suffix, or `none`; `—`
for a done build. `unknown`, or no `slot` in JSON, is an older server's answer;
never read it as `none`. `STATUS` prints the build's status word with its note
(see "Status words"), and JSON adds it as `statusWord` while `status` stays
the reducer's lifecycle status, which the filters below select on. On an
interactive terminal `ab builds` and `ab build status` color the word with its
tone; piped, redirected or under `--json` they print it plain.

| Flag | Effect |
|---|---|
| `--queued` | Also include `queued` builds — dispatched but not yet attached to a runner. |
| `--all` | Every status, including `queued`, `done`, and `aborted`. Subsumes `--queued`. |
| `--json` | The projection as JSON: no ANSI, no prose. Use this when scripting or parsing. |
| `--store <ref>` | Read a different store — a path or an `http(s)` URL, same reference behavior `ab dispatch` takes. |

An empty result names the filter in effect, so "no active builds" means the
filter matched nothing, not that the command failed. Widen it with `--queued`
or `--all` before concluding a build doesn't exist.

**`ab build status <slug>`** details one build: unresolved escalations, open
sessions, chronological durable observations, verify progress for the current
cycle, PR lifecycle, latest event, durable progress age, heartbeat, and lease.
A nonterminal build's `slot:` line (`slot` in JSON) reports its slot state as
`ab builds` does. Every runner attach appears chronologically with its recorded runtime (version,
commit, source kind/location), or `runtime unrecorded` for historical attaches;
JSON exposes nullable runtime in `runnerAttaches`. Phases belong to the preceding
attach boundary. A build created with a [role profile](#profiles) shows a
`profile:` line (`profile` in JSON), marked no longer configured when a reload
removed it; a build without one shows neither.
For an open PR, the current work-owner decision reads the build-owned
configuration from the store's deposited `build-runner-effective-config`
artifact — deposited at every runner launch and refreshed on effective-config
changes — falling back to the local workspace's `autobuild.toml` only when no
deposit exists; the decision is reported unavailable only when neither source
can supply a configuration, and that message names the missing artifact kind
rather than a workspace path.
An open-PR leaf parked on the PR with no landing decision for its current
candidate shows a `landing: undecided` line (`landingUndecided` in JSON) naming
why the dispatcher has not decided: an open session, a pause, an open
escalation, a pending pause or abort request, a compatibility deferral, a failed
dispatcher janitor attempt with its message and next attempt time, or a build
pipeline configuration the dispatcher cannot read. Otherwise it says no refusal
is recorded and the decision is due at the next poll.
Observations are shown without `--events`; for `forge = "local-git"`, this is where a deferred merge
names uncommitted work that collides with the squash. Autobuild leaves that work
untouched and later dispatcher ticks retry automatically after the operator
resolves it. `--events <n>` appends the newest `n` event envelopes in
chronological order — the fastest way to see what a build actually just did.

Verify progress covers the **current cycle** — the results since the latest
code-review approve or reconcile. Implement and reconcile change the code, so a
new cycle re-runs from the first stage and earlier results describe code that no
longer exists. An empty step list next to `attempt 1` therefore means the cycle
restarted, not that verify never ran. A skip renders as `SKIP` with its reason;
JSON exposes `outcome: "skipped"` and `reason`, never a synthetic pass.
Concurrent stages name every running verifier. Cancelled steps are shown as not
run with their fail-fast cause; `ab wait --for phase=verify:<step>` matches any
running member. Superseded escalation history remains available without an
answer-required or blocked effect.
`--json` and `--store <ref>` work the same here.

Use `ab builds` to find the build; use `ab build status` to understand it.

The open-session list is literal durable state. A graceful dispatcher stop
suspends local git-worktree agent turns, retaining their partial transcripts
and native handles. On restart, a matching host/path/runtime resumes the same
phase and round with fresh session credentials. The first message names the
interruption and asks the agent to re-check the worktree and re-run anything
in flight. Native state is an optimization; the Store remains authoritative.

`session.started.continuation` records resume intent before launch. Native
acceptance is a separate `session.resumed` fact; terminals may land before it.
Recovery retries an unaccepted attempt using its inherited handle. Suspended
sessions reject old credentials permanently. `session.resume-fallback` records
why native continuation could not be used (including remote workspaces), then
ordinary fresh-session recovery applies. Unrelated open sessions are reclaimed
without inventing transcripts. An execution that ends never leaves its sessions
open: with no execution open and no live lease, the dispatcher settles every
open session in place at its next sweep or janitor visit, without a runner,
including on a paused, blocked or aborted build. A done or aborted build, or
one with an abort pending, resumes nothing, so every such session is ended
`reclaimed`. Otherwise an unfinished occurrence with a native
handle — the one the engine runs next, or one with no terminal yet while a
pause or escalation holds the build — is suspended (`shutdown`, naming the
ended execution) and resumes as a runner loss; every other open session is
ended `reclaimed`. A session left
open by an ended execution therefore never holds a landing decision. A running,
unblocked, unpaused build with an open bracket and no recorded execution is
still actionable cleanup even when the engine waits on a PR: the next admitted
sweep attaches through ordinary reclamation. Live provider executions,
intentionally suspended sessions and idle collecting nodes are excluded. Ended
healthy workspaces are reused; lost ones follow fenced recovery. Detection reads
reduced facts, never historical events.
Dashboard history shows suspended and resumed
segments separately, with their individual transcript refs and usage.

The build phase budget counts active time across interruptions using the original
ceiling. Suspended intervals do not consume it; abrupt loss is conservatively
charged through recovery. Build pause immediately suspends a live turn with cause
`pause`, including remote sessions and sessions without a native handle. Resume
continues the local native session where eligible; otherwise the recorded
fallback explains the fresh rerun. Pause acknowledgement follows turn stop and
suspension or terminal settlement.

Each session row also shows its live-view stream: the stream id and
whether that stream is `open` or `closed` — for example `stream st_1f2e (open)`.
A session that never streamed (a plugin runtime without the streaming
capability, or a historical log) shows no stream segment. While a session
runs, its stream is the live view of the turn; once the session ends the
stream finalizes into an artifact, and `ab artifact download <slug>
stream:<id>` retrieves the closed session's finalized document.

Harvest sessions stream the same protocol into *repository-scoped* streams:
the harvest runner's synthesize and review brackets each get one stream
(`phase` spelled `harvest:<step>`), with `harvest.session.started` carrying
the stream id. `ab harvest status` shows each run's sessions the way build
status does — one row per session with its stream id and open/closed status
(`session hs_… (harvest, synthesize@1, open) stream st_… (open)`).
Suspended turns show `suspended`, a closed stream and partial transcript evidence.
The next dispatcher automatically continues them; the harvest gate remains independent. Once a stream
closes, its finalized document is a repository-scoped `stream:<id>` artifact,
and `ab artifact download stream:<id>` retrieves it; the stream form is an
operator-only read (ambient phase identity fails closed).

**`ab watch [<slug>...] [--repository] [--operator] [--event <glob>]... [--since <cursor>]
[--timeout <dur>] [--interval <dur>] [--count <n>] [--json] [--store <ref>]`**
streams matching events as they land instead of answering once. With no slug it
follows every nonterminal build in the repository — builds that exist when it
attaches are baselined, and a build created while the watch runs joins it
without a restart, from its first event — and naming one or more slugs watches
exactly those builds, ending the watch when all of them reach a terminal status.
With no slugs the repository journal is included; named watches add it with
`--repository`.

The default watch reports actionable conditions only:

- `integration.verification-failed`: failed node verification, once per prepared cycle, with failed steps, verified head and parent, and guidance to file a repair child targeting the node. Recovery reports only the latest prepared cycle while its head and parent remain current; superseded failures are not backfilled.

- `build.janitor-failing`: a build has failed janitor attempts for the configured attention threshold. A successful attempt clears it.
- `build.janitor-escalated`: a build's janitor failure episode outlasted the escalation threshold and raised one escalation. The janitor keeps retrying; a successful attempt closes it unanswered, and a bare retry answer attempts on the next tick.
- `dispatcher.forge-degraded`: the dispatcher's own rate-limit cooldown opened, with its reset; once per episode. Extensions marked `continued` are silent.
- `dispatcher.forge-persistent`: forge degradation remains after a post-reset retry tick; recovery clears the episode.

- Build `escalation.raised` or `phase.deferral-escalated`: an operator answer
  is required. A read deferral asks for CLI/store repair before retry or guidance.
  A `build.janitor-escalated` escalation needs no answer to recover; a bare
  retry answer only brings the next attempt forward.
- Build `landing.consent-revoked`: a reconcile's own edits, or a leaf
  restack's generated-file regeneration, touched files protected by the
  `paths` or `within` rule the merge consent was given under.
  It names the matched files and the previous and new heads; the build returns
  to the consent queue and needs fresh consent for its new head.
- Build `pr.checks-failed`: forge CI is failing at a finished, open leaf's
  live PR head. It names the failing checks (a preview of up to 20, and the
  total), the live head and the build's head, and fires once per head and
  failing set. `ab build status`, `ab builds`, `ab merges` and both dashboards
  show it as `ciFailure` until a successful CI read finds no failing checks on
  that head, even while some are still pending, or the PR moves to another
  head; clearing does not prove green.
  Unreadable CI is unknown, never red or green. Autobuild reports it and never
  re-runs CI or re-enters implement.
- Build `optimization.noise-exceeded`: an optimization node's starting
  measurement found more noise than ε can resolve. It names the spread and ε;
  the node still opens. Raise `target.epsilon` with `ab objective`, or raise
  `metric.samples` (or `metric.judges` for a panel) with a spec revision.
- Build `build.merge-decision`: a finalized open PR
  with a recorded consent decision awaiting consent, an explicit hold, a
  current actionable merge-gate deferral, or a landing awaiting a human merge. Policy decisions not yet recorded and
  authorized merges awaiting application are silent. One merge decision is reported per build/PR.
- Repository `harvest.escalated`, `harvest.recovery-exhausted`,
  `dispatcher.config-rejected`, `dispatcher.config-reloaded` with nonempty
  `restartRequired`, `dispatcher.upgrade-failed`, `dispatcher.runtime-rolled-back`,
  `dispatcher.kernel-git-unavailable`, `forge.webhook-degraded` (GitHub
  webhook deliveries are missing changes; the forge safety poll runs every
  pass until delivery is verified again), `forge.credential-limited`, abnormal
  `dispatcher.run-stopped`, and `dispatcher.lost`. A one-tick run whose tick
  failed and was reported stops normally, with exit code 1 and the error, so a
  single blip is not attention. A `forge.credential-limited`
  line names the process whose GitHub request was rate-limited outside the
  dispatcher's credential (unauthenticated, with why, or on that process's own
  credential) and its reset; dispatcher forge work continues.
- Repository `hook.failing`, `hook.recovered` and `hook.skipped`: a configured
  hook (`[hooks]`) has failed continuously for five minutes (once per episode,
  naming the latest error and the record `id` it is stuck on), has delivered
  again after a reported episode, or resumed past history it could no longer
  read (with the skipped stream ranges) or a build announcement it could not
  resolve. Inspect `ab repository status`, fix the hook's command, endpoint or
  configuration, and treat a skipped range as records the hook's consumer never
  received.
- Repository `ticket-preparation.resolved` with outcome `abandoned`: automatic
  preparation recovery stopped and left the ticket unchanged. The line names the
  ticket, attempt and recorded reason; the payload's `claimed` says whether the
  claim was confirmed. An unconfirmed claim's provider outcome is unknown, and
  events written before `claimed` existed report the certainty as not recorded.
  Each abandonment reports once as it lands; a fresh watch does not replay
  historical ones, and nothing clears or acknowledges it.
- Repository `ticket.handed-back`: the dispatcher returned a claimed or ready
  ticket other than as completion, and the move is committed. `cause` is
  `abort`, `spec-bounce`, `preparation-failed`, `pr-closed` or `discard`
  (`preparation-failed` never for a preparation the work deadline cut or
  deferred; that one is carried); the
  payload carries the ticket, the build slug (or the preparation attempt), the
  destination `state` and `role`, `requested` when an abort to ready fell back,
  the spec-standard parts `missing`, and the operator's `reason`. Each hand-back
  emits it once; moving the ticket on receipt is never overridden.
- Repository `ticket.start-settled`: a single-ticket start request reached its
  outcome, with the request's `priority` — `started` with the build `slug`, or `already-building` (with the
  slug), `blocked`, `invalid`, `missing`, `not-ready`, `terminal` or
  `claim-refused`, with a `detail`. Each request settles once.
- `dispatcher.ticket-source-persistent`: degradation past its advertised
  reset time, once a tick started at or after reset has completed or failed
  with the episode still open; crossing reset alone is silent. Without a reset,
  the deadline is 15 minutes after onset. Repeated evidence never postpones
  the deadline; recovery ends the episode.
- `dispatcher.tick-failure-persistent`: continuously failing ticks for five
  minutes, across consecutive runs, including one-tick hosted runs. Any
  completed tick ends the episode, as does a clean, abnormal or forced stop of
  the run that last failed. A new run does not, nor does a one-tick run's normal
  stop after its failed tick. The observation keeps the first failure's time and
  names the latest failing run and error. Source grace and cooldown-driven failures do not start
  this clock; after grace, the first qualifying failure starts a new five-minute
  interval. Each persistence episode is reported once. Repository read failures
  fail the watch tick and retry on the next tick; repeated failures use this
  existing attention. If failure publication is also unavailable, watch warns
  with both errors and retries at least one second apart (or the configured
  interval, if longer). It retains one bounded unreported window and appends
  it on recovery, without blocking handoff acceptance. Local warnings do not
  start the durable attention clock retroactively; explicit stops remain stops.
  Validation errors include reducer, scope, cursor, field
  path, and running version/commit in the stored tick error.

Repository conditions are included with no slugs or with `--repository`.
Routine outcomes and self-healing failures are silent. Repeatable
`--event <glob>` replaces the default and selects exactly matching catalog
events (plus the existing `dispatcher.lost` observation); use explicit globs
to opt into failures, finalize, merge, or completion events.

Derived records use `observation` instead of `event`, without inventing a
durable sequence or actor. Merge observations carry `type`, `pr`, `reason`,
and `observedAt`, plus the build slug and normal reduced state. Persistence
observations carry source/cause/message/resetAt when advertised (or
run/firstFailure/error), `episodeSeq`, and `observedAt`; repository records
have `repo` and null build/state. Source observations also report
`dependencyLimited`.

Every record carries a cursor, including timer-only records. Resuming suppresses
delivered merge decisions and persistence episodes even when stream positions
did not advance. A merge decision still due at the cursor, because the watch
stopped on its event before observing it, is delivered once on resume, before
the later events. Old v1 cursors remain valid: historical eligible merge
decisions are treated as consumed; active overdue repository episodes may
report because old watches had no persistence notification. Fresh attachment
silently baselines historical direct events and merge decisions, but retains
active repository timers. A no-slug watch follows each build announced in the
journal after its position from the build's first event; cursors carry
creations still in preparation, and a cursor from an earlier release, which
carries none, baselines a build whose creation was selected before it. A watch retires a terminal, settled build (no pending cleanup, reclaim, open
execution or integration audit) once its events through settlement are
delivered: it leaves tracking and every later cursor, so a re-armed cursor
stays proportional to active builds. Named builds are never retired. Following
a build reads only events after its position, with no per-poll reduced read. Reconcile existing conditions through status after
arming the watch. Named watches still end when every named build is terminal;
learn their outcomes from status reconciliation at exit.

With `--json`, stdout is newline-delimited JSON — exactly one object per
matching event, flushed as soon as it is written — with fields `id` (the
record's stable identity, the same on redelivery and resume:
`build:<slug>:<seq>`, `repo:<seq>`, `<observation type>:<dedupe identity>`, or
`dispatcher.lost:<run>`), `build` (slug,
or null for a repository event), `repo` (present only for repository events),
`event` (the complete durable envelope: build, seq, ts, actor, type, payload),
`state` (for build events, the reduction after that event: `status`, `phase`,
`round`, `openEscalations` with their ids and questions, `pr`, `prState`,
`outcome`; null for repository events), and `cursor`. Without `--json` each
record is one plain human-readable line. On every exit the last `--json` line
is a bare `{"cursor": …}` object reflecting the final position even when no
record matched. Cursors are opaque; resume with `--since <cursor>` and every
matching event after that cursor is delivered exactly once, in per-stream
sequence order — including events that landed while no watch was running and,
with no slugs, events of builds created after that cursor. A cursor from a
different repository or store is rejected.


Dispatcher liveness is also visible through `ab repository status --json`:
`dispatcher.holder` identifies the unexpired repository lease owner, independently
of `latestRun`. Each run includes its recorded `runtime` (version, commit, and
source kind/location), or null for unrecorded historical starts. Heartbeat age measures attributable renewals; tick age measures
actual tick completion. Unchanged standing ticket counts and diagnostics do not publish
tick pairs. Changes to those counts or diagnostics, per-tick activity, recovery from a
failed tick, and due attention retries still publish. The last published diagnostics
remain visible while lease-fenced completion telemetry advances independently of the
journal cursor. Successful unchanged ticks leave no journal pair; bounded,
lease-fenced repository telemetry still records each actual completion and its
outcome. Last-tick age refreshes independently of the event cursor and never uses
heartbeat as completion evidence. Open telemetry protects unsafe work during
shutdown; historical journals retain their boundary fallback. Missing historical
evidence is null. The liveness query uses
persisted repository and exact per-run reduced values, including when newer
invocations hide an older holder or stop. Missing facts never trigger a full-log
fallback.

Repository-following `ab watch` additionally emits a read-only `dispatcher.lost`
observation when an observed lease expires without a matching stop or validated
successor takeover. Any recorded stop, normal or abnormal, suppresses loss;
abnormal stops retain their own default attention event. A completed ownership transfer suppresses predecessor loss
even while its sessions drain; a handoff without takeover still reports loss on
expiry. Successor loss and upgrade-failure/rollback attention remain independent. JSON carries
`observation` instead of `event`, with run, observedAt, leaseExpiresAt and available
identity, plus the usual repo/build/state/cursor fields. It invents no durable
sequence or actor. Retain the cursor to avoid repeat reports across invocations.
No lease alone is not evidence of death. SIGINT, SIGHUP and SIGTERM drain dispatch,
record the first signal in the stop fact, and release its lease before exit.

The watch ends with exit 0 when `--timeout` elapses (30 minutes by default;
`0` unbounded), after `--count <n>` records, or when named builds have all
gone terminal; with no slugs named, an empty set of active builds does not end
it. Usage errors, scope violations, unknown slugs, and cursor rejection exit 1
before any record. A store read that fails after the watch has started is
reported on stderr once per failing read source — locally the poll cycle is
one source, while against an `http(s)` store each tracked stream and the
discovery pass carries its own failure streak — and retried without
duplicating or skipping any event. A reducer incompatibility
(`incompatible reducer …`: this CLI cannot represent the service's reduced
value) is never retried: the watch exits 1 at once with upgrade advice and
never reconstructs the value from history.
Against a local store the default cadence polls every 1 second. Against an
`http(s)` store each tracked stream long-polls instead — one held request per
stream waits up to 25 seconds for the next event, requests run concurrently,
and an appended matching event is delivered within about a second of its
append rather than at the next tick — while `--interval` (default 5 seconds)
still bounds the spacing between a stream's request starts, so a quiet stream
costs roughly one request per 25 seconds and a chatty one no more than one
request per interval. Without `--operator`, the command is read-only. Neither form appends an event,
takes a lease or starts work. Only flagged watches write advisory liveness, and deciding
what to do about a blocker or a merge stays with the caller, not the command.
Inside a phase, only the ambient build may be watched.

For a standing operator loop, first check `ab repository status --json` for
live `operator.registrations`. Report another live operator rather than registering
unless the human directs otherwise. Arm `ab watch --operator --json` with no slugs;
re-arm with `ab watch --operator --json --since <watch-cursor>` using only that
standing watch's own final or record cursor. On `cursor-too-old`, re-arm without
`--since`, reconcile status and acknowledge the unavailable historical gap.
Reconcile active and newly dispatched
builds after arming and on timeout. Keep watching after initially queued work ends.
`ab wait` neither renews presence nor carries registration identity. Separate
unflagged diagnostic watches and waits must not replace the monitor or its cursor.

`--operator` is advisory and permits multiple registrations. It rejects named
slugs, even with `--repository`, and any ambient build or scoped session. Heartbeats
run every 30 seconds independently of polling; orderly exits renew once more.
Presence expires five minutes after the last successful heartbeat. SIGINT,
SIGTERM, SIGHUP and stdout EPIPE attempt one withdrawal within about two seconds,
after cancelling and draining pending heartbeats. Failures report on stderr and
fall back to TTL expiry; an unsupported remote route falls back silently. SIGKILL
still relies on TTL expiry. Timeout/count completion keeps presence for re-arming. Reusing its flagged watch cursor preserves the registration
ID and original start time across re-arms, re-registering after withdrawal. Unflagged resumes remain read-only.
CLI repository status reports `operator.presence: "loaded"` and lists live
registrations with ID, host, PID, start, heartbeat and heartbeat age, or an empty
list. MCP `repository.status` and HTTP status do not load presence and report
`operator.presence: "unavailable"` with no registrations; that is not evidence of
absence. Human status prints one operator summary.
MCP registration and dashboard presence are deferred.

**`ab wait [<slug>...] (--for <condition> | --event <glob>)... [--since <cursor>]
[--timeout <dur>] [--interval <dur>] [--json] [--store <ref>]`** is the blocking
sibling of `ab watch`: it blocks until a targeted build satisfies a condition,
prints exactly one record, and exits with a code that tells the caller what
happened. Target selection matches `ab watch` — no slug targets every
nonterminal build (builds created while waiting join; an empty or entirely
terminal set keeps waiting for a build to appear), named slugs target exactly
those builds, and an unknown slug is an error before waiting begins. Inside a
phase, only the ambient build may be waited on.

At least one `--for <condition>` or `--event <glob>` is required. The conditions
are lifecycle statuses, not the dashboards' status words. The condition
vocabulary is closed: `blocked`, `paused`, `running`, `collecting`, `done`, `aborted`,
`terminal` (done or aborted), `pr=open`, `pr=merged`, `pr=closed`,
`pr=conflicted`, `phase=<phase>` (a core phase — `plan`, `plan-review`,
`implement`, `code-review`, `finalize`, `reconcile`, `propose` — or `verify:<step>`), and
`attention` (current failed node verification, an open escalation other than a ticket wait's own, janitor failure attention, failing forge CI on a finished leaf, or a build waiting for a merge decision). Repeatable `--event`
globs follow the `ab watch` rules. Multiple values are alternatives: the first
one satisfied ends the wait — all `--for` values in supply order, then all
globs in supply order — and the record names what matched.

A status, PR, or phase condition is satisfied when a targeted build's reduction
has that state — the same projections `ab build status` reports, so `blocked`
means an open escalation exactly as everywhere else. In the manner of `kubectl
wait`, a condition that already holds when the command starts returns
immediately with that build's latest event (`--since` does not suppress this);
otherwise the first later event whose reduction produces it ends the wait.
`attention` is also a current-state condition: current failed node verification, existing janitor failure attention, a current forge CI failure, an already open escalation other than a
ticket wait's own, or merge decision returns immediately, including with `--since`. Merge matches
use the same observation as watch. During replay, only new failed-node verification or escalation events
or undelivered eligible merge decisions satisfy attention. `--event` conditions
fire only on new events or a cursor-resumed backlog.

Default `ab watch` and `ab wait --for attention` also deliver
`phase.deferral-escalated`, preserving its original event type, id and sequence.
Its question asks for CLI/store repair and an explicit retry or guidance answer.
Explicit event globs continue to replace the default filter.

The record is the `ab watch` record plus a `condition` field naming the
satisfied `--for` value or `--event` glob. Unlike `ab watch`, there is no
trailing cursor object: the record's own `cursor` is the final position.

Exit codes: 0 — satisfied, exactly one record printed; 1 — usage errors, scope
violations, unknown slugs, or a store that cannot be opened at start; 2 —
slugs were named and every named build went terminal without satisfying any
condition (one record with `condition` null, showing how the build ended); 3 —
`--timeout` elapsed (30 minutes by default; `0` unbounded; with `--json`,
stdout is a bare `{"cursor": …}` object for the final position, plus one line
on stderr); 4 — interrupted by SIGINT before any condition was satisfied (same
cursor behavior as 3). The default poll interval and `--interval` match
`ab watch`. A store read that fails while waiting is reported on stderr once
per failing read source — locally the poll cycle is one source, while
against an `http(s)` store each tracked build and the discovery pass carries
its own failure streak — and retried without missing or duplicating a
condition. A reducer incompatibility (`incompatible reducer …`) is not
retried: the wait exits 1 at once with upgrade advice and never reconstructs
the value from history. The command is
read-only — it appends no event, takes no lease, and creates no record — and
deciding what to do about a match stays with the caller's skill.

Two recipes cover the common harnesses. First, a single-wake-up harness
(Claude Code's background Bash mode re-invokes the agent exactly once, when the
command exits): run `ab wait` as a background command and let the exit code
plus the one record be the whole wake-up payload —

```sh
ab wait --for blocked --json my-build   # exit 0: record says why; 2: it ended; 3: re-arm
```

Second, a plain blocking call — Codex, Pi, and the shell only expose "run a
command and wait": run it in the turn and read the record when it returns.

`ab watch` streams and does not exit when it emits a record, so an operator's
standing watch must run under a line-streaming monitor (such as Claude Code's
Monitor tool) whenever the harness has one, with `--timeout` below any monitor
kill deadline so it exits with a resumable cursor; `--count 1` with re-arming
is only the fallback for harnesses that wake the agent solely on exit. See
`ab-operate` for the full procedure.

The loop pattern ties the two together: wait, act on the record (answer the
escalation, inspect the build, merge the PR), then wait again, passing the
record's `cursor` back through `--since` so no event is ever examined twice:

```sh
last=$(cat .ab-wait.cursor 2>/dev/null || true)
record=$(ab wait --for attention --json --timeout 30m ${last:+--since "$last"} my-build)
code=$?
cursor=$(printf '%s' "$record" | grep -o '"cursor":"[^"]*"' | cut -d'"' -f4)
[ -n "$cursor" ] && printf '%s' "$cursor" > .ab-wait.cursor
# exit 0: $record names the condition in its `condition` field — act on it.
# exit 2: the build ended without the condition; exit 3: deadline, re-arm.
```

Hosted watch/wait `--since` resumes read only the gap within the latest 1,000
sequence positions, inclusive at head minus 1,000. Keep the cursor on normal
re-arms and ordinary reducer upgrades. Typed `cursor-too-old` names the oldest
servable cursor: re-arm without `--since`, reconcile repository/build status,
and acknowledge the lost historical gap. Never fall back to cursor zero.
Checkpoint integrity errors and reducer incompatibilities are terminal; retired
seed generations require an upgrade/restart and fresh attachment. Explicit MCP `builds.events` history is
paged at 256 events with `cursor` and `hasMore`; follow every continuation.
MCP `repository.events` is a connected agent's repository attention watch: it
reads at most 256 journal positions after its cursor, with an optional wait of
at most 30 seconds, and by default returns exactly the repository records this
default watch reports. Its cursor advances past filtered events; omit it once
for a baseline, and treat `cursor-too-old` as above. MCP `repository.attention`
returns the current attention digest, every item naming its resolving tool,
with the same cursor rules. Its escalations include done builds whose
open escalation awaits acknowledgement.

**`ab harvest status [--events N] [--json] [--store <ref>]`** projects the
**`ab harvest status [--events N] [--json] [--store <ref>]`** projects the
durable repository gate and an ordered collection of every unresolved failed
run plus relevant open/latest context from the same journal the runner resumes.
Each section distinguishes recoverable from terminal and shows that run's
automatic attempts/limit, stopped step/round, attention, exact retained snapshot
before exhaustion or released observation/proposal keys afterward, workflow
occurrences, review rounds, and filed ticket refs. A durably suspended local turn
shows `suspended` in status and both dashboards, with timing frozen and no human
resume action: continuation is automatic when a dispatcher next runs. Repository event history is
shown once. It is read-only and also reports an idle or paused repository with
no run. The dispatch header always shows its acknowledged `harvest ON/OFF` gate
and global `h` controls it. The optional, non-color-only `Harvest` row omits the
internal run id and represents one deterministically selected open run or
unresolved attention; its contextual `p` issues the repository-wide resume or
acknowledgement; `l` / `o` merge controls apply only to builds.

### Status, durable progress, and lease health are separate

These are **three independent axes**, and reading one as another is the mistake
worth avoiding.

**Status** is reduced from the event log (§15.5) — authoritative, and the same
projection the engine itself routes on. **Durable progress** is the timestamp of
the latest reduced event; its age says how long the log has been silent.
**Lease health** comes from the mutable lease columns (§15.2.6), because
liveness is not an event: nothing appends when a sandbox dies, so a build whose
runner is gone still reduces to `running` forever. That gap is exactly why all
three are reported separately.

`diverged` is shown only when a nonterminal build has an unexpired lease and its
heartbeat is at least one hour newer than its latest event. Finished, aborted,
no-lease, and expired-lease builds are never marked. The marker does not alter
status, lease health, routing, or recovery.

| Lease | Meaning |
|---|---|
| `held` | A runner holds an unexpired lease. The runner is live; inspect `PROGRESS` to see when it last wrote a durable fact. |
| `expired` | The lease ran out; ownership is stale. A provider-proved live execution is left alone. `running` + `expired` is the **stale** case: the status is not lying, it simply has no "runner died" fact to record. Re-attachment depends on the current engine decision: the lease sweep re-attaches actionable runner work, while open sessions of an ended execution are settled in place without a runner, and a merged or closed PR awaits repository-level completion with no runner re-attachment pending. |
| `no-lease` | **Not necessarily dead.** A build that has not yet claimed its first lease reads this way, and the lease sweep deliberately grants an absent lease a first-claim grace window before acting. Proved-ended executions with pending engine work or open sessions bypass that grace, and those sessions are settled in place; live leases still win. A freshly launched build is the common case — read it together with progress, not alone. |

So `running` + `held` confirms liveness, while its progress age says whether
the durable log is moving. For `running` + `expired`, inspect the build detail
to distinguish actionable work that will return through the lease sweep from
an ended PR awaiting repository-level completion. `no-lease` with recent
progress is usually a runner still starting up.

## Serving the operator tools over MCP

`ab mcp [--store <ref>] [--repo <id>]` serves Autobuild's operator tool
registry as an MCP (Model Context Protocol) server over stdio. Every tool it
advertises mirrors an operator CLI command or an operator API route — same
input schemas, same annotations, same results — and mutating tools attribute
their writes to the sessionless operator identity (USER/USERNAME, else
"dashboard"), exactly like the other operator commands. The server fails
closed inside a phase session: repository-wide operator authority cannot be
narrowed to the ambient build, so a complete or malformed `AB_*` phase tuple
refuses to start it.

**The `ab` CLI stays the primary local interface** for agents that have a
shell. Use `ab mcp` when a local agent cannot run commands, for dogfooding the
operator tools, or for parity testing of the tool registry itself — the
served tools are generated from the same closed table the CLI and operator API
are measured against.

| Flag | Effect |
|---|---|
| `--store <ref>` | Override the BuildStore path or URL, same precedence as the other sessionless commands. |
| `--repo <id>` | Constrain the server to one repository; calls naming any other repository are refused. |

Register it with Claude Code (from an Autobuild installation root):

```sh
claude mcp add autobuild -- bun <install-root>/bin/ab.ts mcp
```

Register it with Codex by adding a server entry to `~/.codex/config.toml`:

```toml
[mcp_servers.autobuild]
command = "bun"
args = ["<install-root>/bin/ab.ts", "mcp"]
```

The server runs until its client disconnects (stdio EOF) and needs no
daemon: each client session starts one short-lived `ab mcp` process.

### Agent context over MCP

Every MCP binding (`ab mcp`, hosted `/mcp`, and the per-repository URLs) serves
the repository's captured agent context, so a connected agent learns how to
work without a checkout:

- `context.list` returns the skills (name, description, files), the agent
  instructions files with scopes and imports, the commit the record was taken
  from, and which to load before operating (`ab-operate`) and before ticket
  work (`ab-spec`, `ab-tickets`, the instructions).
- `context.read` returns one file by path, or by a relative link with `from`.
  Skill files that mention `ab` commands start with a generated preamble that
  maps each command to its operator tool, or marks it as build-session only,
  runnable in the sandbox, or a host task for a human. Agent instructions get a
  preamble framing them as the repository's own rules, which win over
  Autobuild skills for that repository.
- One MCP prompt per skill returns the same text as `context.read`.
- The server instructions list each repository's skills and instructions.
  Hosted endpoints build them only for an `initialize` request: one
  latest-revision record read per repository in scope.

A repository with no captured record is served the canonical skills bundled
with the serving Autobuild, and the index and every preamble say so.

## The installed skills

Each is invoked as `ab-<name>`, with its editable copy at
`.agents/skills/ab-<name>/SKILL.md` (read that copy, not the distribution
default, when you need to know what this repo's version says).

| Skill | Place in the lifecycle | Purpose |
|---|---|---|
| `ab-spec` | Before a build exists | Design a feature spec-first through conversation, or flesh out a ticket to the spec standard. The human-interactive surface; takes a ticket, not a build slug. **Model-invocable.** |
| `ab-tickets` | Before a build exists | Drive this repo's local file tracker: create a ticket, report the backlog, groom or move one between the lifecycle directories (`triage/ ready/ doing/ done/`) and any repository-defined states, and move work by role (`--role backlog` for the icebox, `--role rejected` for declined work). The agent-facing surface on the tracker — use it instead of `mv`. **Model-invocable.** |
| `ab-guide` | Outside the pipeline | This skill: reference for the lifecycle, config surface, setup/upgrade behavior, and the installed skills. Its editable `references/setup.md` guides the init handoff. **Model-invocable.** |
| `ab-harvest` | harvest `synthesize` step | Continue the producer across review rounds: cluster the claimed structured observations and author typed spec-standard create/join/suppress proposals. Runner-only. |
| `ab-harvest-review` | harvest `review` step | Fresh adversarial reviewer for proposal coverage, semantic dedup, spec quality, and evidence; returns `approve`/`revise`/`escalate`. Runner-only. |
| `ab-plan` | `plan` phase | Turn the spec into a plan another agent can implement without re-deriving the reasoning. Checks implement-session fit and escalates clearly oversized work with a proposed split. Writes no product code. |
| `ab-plan-review` | `plan-review` phase | Fresh skeptic: review the plan against the spec and check implement-session fit; escalate clearly oversized required work with a proposed split. Verdict `approve`/`revise`/`escalate`. |
| `ab-implement` | `implement` phase | Execute the approved plan as local commits plus deposited notes. Never pushes. |
| `ab-code-review` | `code-review` phase | Fresh skeptic: review the implementation diff against spec and plan, same verdict vocabulary. |
| `ab-reconcile` | `reconcile` phase (epilogue) | Resolve a kernel-prepared single-change replay onto a frozen refreshed base; the kernel retains evidence and publishes with an exact expected-head guard. |
| `ab-finalize` | `finalize` phase | Write the PR description for a green build; the kernel opens the PR. |
| `ab-judge` | A judge panel run | One judge of a panel objective: compare the blind variants `A/` and `B/` against the rubric and purpose, then record one preference (`A`, `B` or `tie`) with a reason through `ab judge prefer`. Runner-only; its session reads no build state. |
| `ab-propose` | `propose` phase (optimization nodes) | Read an optimization node's attempt ledger, objective, progress and head, then deposit typed proposals for new attempts, or none with a reason, with `ab propose`; the dispatcher files them. Never creates tickets. |
| `ab-operate` | outside the pipeline; model-invocable | The operator agent’s operating manual, for any agent: file and groom tickets, operate the builds the repository's dispatcher dispatches with a registered `ab watch --operator` loop, answer escalations, pause, resume, abort, control merge consent and holds, and adopt new builds until the human ends or hands off the role. MCP presence is deferred. |

Autobuild installs 14 skills. Everything except `ab-spec`, `ab-tickets`,
`ab-guide`, and `ab-operate` carries `disable-model-invocation: true` — do not
invoke a phase skill yourself, and do not remove that key to make one
convenient to call. A model starting a pipeline phase by pattern-matching a
description is exactly what the flag prevents. Those four exceptions drive no
build phase, which is the criterion for membership (§16.3): `ab-spec` and
`ab-tickets` are human/agent-facing pre-build surfaces, `ab-guide` is
read-only reference including the setup handoff guidance, and `ab-operate` is
the manual for the operator-agent role, which any agent may take on.

## Revision-checked ticket writes

Every ticket read includes an opaque `revision`. Pass it as `expectedRevision`
(on MCP/operator requests) or `--expected-revision <opaque>` on `ab ticket update`,
`move`, `block` and `unblock`. A stale write fails without changing anything and
reports the current revision. Omission preserves unguarded behavior. Blocker
checks cover the entire batch. Dispatcher moves remain unguarded and change the
revision. Sources without guarded writes, including Linear and GitHub, refuse
supplied revisions rather than ignoring them.

`ab ticket edit <id>` opens `$VISUAL`, falling back to `$EDITOR`, using TOML
frontmatter and a Markdown body. Only title, body and labels are editable;
kind, target, id, blockers, issue links, priority, creation key and reference comments are read-only. It saves only
changed fields with the opening revision. Sources without guarded writes,
including Linear and GitHub, re-read the ticket immediately before an
unguarded write and refuse a changed revision, with the no-lock race window of file checks. Unchanged or formatting-only edits
write nothing. On conflict, invalid input or editor failure, the error names an
absolute file path containing the edited text. Read the current ticket and
reapply the intended changes before retrying; conflicts are never merged.

File and Linear revisions fingerprint kind, target, title, body, canonical label/blocker sets,
state and any priority other than normal; file revisions also cover nonempty issue links. GitHub revisions
fingerprint kind, target, title, body, canonical label/blocker sets (priority labels included), state and issue links,
including the ticket's own issue; GitHub tickets carry no comments. Reverting
identical content restores its fingerprint. File checks
re-read immediately before writing, with the existing no-lock race window.
Direct file edits and state-directory moves change revisions. File revisions also
cover structured comments and portable attachments. Legacy file comments change
the body; structured comments preserve it. Separate hosted comments do not change
ticket revisions. Hosted revisions
are monotonic decimal bigint strings, and checks run under the same row lock
and transaction as all requested changes. Hosted reads return a coherent
snapshot of fields, blockers and revision.

Read before writing, and copy the opaque revision verbatim:

```sh
ab ticket show AUT-8 --json
ab ticket update AUT-8 --title 'Revised title' --expected-revision '<revision from show>'
ab ticket edit AUT-8
```

Use `expectedRevision` on MCP `tickets.update`, `tickets.move`, `tickets.block`
and `tickets.unblock` with the revision from `tickets.get` or `tickets.list`.

## Forge failure recovery

Destination observation uses authoritative remote tips and fails closed on read
or ancestry errors. External rewrites record `target.rewritten` and retain the
accepted target; nothing adopts them on top of existing work automatically:

- A leaf with no work of its own (no published head, no PR, no commits beyond
  its base) is reprovisioned from the current target by its next runner,
  without operator action (`target.rewrite-recovered`, `reprovisioned`).
- A leaf with work raises one `policy/target-rewritten` escalation per episode
  (a run of rewrites of the same rejected base) naming that base, the new
  target head and its own commits. `ab answer <slug> --accept-target` restacks
  those commits onto the current target; `ab abort` is the other way out.
- A node waits and raises `target.rewritten` attention once per episode.

Kernel node restacks instead require durable
guarded publication receipts: the dispatcher proves at most 64 indexed hops per
baseline and records them in `target.moved.lineage` for scoped runners. Missing
proof or a longer gap still raises attention. See
[destination observation and replay](references/restacking.md) for admission,
recovery and read-cost bounds.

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

**Webhook delivery health.** GitHub webhook delivery is verified once a
verified delivery or ping (`forge.webhook-received`) exists and no degradation
holds; a quiet repository stays verified. While verified, the forge safety
poll runs once per `policy.forgeSafetyPollSeconds` and `forge.signaled` wakes
a build at once; otherwise, and on any non-GitHub forge, it runs every pass. A
visit only its safety poll selected that records a merge, a closed PR, a CI
transition, a target move or, on the GitHub ticket source, a ticket-target
change with no matching `forge.signaled` since the build's previous visit
records a quiet `forge.webhook-unannounced`. Mergeability changes never count.
The third within 24 hours records one `forge.webhook-degraded` repository
condition, shown in `ab repository status` and `ab watch --operator`, and the
poll returns to every pass. It holds 24 hours; the first delivery or ping
after that records `forge.webhook-recovered` and widens the poll again.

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
[node polling and status](references/integration-tree.md#polling-and-status).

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

Work target distance is advisory `target.distance` telemetry, sampled during
normal target polls from exact build/target tips, never at render time. It
counts destination commits absent from the build head (`BUILD..TARGET`).
Detail target/Parent fields use the same suffix. Missing/stale samples display `+?`; zero and merged/closed states
omit the suffix. This measurement never changes merge or restack decisions.

### Requesting node freshness

`ab restack <node>` and `builds.restack {repo, slug}` record durable demand.
Paused or blocked nodes wait for normal safety gates; leaves, terminal nodes
and unopened nodes are refused. Collecting nodes may intentionally trail their
parent; both dashboards show `+N` beside the destination, no suffix when
current, or `+?` when unknown. Merged/closed builds omit the suffix.
See [restacking timing and recovery](references/restacking.md) for the five
automatic and explicit demand points, minimal presence paths and upgrade behavior.

### `[landing]`

Deprecated config spelling for `[merge]` / `[[merge]]`; see the
[compatibility notes](references/merge-policy.md#deprecated-spellings). Never
declare both spellings, including empty arrays. `ab upgrade` migrates this key.


### Permanent hosted project deletion

The browser requires the exact full repository identity in a transient dialog field;
confirm stays disabled for empty or mismatched input and focus starts in the field.
The handler independently binds that identity to the selected repository and its
fresh validated preview. Only JSON `{deleted:true}` acknowledges completion.
After any failed or unrecognized deletion response, the browser shows
“Deletion outcome unknown; reload to check” and holds the row in its original slot
without actions, even after dismissal. Only a complete successful discovery begun
by Reload after the attempt settles it: absence removes the row, presence restores
its authorized actions, and pending cleanup restores Finish deletion with a fresh
preview and exact typing. An earlier or unsuccessful read cannot settle the outcome.
The server's `{repo}` body and generation-bound If-Match contract are unchanged.

Super users and organization owners can permanently delete an authorized project
from the web Projects page after a warning and count preview in the shared confirmation dialog. This removes
hosted state, tickets, blobs, secrets and accounts, revokes all credentials and
retains only repository, actor, deletion time and an opaque generation id as audit.
`ab disconnect` only revokes the saved credential; admin `projects remove` only
unregisters access and retains data. Server cleanup failure leaves access refused and
supports recovery from the Projects page’s discovered unfinished deletions list, including after a
reload or service restart; registration waits for cleanup. Each request shares one
full admission per project. Deletion invalidates admitted generations during the
initial purge and waits only for active mutation transactions; a later mutation
in the same request is refused atomically, while earlier commits remain allowed. Legacy untraceable orphan blobs
with no ownership record or retained project reference are excluded from deletion.
A fresh connection requires browser approval and starts empty, including hosted
ticket numbering from 1. Old credentials remain invalid with 401; independently
repository-established requests receive 403 project not registered. See
[project deletion](references/operator-api.md#permanent-project-deletion) for
generation-bound preview tokens and API semantics.

## Dispatcher ownership and web views

Read fresh `ab repository status --json` (`repository.status` for connected
operators). `dispatcherRunning` is true for a holder, expired holder or unfinished
handoff with a draining predecessor, including an empty drain map. Only durable
retirement clears that evidence; missing/unreadable status fails closed for startup.
Follow `ab-operate` boundaries: never start while running, honor repository rules,
then the local ownership preference, or ask and offer to save it when unset.
Agent-owned startup uses `ab dispatch --web --plain --json` and returns the URL;
only a dispatcher this session started may be cleanly stopped on request.

`ab web [--json]` always permits a read-only browser surface without a dispatcher
lease. `ab dispatch --web` serves the same UI with the dispatcher; `--plain`
keeps the URL on stdout and diagnostics on stderr, and a TTY dashboard keeps it
right-aligned on its top line in every view and across runtime upgrades. Loopback binding is the default;
non-loopback serving has no access control. Every local `ab web` or
`ab dispatch --web` server publishes `.autobuild/web/<pid>.json` (url, host,
port, pid, launcherPid, kind, repo, startedAt) while serving and removes it on a
clean stop; `ab web status [--json] [--store <ref>]` reports the hosted operator
URL and every live local server with zero store or network reads. The overview and build detail show progress,
and each build page ends with that build's timeline. The analytics page
(`/analytics`) shows a Gantt of builds active in a window (24 hours, 7 days,
30 days or all retained history), 25 to a page, on a clock or from-start axis,
and step durations as per-run mean and percentiles or total time; outcome
(merged or all) and kind (leaf, node or all) filters apply to both. Open tabs share refresh work;
web serving reads nothing while no browser is connected. While a tab is
open, `ab web` starts its overview from the build roster, reading live builds and
recently aborted builds that may still be cleaning up. It then reads only changed
builds, and only the repository change position while idle. Analytics and
timelines are explicit reads, fetched on load and on each filter, window or page
change, and again for the same query only when the change position moves. A new
analytics answer reads one rollup value, one listing page and at most 25 saved
timelines; a build timeline not in memory reads the build and its saved timeline.
`ab dispatch --web` serves the same overview and build pages as `ab web` once
its store is open: it adds no store reads while no browser is connected, and
while one is, it reads exactly as `ab web` does.
