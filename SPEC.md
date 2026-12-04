# Autobuild — Specification

An agent-driven software development lifecycle system: it takes work from
*"something should be done"* to a merged PR, with a human in the loop only
where judgment matters. This is a ground-up rebuild of the pilot (preserved in
git history at `6d4dce3`), keeping the pilot's validated ideas and replacing
what it hard-coded with real interfaces. Versions are the npm release versions
of `@defrex/autobuild`; the pilot was never versioned.

**What this document is.** SPEC.md holds the durable design: principles,
boundaries between components, invariants, and decisions with their rationale
(the **[D1]–[D11]** series). It is deliberately not three other things:

- **Not a behavior reference.** Exact schemas, flag grammars, validation
  rules, and edge-case handling are specified by the code and its tests —
  event payloads are frozen in `packages/core/src/events/`, and the store contract in
  `packages/core/src/store/contract.ts`. Where this document and the code disagree on
  behavior detail, the code is authoritative.
- **Not an operating manual.** How to install, configure, and drive the
  system lives in `README.md` and `docs/`.
- **Not a change log.** Each resolved design question lives in its ticket,
  build, and PR; the paper trail is queryable in the BuildStore. A merged
  change earns a paragraph here only if it altered a principle, boundary, or
  invariant.

Status legend: sections describe **decided** design unless marked **[OPEN]**.

---

## 1. Why a rebuild

The pilot proved the core loop works. Its structural limits, which motivate
this design:

- **Repo as database.** Build state and artifacts lived in `build/<feature>/`
  dirs committed to the repo — accumulating noise, bloating the repo, with no
  clean archival story.
- **No observability seam.** State in local files meant no way to monitor
  builds, especially remote ones. The "UI" was tailing `build.log`.
- **Hard-coded everything.** The phase list, the verdict vocabulary, Linear,
  Sentry, and the review loop (implemented twice, differently) were all baked
  in.
- **Sentinel parsing.** Verdicts rode on stdout and were regex-parsed —
  fragile by construction.
- **Opaque agent sessions.** Near-zero insight into transcripts; no corpus
  for improving prompts or writing evals.

## 2. Constitution

Principles — the first four carried from the pilot — that are non-negotiable and that
every design decision below answers to:

1. **Judgment in skills, determinism in code.** Agents never decide phase
   transitions, signal identity, or state. Agent surfaces own the fuzzy parts
   (primarily skills, plus narrow pre-build seams such as naming); plain tested
   code owns the state machine, validation, fallback, dedup, gating, and
   plumbing.
2. **Resumability is not a feature.** Re-running a build resumes it. There is
   no separate resume path; every phase is a function of durable state.
3. **Ingesters propose, humans dispatch.** Nothing auto-generated moves past
   Triage without a human grooming it to Ready. That single gate is where
   taste and prioritization live. A repository may waive the gate for its own
   harvest by naming a filing state (`[tickets].proposalState`, §12); the
   waiver is explicit, repository-wide, and configured. The one other path
   is an optimization node's attempts (§13.1.1): grooming the node's
   objective, its purpose, budget and stop policy, is the dispatch decision
   for every attempt it generates. The node's proposer files attempts
   straight to Ready, bounded by that budget, and each must pass the ratchet
   before it affects anything. No other generated work reaches Ready without
   the waiver.
4. **Every step leaves a paper trail** — queryable, not carried in the repo.
5. **Processes communicate only through durable state.** There is no private
   channel between Autobuild processes — not kernel to operator UI, not parent
   to child, not kernel to sandbox. A process's liveness may be observed; what
   it has *done* is known only by reading the log. This is what keeps every
   component relocatable, and why a new process boundary never needs a new
   protocol.

## 3. System decomposition

Four kinds of things with sharp boundaries:

### 3.1 The kernel

A headless library: pipeline engine, the `converge` review-loop primitive,
event log handling, state reducer. No I/O opinions — no ticket tracker, no
telemetry vendor, no terminal.

### 3.2 Ports

Interfaces to the world, each with swappable adapters:

| Port | Duty | Initial adapters |
|---|---|---|
| `TicketSource` | list/claim/comment/transition/create/update tickets; add, remove, and resolve declared dependencies | file-based (default directory); Linear; hosted; GitHub Issues; third-party in-process registrations |
| `AgentRunner` | run agent sessions (see §9) | Claude Code CLI (headless); Codex CLI (`exec --json`); local pi CLI (`--mode rpc`, minimum 0.84.3); Antigravity CLI (`agy -p --output-format stream-json`); third-party in-process registrations |
| `Workspace` | provision isolated working copies | git worktree; third-party in-process registrations; later remote sandbox |
| `Forge` | git + PR plumbing | GitHub; local Git; third-party in-process registrations |
| `TelemetrySource` | production signals | Sentry; later log streams |
| `BuildStore` | per-build streams plus repository journals: events, artifacts, transcripts, leases (see §7) | local; remote HTTP |

Ticket sources may optionally provide native `listPage(criteria, page)` windows with a matching total. Paged operator reads use it when present, otherwise slice the exhaustive listing; unpaged and dispatcher reads remain exhaustive. A source declaring `completionPaging` also honours completion filters (`excludeLabels`, `since`/`until` over `Ticket.resolvedAt`, order `completed`) natively, capped per request; for other sources the operator filters the exhaustive listing.
Ticket sources may optionally provide `search(query)`: title/body term matching with state/label filters, returning compact hits and an opaque cursor. Callers refuse sources without it and never fall back to listing.
Integration-tree sources may optionally provide `listTargeting(nodeId)`, every ticket targeting one node in every state, equal to the exhaustive listing filtered by target. Integration observation uses it when present, otherwise `listAll`.

#### 3.2.1 In-process adapter plugins

A repository may list trusted Bun modules in `autobuild.toml`. Each module
default-exports a strict manifest with a diagnostic `name`, an `apiVersion`
semver range, and optional name-to-factory maps for `ticketSources`,
`agentRuntimes`, `workspaceProviders`, and `forges`. One manifest may register
adapters for several ports. A ticket-source entry is either its legacy bare
factory or `{ factory, requiredEnv?, contract? }`; `requiredEnv` lets the host
reject unset or empty credential variables before construction with a
diagnostic that names both source and variables. Plugin API 1.1 introduces the
descriptor metadata while remaining compatible with manifests accepting
`^1.0.0`. Factories receive
adapter-specific config, the process environment, and the absolute repository
root, and remain lazy during startup registration. Runtime registrations reuse
§9's capability-bearing `RuntimeRegistration`; the frozen `AgentRunner`
interface is not widened.

The host exposes one versioned authoring surface, `@defrex/autobuild/plugin-sdk`: port
and manifest types, the reusable TicketSource/AgentRunner/WorkspaceProvider/
Forge/BuildStore/BlobStore contract suites, and fake/reference adapters. Plugin
production code can use erased type-only imports, with Autobuild present only
as a development or peer dependency; a consuming repository needs no bridge
module.

Plugin resolution has two repository-owned roots and one installation root.
Relative, absolute, and `file:` specifiers resolve from the repository root
whose config is being read; in a scoped build CLI process, that is the
immutable build worktree. Bare package specifiers and package export maps
resolve first from the consuming repository's main checkout, so they use that
repository's installed dependencies and remain available although linked
worktrees sit outside the checkout's package ancestry; a package the
repository lacks then resolves from the Autobuild installation the CLI runs
from as a fallback. Install extensions as repository development dependencies
with `bun add -d --exact @defrex/autobuild-<extension>`. A
repository copy always wins over an installed one. Dispatch and sessionless
commands naturally use the main checkout for both repository roots. Autobuild
does not install a missing package.

Configured specifier strings must be unique: an exact repeated value fails
config validation before module resolution or evaluation, identifies the
duplicate and its first declaration, and directs the operator to remove or
deduplicate it. Distinct specifier strings remain separate declarations.
Modules load in declaration order during `ab dispatch`, the sessionless
`ab ticket` commands, and scoped build CLI composition. Dispatch loads them after
strict config parsing and before stores, production adapters, ticket claims, or
build launch; ticket commands load them before ticket access; scoped processes
load worktree config and repository-path modules, but use the main checkout only
for package lookup, before opening their store or executing terminal plumbing.
Resolution/evaluation errors, malformed or missing default manifests, and
plugin-API incompatibility fail startup with both the configured module and
available compatibility details.
Builtin registration names and names registered by an earlier plugin are
reserved per port; collisions fail atomically, identify the conflicting adapter
and owners, and shadow nothing. The same name may exist on different ports.
`[workspace].provider` selects from the workspace catalog; omission selects
`git-worktree`, while `vercel-sandbox` is the shipped opt-in remote execution
provider. Plugin factories are invoked lazily with `[workspace.config]`,
environment, and repository root. The Vercel builtin instead consumes its
strict typed config and requires an HTTPS Store/scoped token and HTTPS GitHub
origin before any ticket claim.

Each adapter map value may remain a bare factory or may be an object containing
that factory plus an optional `contract: { factory, live? }` descriptor; ticket
sources may carry `requiredEnv` in the same object. The contract factory
receives the same repository context and returns the fixture
factory required by that port's unchanged shared suite. `ab plugin list`
projects builtin and configured registrations with provenance, resolution kind,
API compatibility, and contract availability. `ab plugin doctor` exhaustively
attempts every configured module and exits nonzero if any fail; this diagnostic
collection does not weaken `ab dispatch`, which remains fail-fast. `ab plugin
test <ticket-source|agent-runtime|workspace-provider|forge> <adapter>` delegates
one selected suite to Bun's test runner and preserves its per-test output and
exit status. A descriptor marked `live` is never launched unless
`AB_RUN_LIVE_PORT_CONTRACTS=1` is explicitly present.

Plugins execute in-process and are Bun-only. They have the same repository
trust boundary as declarative shell commands: no sandbox is promised.
`[tickets].source` may name a loaded plugin registration; unknown names fail
with all available builtin and plugin names. Dispatch routes one selected
instance through readiness, dependencies, claim, projection, harvest creation,
and janitor completion; the same registration backs every source-agnostic
`ab ticket` operation. Plugin sources receive the existing `[tickets]`
lifecycle fields unchanged and own any further validation; credentials remain
environment-only.

Forge readiness is an optional read-only port capability, inspected on the host
by init validation and once at dispatch startup after repository lease acquisition.
It reports squash/rebase merge methods and kernel build/node publication
permissions as hard requirements, and archive-ref publication, protected-target
linear history and root freshness as recommendations. Archive refs are optional
forge-side backup of displaced leaf and node history and of unpublished
workspace commits: where the forge refuses them, rewrites and node writes keep a
BuildStore copy or warn and proceed, and workspace preservation keeps a
BuildStore copy or refuses the release, except under abort cleanup, which
records the commits lost and releases, and merged completion, which needs no
preservation (§15.7). Results are pass, fail, or unknown; incomplete
inspection never proves permission. Local Git passes trivially; legacy plugins
report unknown. Known hard failures fail init validation and produce one durable
`dispatcher.forge-readiness-failed` repository fact per run/check; historical
facts naming `archive-refs` still decode. They do not
add a dispatch admission gate. Repository attention watches (`ab watch`), dashboard
warnings, and operator queries expose all failures and remediation for the run;
`ab wait` remains build-only. No setting is changed and no probe ref is pushed.

Forge selection is open through the root `forge` scalar (`github` by default).
Two adapters ship: `github` publishes through GitHub/`gh`; `local-git` uses only
the repository's shared local Git database and requires no remote, network, or
forge credentials. A selected plugin factory receives an empty adapter config, process
environment, and absolute repository root, and is invoked before store opening.
Unknown names list the complete available forge catalog. Dispatch and scoped
build CLI processes resolve the same configured name independently, and all
forge plumbing receives the selected adapter unchanged. `PrRef.url` is the
provider's nonblank locator: an HTTP(S) URL when a web UI exists, or a literal
provider-native identifier such as `refs/heads/ab/<slug>` for local Git. Workspace selection is
open through `[workspace].provider` as described above.

Agent runtime selection is open through every `[roles.*].runtime`: dispatch
materializes registered runtime factories before eager role validation, and the
lazy upgrade conflict resolver does the same only when its first conflict needs
judgment. Plugin registrations use the same exact-name routing, model-family and
default-model validation, event attribution, and optional one-shot capability
selection as builtins.

`TelemetrySource` remains deferred, and BuildStore's third-party extension
surface remains the remote HTTP protocol rather than in-process registration.

### 3.3 Processes

Small, independently runnable, crash-safe:

Explicit human `ab dispatch --viewer` is a Store-backed dashboard lifecycle,
available from a local checkout in TTY and plain/non-TTY modes. It bypasses the
resident launcher, execution configuration/plugins, account admission and kernel
wiring. It never takes or renews a repository lease, starts a child, writes
dispatch lifecycle facts, or runs intake scans, janitor, sweep, harvest or builds.
Canonical repository facts supply the observed dispatcher's status and effective
configuration, independent of the viewer's operator correlation identity. Every
frontend's queue count (the terminal dashboard in both modes, the web repository
header and overview, and the operator dashboard) is the queued depth of the latest
`dispatcher.ticket-scan-completed` in the repository's reduced facts, whichever run
recorded it, and 0 before any scan. With no
configuration the display waits, polling bounded canonical state. Fresh viewers
reuse saved server reductions; missing presentation caches never trigger event
history reconstruction. Idle polls read zero event rows. Its one ticket-source
read is the header's triage count, sampled at most once per 60 s, outside
dispatcher ticks.

Every frame reserves a row for `viewer`, optionally `viewer · dispatched by
<label>` from explicit `--dispatched-by` input. Plain output states the mode at
startup. `--once` reads one snapshot, `--interval` sets polling cadence, and Ctrl-C
closes only presentation. All existing Store-level controls remain available:
merge/hold, build and global pause/resume, blocked feedback/retry, intake/harvest
gates, harvest resume/acknowledgement, discard and confirmed abort, plus navigation
and session inspection. No current control requires a local dispatcher. Viewer
rejects startup intake flags and explicit `--repository`.

A plain `ab dispatch` reads dispatch placement once before starting local execution.
For a hosted project it opens the viewer automatically, displaying
`viewer · dispatched by <host>` from the placement origin (including a nondefault
port). `--once`, `--plain`, and `--interval` retain their viewer meanings.
The viewer reads its dashboard from the Store; its one ticket-source read is
the header's triage count, through the source's optional `countStates`.
`--takeover` explicitly dispatches locally, with a warning that it can displace
the hosted dispatcher; it cannot be combined with `--viewer`. Startup intake
flags require `--takeover` when placement selects viewer.

An unreadable placement fails closed with a typed error naming the cause:
use `--viewer` to watch or `--takeover` to dispatch locally. Both explicit modes
skip placement discovery. Older services without the capability and projects
with unknown or nonhosted placement retain local dispatch behavior. Local stores
need no placement request. Failing to resolve the checkout's store selection
(for example, a malformed `autobuild.toml`) is not a placement failure: default
startup reports it as a repository resolution error naming its cause, and
neither explicit mode bypasses it. Origin mode (`--repository` or
`AB_REPOSITORY`) and hosted cron dispatch bypass this check. Placement is a startup snapshot, not a
liveness probe or a polling input. Operator agents' prohibition on running dispatch includes viewer.

Resident checkout-backed `ab dispatch` starts a launcher and one dispatcher
**generation**. The launcher eagerly loads its own filesystem/process code,
opens no Store, holds no repository/execution lease and makes no kernel
decisions. Before starting the generation it freezes the invoking distribution
and its already installed production dependency graph into the canonical
checkout's `.autobuild/runtime/` cache, offline. Source edits (including
uncommitted edits) and dependency bytes participate in content identity; version
alone never selects a snapshot. Completed distribution roots are immutable.
The generation, kernel, later local runners and agent PATH `ab` all execute
from that same root. Run/attach runtime identities name the cached directory.
Source generations capture their guest archive from that exact snapshot.
Registry generations preserve the normalized host archive and resolve their
manifest version's published GitHub release asset on first guest use. Host launch
is offline; version and SHA256 validation precede atomic guest-asset completion.
Missing, corrupt or wrong-version assets fail guest delivery and remain retryable.
Metadata retains explicit provenance and the host digest, adding the guest digest
after resolution; older entries without provenance are not silently reused.

The versioned v1 launch contract consists of argv, a consumed one-shot
`AB_DISPATCH_GENERATION` marker, graceful signals and exit reasons `stopped`,
`handoff`, `failed`. Public invocations discard inherited markers. No private
operational channel exists; work outcomes still come only from durable state.
For `--web` without a fixed port, the launcher rewrites that argv once to pin a
reserved `--port`; it still opens no store.
The runtime-owned `--read-upgrade` reader supports an optional independently
versioned conditional environment exchange, preserving full v1 answers for old
peers. The launcher retains only its current successful answer and pre-read
repository change position per exact reader/runtime, journal, run, lineage and
recovery query. Each unchanged check makes one change-position request and reads
zero metadata, reducer values or event rows, regardless of journal length or a
fresh helper process. Full refresh samples the position before the projection;
a concurrent append therefore invalidates the next check. Unchanged checks
revalidate cached target identity and rollback retention locally, without
manufacturing durable facts. Errors discard conditional state; an unloadable
target still uses the healthy predecessor reader with the active query. The
launcher retains its filesystem/process-only boundary and polling cadence of
1 second idle or 250 ms pending, processing child exits and pending actions on
cached answers too. While the active run has a durably detected upgrade with no
prepared target, failure, yield request or handoff yet, the reader reports that
correlation as advisory `preparing`, and the launcher checks every 50 ms for at
most 600 checks per detection before returning to the idle cadence. Readers
that omit the field keep the ordinary cadence; operator shutdown ends any
pause. Legacy peers remain functional with full reads.

The launcher observes presentation stop/continue liveness so Ctrl-Z returns the
shell prompt and `fg` resumes only the presentation; the kernel keeps running.
Terminal restoration by the launcher is a fallback for abnormal termination,
never a second alternate-screen exit after a clean generation stop. A
generation that exits from the stop signal the launcher itself received is a
clean stop, and in `--plain` mode the launcher restores no terminal mode.
Automatic upgrades default on (`[upgrade] automatic = true`). The resident
kernel checks immediately and every 60 seconds independently of dispatch ticks.
It resolves the root manifest and Bun lock from a single authoritative base
branch commit through the forge, never from a feature branch, checkout pin or
stale tracking ref. A declared dependency selects pinned mode; unsupported or
inconsistent metadata is an attention failure. With no declaration (including
no root manifest), installed mode rereads the original public installation
pathname retained across handoffs. A launch from a source root in the dispatched
repository's Git common-directory topology selects source mode instead. That
eligibility and its initial packaged snapshot are frozen across successors. The
target is the forge-authoritative base commit, exported into private cache staging
without changing any operator or build worktree. A frozen-lockfile, script-free,
production-only Bun install of the root package's dependency closure supplies
dependencies, each resolved inside the export; development-only dependencies and
workspaces are not materialized. The completed immutable runtime records the
exact commit and follows ordinary cache retention and pruning. Source adoption
compares packaged contents and production-reachable dependency resolution rather
than version or commit: excluded-file advances do not hand off. Included shipped
documentation counts as packaged content.

A changed exact version (including a downgrade) is installed in isolation and
validated in the immutable cache before cutover. The operator's installation
and consuming dependency graph are untouched. Registry/lock/install/contract
failures retain the running generation and record repository attention. Failed
inputs are suppressed until their target metadata changes or an operator starts
a fresh launcher; unrelated base commits do not reset suppression.

The kernel records `dispatcher.upgrade-target-resolved` once per changed successful
target observation per run, including equal-content source advances. Repository
status exposes its mode, base and target SHA independently of the running commit
and earlier failure or handoff evidence. Identical polls append nothing.
A successor first validates configuration and the actual selected store without
starting repository work or terminal input/output. Provider compatibility evidence
chooses drain when sharing is safe and cutover otherwise. SQLite compares its
untouched catalog semantically (columns, indexes, keys and constraints) with target
requirements, accepting equivalent schemas built by guarded ALTER migrations; HTTP uses the live service's client
and protocol admission. Missing evidence chooses cutover. A target outside the hosted client overlap
window also requires cutover; target admission and successful protocol writes
are still mandatory. Cutover never makes a rejected target runnable. Successful durable
protocol writes are also required: a service that admits the client but rejects
a new yield fact fails preflight, leaving the predecessor active with target and
reason in repository attention. Failed targets are not retried every tick; a change in selected-store compatibility
evidence allows the normal target-check cadence to retry.

Local harvest suspends durably before repository lease release on handoff or
clean stop. The next generation resumes eligible native sessions with fresh
logical credentials, or records a reasoned `harvest.session.resume-fallback`
and starts fresh. Orderly suspension spends no recovery attempt; real crashes
retain recovery accounting.
A hosted harvest launch that is still preparing stops at its next boundary, and
teardown joins it before releasing the lease. A harvest that a dispatcher
launches never claims, renews or releases the repository lease on its own
behalf.

The predecessor serializes acceptance with ticks and launch admission, joins
repository-owned harvest and provisioning work, and records the exact local
executions, start time and deadline. While a prepared target is outstanding, the
predecessor also observes its durable yield request between ticks at a bounded
cadence, one reduced read per step, and attempts acceptance through the same
serialization. The observation carries no outcome, and ordinary tick cadence is
unchanged. Its terminal frontend removes and joins
input/render work before acknowledging terminal release. Only after that durable
acknowledgement and a successful repository lease claim may the successor draw
or consume input. After its yield request, the successor observes the durable
handoff, release and stop facts through the same reduced reads at a bounded
cadence: a finite fast window, then backoff to an ordinary 500 ms pause. No
pause is shorter than the last observation took, and operator abort ends the
pause. Takeover still requires every check and the atomic lease claim. Only the successor ticks, claims, runs janitor/harvest and
launches runners. Execution leases remain with existing local runners; remote
executions detach immediately. Their exact instances and recorded guest runtimes
are captured separately on `dispatcher.handoff-started.remoteBuilds`. This
authorization work survives local retirement completion and late attachment;
it never adds to local drain counts or delays predecessor exit. Recovery reads
only builds whose repository digest records an open execution, at most once per
build per tick; historical captures of ended executions add no build reads. Guests retain
their leases and heartbeats and request neutral relaunch after their current
phase completes. The successor re-attaches with refreshed guest bytes.

A draining predecessor supervises its captured local executions until they settle
or `policy.upgradeDrainSeconds` (900 seconds by default) elapses. The deadline
tracks accepted live policy changes relative to the original start. Remaining
local sessions suspend through the normal durable native-resume path before
process-group cleanup. Cutover uses this suspension path immediately and waits
for predecessor stop before takeover. Retirement completion records drained and
suspended counts separately from takeover. A successor reconstructs unfinished
retirement from execution leases and durable build facts after predecessor death.
An unrelated dispatcher taking the lease still causes ordinary supersession and
teardown.

At each completed phase boundary, a local or remote build runner compares its immutable
attach runtime with the accepted handoff target mirrored in its instance-scoped
build-log drain authorization. The comparison uses existing boundary facts and
adds no Store read. A mismatch records `execution.relaunch-requested` and exits
after normal phase completion, publication settlement and session cleanup.
Confirmed teardown records the neutral `relaunch` execution outcome; it consumes
no failure or no-progress allowance. The current repository lease holder
relaunches from durable state on its own immutable runtime, including after an
ownership gap. Equal or absent targets preserve normal execution. Remote guests
re-attach through the provider, which reinstalls the accepted generation’s archive
before launching the next execution. Deadline suspension applies only to local phases.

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

The journal records `dispatcher.target-prepared`, `dispatcher.yield-requested`,
`dispatcher.handoff-started`, `dispatcher.terminal-released`, `dispatcher.takeover`,
per-execution `dispatcher.drain-settled`, deadline changes and
`dispatcher.handoff-completed`, plus rollback and hold-clear facts, correlated by predecessor run, successor run,
launcher lineage, both runtimes and cached target. Legacy handoffs without a
mode mean cutover. Repository-following watch suppresses predecessor lease-loss
observations only for a matching recorded stop or reducer-validated successor
takeover, including while the predecessor drains. Handoff intent or release
without takeover retains loss attention on expiry; successor loss and upgrade
failure/rollback attention remain independent. The launcher first binds the runtime-owned journal transport to its persisted
repository record, so rejected configuration edits cannot redirect readers away
from the held run. It reads runtime-owned durable projections while generations overlap; it owns no store or operational authority and keeps each
live runtime reserved. Overlap requires explicit launcher and target capabilities; unsupported
targets fail safely with manual-restart attention. Operator stop wins and joins
all live children. Only the presentation owner installs terminal cleanup.
Its active input subscription maintains raw termios across retired generation
exits, including repeated handoffs, restart and rollback. Repair occurs on the
next maintenance turn (normally within 100 ms; event-loop stalls can delay it).
Maintenance stops before input release, job-control suspension or operator stop;
clean exit restores the shell's prior cooked tty state.
`[upgrade] automatic = false` disables target preparation; `--once`, origin
`--repository`, hosted cron and development hot rendering remain direct.

Cache publication is atomic after validation. Current, distinct previous,
explicitly held and live process-use entries survive pruning independently of
Store leases. Process-start identities distinguish PID reuse; uncertain
liveness retains code. Each cached Bun entry disables automatic installation
and pins a cache-owned neutral compiler config before evaluating JavaScript.
Autobuild compiler chains must remain inside the runtime. Third-party package
files, including development configs, remain exactly as installed.

- **build-runner** — one operating-system process per build; owns one pipeline
  execution end to end. The local implementation starts the process beside its
  Git worktree in its own POSIX session/process group and owns teardown of that
  complete group, including agent-tool grandchildren. Workspace execution is a
  substitutable capability, so a future sandbox provider can place both checkout
  and process elsewhere without the dispatcher spawning a local proxy; that
  provider owns equivalent complete-environment teardown. Per-build processes are deliberate: crash
  isolation, and the natural shape once builds run in remote sandboxes.
- **dispatcher** — watches the TicketSource for tickets passing the configured
  ready gate, claims, establishes the final conforming spec, chooses a short
  immutable build slug, provisions a workspace, and launches build-runners up
  to capacity, which counts builds holding a slot (§12). On process startup it attempts every current build for its
  repo, so re-running `ab dispatch` resumes durable work rather than only
  looking for new tickets. Every ordinary tick also completes queued dispatch
  records whose pre-run sequence was interrupted: it reconstructs a missing
  `build.created` from the immutable record (only records an older dispatcher
  left with an empty stream: new claims write it atomically with the record), executes only missing workspace,
  spec, and ticket-notification boundaries, and records each failed attempt as
  `dispatch.failed`. New claims do not seed merge consent or materialize
  historical auto-merge defaults; policy is sampled at readiness. Meanwhile,
  `dispatch.comment-posted` prevents retries from duplicating the ticket notice.
  It also owns observation back-pressure: settling
  outstanding recoverable harvest runs takes priority over starting new scans
  (§12). Cron-friendly.
  Before claiming, the dispatcher journals a repository-scoped preparation intent;
  a won claim, the selected creation slug and, when the build store attests keyed
  creation, the attempt's creation key are durable boundaries. Caught
  asset-copy, spec-authoring, naming, and build-creation failures return the ticket
  to configured Ready; a nonconforming spec goes to configured Triage. A bounded
  invocation stamps each intent with its work deadline; an attempt that deadline
  interrupted before `build.created`, with no failure or bounce recorded, is not a
  failure and is never returned to Ready: it is carried and resumed (§8.1).
  Recovery
  point-reads the selected slug and, for a keyed attempt, the canonical slug derived
  from the repository, selected slug and key: one matching record and atomic
  `build.created` retain ownership even if creation threw after committing or its
  response was lost.
  Unavailable or conflicting readback never authorizes release or a replacement
  build. Pending attempts retain the original failure, latest recovery error and
  retry deadline in the canonical repository reduced value; resolved attempts
  leave that value. Under repository ownership, each tick admits at most eight
  due recovery attempts, before intake and independently of capacity or intake
  settings, with a 30-second durable retry delay after recovery failure. Unresolved
  ticket identities remain withheld. An uncertain claim outcome or unrelated
  external ticket state, missing ticket/state, conflicting slug ownership, builds at
  both identities, or an unknown creation outcome (an unkeyed attempt on a store
  that allocates slugs, where absence is not evidence) terminates automatic
  recovery with an `abandoned` resolution and diagnostic reason. The
  ticket is left unchanged; an operator can leave it finished or cancelled, or
  inspect ownership and explicitly return it to Ready for another attempt. These
  cases stop provider polling and further durable diagnostic appends. The tick
  that records the abandonment reports one dispatcher diagnostic naming the
  ticket and attempt, whether the claim was confirmed or its provider outcome is
  unknown, and the recorded reason. If that tick fails for any reason, its
  failure error carries the diagnostics instead. Later ticks do not repeat it.
  The `abandoned` resolution event records whether the claim was confirmed, and
  default `ab watch` repository attention reports the same line once as it
  lands, whether or not its tick failed; a fresh watch does not replay
  historical abandonments.
  Recovery failures are
  reported without preventing janitor, lease sweep, or other dispatch recovery.
  This is not general process
  crash recovery. Confirmed Ready/Triage transitions settle idempotently, so a
  failed bounce comment does not return an invalid ticket to Ready.
- **harvest-runner** — one staged repository workflow (`scan → synthesize ⇄
  review → file`) under a repository lease; not a build and not a phase.
- **ingesters** — other outer-loop processes turning signals into proposals (§12).
- **operator UI** — UI process(es); see §14.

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
admission scan when intake is enabled. In bounded passes,
`ticketScanIntervalSeconds` also governs how often open ticket waits are checked
in Place 4 (`waits`, tracked via `waitsCheckedAt` in `dispatcher.pass-state`,
independent of intake); newly requested waits (`waitPending`) on woken builds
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

**Single-ticket start requests.** An operator can ask the running dispatcher,
local or hosted, to start one named ticket whether or not intake is on:
`ab start <ticket-id> [--priority manual|urgent|high|normal|low]`, the operator tool
`tickets.start {priority?}`, or HTTP `POST …/tickets/{id}/start` with an
optional `{priority}` body. The priority is the request's slot-admission tier
(§12 "Slot admission order") and defaults to `manual`. The request
canonicalizes the id through the configured source's `get` (refusing an
unknown ticket) and appends one human-attributed repository
`ticket.start-requested {ticket, priority, level?}` naming the canonical ref.
`priority` keeps its persisted `manual | urgent | normal` domain; a `high` or
`low` request writes `priority: normal` refined by `level`, which an older
reader drops and reads as a normal request. A pending
request with the same priority makes it a no-op; one with another priority is
updated by the new event, keeping the first request's sequence, so settlement
and cancellation still name one request. `ab start --cancel`
(`tickets.start {cancel: true}`, `POST …/tickets/{id}/start/cancel`), which
takes no priority, appends
`ticket.start-cancelled` for the pending request, and nothing when none is
pending. A reduced `ticketStarts` part of the repository read facts holds the
pending requests and the eight most recent settlements; a settlement or
cancellation applies only to the request sequence it names.

Each tick reads at most eight pending `manual` and `urgent` requests, and at
most eight `high`, `normal` and `low` requests shared by their passes, each in
tier order and then oldest first, and claims nothing else for them:
`manual` and `urgent` requests after node admission and before ordinary
intake. Each of `high`, `normal` and `low` runs inside ordinary intake just
before intake's first ready ticket at that level or below. A level that intake
does not reach runs after intake and the deferred parked admissions. So the
higher-level claims and the waiting work reserved in the same tick go first,
and each level's requests are claimed, oldest first, before its ready tickets.
A request a tick leaves unread is a barrier for that tick, set from the
pending requests when the tick starts: while one at level L is unread, nothing
below L is admitted (no ready-ticket claim, optimization attempt, parked leaf,
node or proposer), and L's own ready tickets wait too. L's waiting work keeps
its place ahead of L's claims, and higher levels are unaffected. The barrier
adds no reads; a later tick reads the request once the requests ahead of it
settle.
A bounded pass sets no barrier. Its start requests reserve slots only while
the pass can still evaluate them: every request it has evaluated and left
pending, plus as many unevaluated ones, in read order, as fit the time left
for admission or intake. Read order is tier order, then requests the previous
pass carried, in carried order, then oldest first. Waiting work turned away
only by an unevaluated request's reservation is deferred and decided again
after intake. Admission reads each request and claims it before reading the
next. An eligible request whose preparation won't fit before intake's reserve
has its admission journaled as a carried preparation, which the next pass
resumes first inside its floor (`early-starts` for urgent or manual starts,
`admission` for late starts), and the resume settles the request without
reading it again. A pass journals no more start admissions than the next pass
can begin resuming inside its floor admission window (`intakeAt − floorAt`);
it stops reading there. Requests a bounded pass doesn't evaluate are carried,
at most eight, in top-level `starts` on `dispatcher.pass-state` and read first
by the next pass, so a request is decided in the first pass that reads it and
honored by the end of the next. Bounded intake leaves every start-requested
ticket to admission.
Ordinary intake leaves a ticket with a pending non-`manual` request to the
start pass. A request settled without starting frees the slot that intake had
reserved for it. Each request belongs to one pass. With none pending a pass
reads nothing; otherwise it makes one targeted `get` per request. Every tier
bypasses intake off, and open-PR backpressure, without enabling intake for any
other ticket. A request whose ticket has an active build settles
`started` when that build was created after the request (its own claim whose
settlement was lost) and `already-building` otherwise; a ticket outside the
configured ready state settles `terminal` when it is done, resolved or rejected
and `not-ready` otherwise; a missing ticket settles `missing`. Dispatch labels
and the ready assignee are not applied, because the operator named the ticket.
The rest is admitted through the ordinary dispatch path in a targeted mode that
skips the ready listing, the scan checkpoint and the standing queue report but
keeps every gate: creation holds, profile conflicts, node targets, dependency
verdicts, the spec-standard quality gate and its bounce, the claim and its
preparation journal, capacity, repository pause, accounts and forge health.
A claimed build's level (§13) is the request's level for a non-`manual`
request and its ticket's level for a `manual` one; `manual` is admission-only
and never a build priority.
Outcomes are `started` with the slug, `invalid` for a bounce (with the missing
parts) or a profile conflict, `blocked` for unresolved blockers or an
unavailable target, and `claim-refused` for a refused claim. A pause, no free
slot, a creation hold, an in-flight preparation, a failed dependency read, a
ticket-source error or the tick budget leaves the request pending for the next
tick. Each settlement is one dispatcher `ticket.start-settled` carrying the
request's priority, after a journal refresh confirms the request is still
pending, and it is default watch attention. There is no force: capacity is
respected and nothing is preempted.
The claim itself proceeds only after a journal refresh confirms the request is
still pending, so a cancellation that lands while a pass is reading the ticket
prevents it. The stage measures capacity, for a wait and for an admission
alike, from the build facts the same tick's janitor, dispatch recovery, lease
sweep and mixed-version deferral check have already read, and the stage's own
deferral checks serve those reads too. A build is read again only when the tick skipped it,
or wrote to it after reading it, unless it is a leaf provisioning a runner,
which holds its slot whatever its state. So a pending request adds no per-build
read on a fresh dispatcher process or a long-lived one, and a write by another
process during the tick is seen on the next tick, as it is by intake. The
admission pass runs when that measurement shows a free slot in a request's
tier, or for a node or a blocked target not yet checked. A claim spends only
its own tier's slot: lower tiers already reserved it while it was pending.

Whether a ticket already has an active build is a per-ticket lookup, never a
build listing: one indexed work-build `{ticket}` query per candidate ref, the
ticket's own ref, its recorded migration pre-images (with a same-id probe in
each migrated-from source) and its projected hosted aliases, each hit checked
forward through the recorded migrations. Start requests and the ready scans of
intake and observation, which dedupe claimed-but-still-ready tickets, share it.

Hosted active builds may record a legacy ticket alias. Each janitor visit of an
open hosted build projects its canonical identity once in its life, with one
source read, at most 16 per tick; a build the dispatcher created records it at
claim time without a read. Identities are saved durably in an advisory
`ticket.identity-recorded`, which also releases builds that completed. A
projection that fails leaves the visit owed. Coverage is earned when one
janitor sweep drains under the current source and recorded migrations, and the
pass state keeps it while wake continuity holds. Matching is a
case-insensitive comparison over recorded and projected identities with no
source read. A hosted request is neither admitted nor settled as building, and
a hosted ready scan makes no claim and does not complete, while coverage is
missing or an owed build is unprojected.


### 3.4 The event log spine

Build processes append typed events to per-build logs; repository-scoped outer
workflows and operator settings append to a separate repository journal in the
same BuildStore. Consequences, by design:

- **State is a reduction of events.** Any state snapshot is a cache, never
  the source of truth. Resumability falls out.
- **Reducer snapshots are a cache the log regenerates, never an authority.**
  The store may keep, per scope (one build log or the repository journal) and
  reducer, that reducer's serialized state as of a cursor, keyed by scope,
  reducer, reducer version, and cursor, so a process with no hot memory loads
  it, reads only the newer events, and advances. A missing snapshot, one
  written by a different reducer version, or one ahead of the log is ignored
  and the state is rebuilt by full replay with identical results; stored
  cursors never decrease; deleting every snapshot changes no observable
  output. A store without snapshot storage behaves as if every snapshot were
  missing.
- **The UI layer is a subscriber** plus a command channel back. TUI, web —
  same adapter pattern. The shipped interactive terminal owns a supervised
  kernel child, and the BuildStore is their only changing-state boundary.
- **The audit trail is the log**, serialized.

The event vocabulary (§15) is deliberately designed early and carefully: it
is simultaneously the store schema, the kernel's I/O, the UI API, and the
resume format. A bad event schema calcifies.

## 4. Ontology

One name, used everywhere. Every noun lives in exactly one layer.

| Term | Meaning |
|---|---|
| **Operator** | The role driving Autobuild through `ab` or MCP, normally an agent; a human may also drive the interface directly |
| **Operator agent** | An external agent operating the builds the repository's dispatcher dispatches, guided by `ab-operate`; it adopts new builds while serving the role |
| **Human (maintainer)** | The person authorizing work and making human decisions; addressed as “you” in reader-facing prose |
| **Signal** | Raw input from the world — a Sentry issue, an observation |
| **Proposal** | A synthesized candidate ticket sitting in Triage, awaiting grooming |
| **Ticket** | A source record of kind `work` (default) or `node`, optionally targeting a same-source node; ordinary groomed work is dispatchable |
| **Node ticket** | A named integration point represented by a ticket of kind `node`; its integration build owns a branch collecting child work |
| **Build** | One ticket execution with a slug; either a work pipeline or an integration branch lifecycle; the unit the operator sees |
| **Integration build** | A node build that opens its branch without a runner or capacity charge, collects child work, verifies its complete head and merges under ordered policy (node consent by default) |
| **Slot** | One unit of a repository's `capacity`. A build holds one from admission until it waits on a human, another ticket, the forge or its children, or ends (§12 "What holds a slot") |
| **Harvest run** | One repository-scoped claimed observation snapshot and staged proposal workflow; never a build |
| **Phase** | A named stage of the build pipeline grammar (§5) |
| **Round** | One iteration inside a review loop |
| **Artifact** | A durable, versioned output: spec, plan, review, report, transcript |
| **Verdict** | Structured terminal outcome: reviews use `approve` \| `revise(findings)` \| `escalate(reason)`; agent verification uses `pass` \| `fail(report)` \| `skip(reason)` |
| **Finding** | One structured item inside a `revise` verdict (file refs, description, severity) |
| **Observation** | An out-of-scope discovery emitted mid-build: `followup` \| `refactor` \| `latent-bug` |
| **Escalation** | A parked request for external judgment from the operator agent or human, answerable from any UI |
| **Event** | An append-only log record; everything above leaves one |

Reserved-word discipline: **build** names the whole pipeline execution and
nothing else; the coding phase is **implement**.

### Naming propagation

A phase's name derives its skill, its events, and its artifact kind —
mechanically:

| Phase | Skill | Events | Artifact |
|---|---|---|---|
| `plan` | `/plan <build>` | `plan.started`, `plan.completed` | `plan` (rev N) |
| `plan-review` | `/plan-review <build>` | `plan-review.verdict` | `plan-review` (rev N) |
| `implement` | `/implement <build>` | `implement.completed` | diff + `implement-notes` |
| `code-review` | `/code-review <build>` | `code-review.verdict` | `code-review` (rev N) |
| `verify:acceptance` | `/verify-acceptance <build>` (repository-authored) | `verify.completed {step, outcome}` | `verify-report:acceptance` on pass/fail when present |
| `finalize` | `/finalize <build>` | `finalize.completed` | PR ref, summary |
| `reconcile` | `/reconcile <build>` | `reconcile.started`, `reconcile.prepared`, `reconcile.replayed`, `reconcile.publish-intended`, `reconcile.rewritten`, `reconcile.contended`, `reconcile.completed` | `reconcile-notes` + one replayed change |

Every phase skill takes **only the build slug**; everything else it needs
comes from the store via the `ab` CLI (§8).

Canonical skills installed into a repo carry the `ab-` namespace prefix
(§16.3), for example `/ab-plan` and `/ab-code-review`.

An **acceptance check** is a repository-owned agent verify step that runs the built software, exercises each acceptance criterion in the spec, attaches evidence, and returns a typed verdict. Every repository must configure one. It is not a test suite and leaves no test files behind.

Repository-authored extension skills use their own names, such as `/verify-acceptance`. This spec uses
the bare phase names throughout.

## 5. Pipeline grammar

Work builds retain the fixed grammar below. Integration builds instead follow
`spec → branch opening → collecting → complete → verify:* → authorization → merge → close`.
An optimization node (§13.1.1) follows
`spec → branch opening → starting measurement → (propose → collecting)* → complete → verify:* → authorization → merge → close`;
a plain node keeps the plain grammar.
Authorization follows ordered merge policy: nodes default to explicit consent,
while an auto rule authorizes a complete, verified candidate without a command.
Nodes never enter plan, implement, code-review or finalize; they enter
reconcile, and optimization nodes also enter `propose`. A node conflict uses
source-aware reconcile. Idle collecting nodes own no execution resources;
reconcile, verification and propose take a slot like any other runner work
(§12 "What holds a slot"). Empty nodes have no PR.

The **propose** phase is an optimization node's own agent phase. The
dispatcher requests it (`optimization.proposal-requested`) only when the node
is open with an accepted objective, has not stopped, has a starting
measurement under the current ruler, has no open request, and has fewer than
two consecutive empty proposals, and when its room is positive. Room is the
smaller of the free concurrency slots (`proposer.concurrency` minus attempts
queued or running) and the remaining attempts budget, and is zero once the
attempts or hours budget is spent. A paused, blocked or otherwise held node
is deferred instead. The request takes a slot ahead of ticket claims at the
node's level, like node reconcile and verification (§12 "Slot admission order"), and is re-checked against current state
before it is admitted. The session runs the `ab-propose` skill on the node
head's tree and ends with `ab propose <file>`, `ab propose --none <reason>` or
`ab escalate`; `ab done` and `ab verdict` are refused. The proposer only
deposits proposals: the dispatcher files each as an attempt ticket (§13.1.1).

```
spec → plan ⇄ plan-review → implement ⇄ code-review → verify:* → finalize (+ finalize:*)
```

Verification uses ordered stages. A string in `[verify].steps` is a singleton
stage; a nonempty array groups members that start together. Empty stages and
repeated names are errors. Plain string lists retain serial event sequences.
Every member resolves post-reconcile and clean-restack policy, approved selection/`always`, then
path applicability at stage entry. Only pass or skip satisfies a member. The
next stage, or finalize after the last, waits for every member to pass or skip.
On a normal stage transition the runner drains agent turns before stage-local
shutdown: a terminal may precede trailing artifacts, transcript deposit and
`session.ended`. Parent shutdown and session budgets still interrupt this drain;
fail-fast retains immediate whole-execution cancellation. A member's session is
ended once its step has an outcome, before the next stage or finalize starts.
When the adapter yields no endable handle or transcript after the terminal, the
runner ends it `reclaimed` rather than leaving it open; any agent phase whose
terminal is durable closes its bracket the same way.

By default a failure lets all siblings finish; the settled stage routes once
with every failed report, and no later stage runs. `failFast = true` on either
step kind instead cancels members without outcomes, preserving existing
outcomes. The kernel records `verify.cancelled {step, attempt, cause: {step}}`.
Cancellation is neither a pass nor a failure. It ends the entire build execution
through its existing process-group or environment supervisor; a replacement
execution resumes before implement can start. This opt-in teardown/relaunch cost
avoids per-member process groups and ensures cancelled descendants cannot keep
writing to the shared workspace, including after a crash.

An agent escalation holds its own member while siblings continue. The barrier
waits for the answer and that member's rerun, unless fail-fast cancels it.
Cancellation supersedes only that exact verifier occurrence's agent escalations,
including late raises and answers. They stay in history but no longer block,
route guidance, reset budgets, revise the spec or request abort. Answer commands
reject a superseded escalation as stale. Unrelated escalations retain authority.

All members of a cycle share one monotonic attempt. A failed cycle spends one
`maxVerifyAttempts` unit regardless of its failure count. Restart preserves
outcomes and reruns members without outcomes at that same attempt, with
independent agent contexts under `$AB_CONTEXT_DIR` in the shared workspace.
Integration nodes use the same barriers with exact head, parent and restack
identity; their failed-cycle attention is published only after settlement.

The grammar is fixed — an opinionated skeleton, not a generic workflow
engine. Exactly two extension points:

- **`verify:*`** — ordered stages of configurable verifiers, declared in
  per-repo config. Two subtypes: *check* (deterministic command; pass/fail is
  its exit code) and *agent-verify* (an agent run with a `pass|fail|skip`
  verdict schema). The durable outcomes are `pass`, `fail(report)`, and
  `skipped(reason)`. A failure routes back to `implement` with the report,
  re-entering the code loop. A skip requires a human-readable reason,
  satisfies only that step for the current cycle, and consumes no failure
  budget — it is neither passing evidence nor a failure, and it never hides
  another step's failure. A skip is produced either by an agent verifier's
  explicit verdict or by the kernel, when the approved plan did not select an
  optional step or a configured path-applicability rule excludes it (§16.1).
- **`finalize:*`** — optional ordered post-steps (release notes, changelog,
  publishing, ticket linking). Each configured step is either a deterministic
  command check with no agent session or an agent running an exact skill.
  Independent and failure-tolerant: a failed post-step files an observation;
  it never kills a green build. A step that produces repository content
  selects and commits its files locally and must finish with a clean worktree.
  The runner verifies that the last durably published head remains an ancestor,
  then regular-pushes the new head and checkpoints it on
  `finalize.step-completed`. An unchanged head creates and pushes no commit;
  Git or publication failure is the ordinary failed-step observation, never a
  reason to rewrite history or fail the green build.

Everything else — phase order, the two review loops, escalation semantics —
is kernel-hard-coded. That is what keeps the system inspectable.

`spec` is *not* a phase; it is satisfied at or before dispatch (§6). After
`finalize`, the build enters a post-PR epilogue owned by the dispatcher's
janitor duty (§15.7): a conflicted PR triggers the `reconcile` phase —
kernel-prepared single-change replay onto a frozen refreshed base, with agent
conflict resolution and the captured post-reconcile `verify:*` policy — repeating
until merge or close.

Leaf branches are collapsed into one build change and restacked onto the frozen
target branch's current head at verify entry, before any verifier or exclusion.
This is kernel work within the fixed grammar, not another phase. A verify failure
returns to implementation; its new commits append to the canonical change, and
the next approved cycle collapses and restacks again. A build resuming from a
ticket wait (§11 "Ticket waits") first restacks onto the target's current head
when the target moved, so the resumed phase sees the merged blockers. When the
wait was declared in `verify:*` or `finalize`, a clean wait-resume restack opens
a new verification cycle: verification re-runs from the first step on the
restacked base, and earlier results satisfy neither finalize nor landing. While
waiting to merge after finalize and its post-steps, an observed target move
also schedules a restack.
For a node-targeted leaf, published finalize-step commits also schedule one
waiting restack, even when the target SHA is unchanged, so guarded merge
preserves one canonical build identity.
Clean awaiting-merge restacks retain existing verification when build-owned config is
unchanged (§16.1), including when replay replaces the pin commit's ancestry,
unless the clean-restack policy (§16.2) opts steps in for a root-targeting
leaf. Then the completion opens a fresh cycle: opted-in steps re-run on the
restacked head and the rest record policy skips.
Conflicts use reconcile and its captured post-reconcile policy. A conflict before initial verification,
including one at a wait resume, cannot skip initial checks through that policy.


## 6. The spec

Two things wear the name:

### 6.1 The spec standard

A reference document defining "buildable": what/why not how, acceptance
criteria, explicit out-of-scope, evidence links — plus sizing guidance:
fewer, larger tickets, each small enough for one implement session to finish,
split only at clean seams into a wide blocker graph so independent tickets
build in parallel. It is a shared resource
cited by **every ticket-producing surface** — `/spec`, `harvest`, every
`ingest:*`, and `dispatch`. An ingester's proposal is a spec written to the
same standard with weaker evidence.

### 6.2 The /spec skill

The human-interactive, conversational surface over the standard. It takes
a ticket rather than a build slug, because it runs before a build exists:

- `/spec` (no args) — design a feature through conversation, spec-first; on
  completion it creates the ticket via the TicketSource.
- `/spec <ticket>` — flesh out a thin existing ticket into conforming shape,
  then sync the body back through the TicketSource so unrelated metadata
  remains untouched.

### 6.3 The spec artifact

The **contract artifact of a build**: kind `spec`, revision 0, sole input to
`plan`. Pre-build, the spec lives in the ticket body; **dispatch imports it**
(`spec.imported`) or, for thin-but-groomed tickets, authors one via a
non-interactive agent pass (`spec.authored`). Three production paths, one
artifact: human-led via `/spec`, dispatch-authored, ingester-shaped.

**Dispatch quality gate:** if a Ready ticket cannot be expanded into a
conforming spec, dispatch bounces it back to Triage with a comment citing
the standard — moving failure to the cheapest point instead of launching a
build that will thrash and escalate.

**Build identity at dispatch:** once the final conforming spec is in hand,
the selected runtime may propose a short kebab-case slug from its substance.
Judgment proposes; the dispatcher validates the proposal under a hard
deadline. A missing capability, invalid output, error, or timeout falls back
to a deterministic title-derived name, so a failed proposal never prevents
build creation. The dispatcher then deduplicates the base with `-2`, `-3`, …
suffixes against the store and, when the forge can answer, against `ab/` or
`ab-node/` build branches already on the remote, so a build never takes a
branch another store owns. When the workspace provider creates branches in
the dispatcher's local checkout, a candidate whose branch already exists
there locally is skipped the same way, so a stale local branch left by an
earlier build never becomes a new build's branch. That check is not best
effort: if a remote or local branch lookup fails, or the base and its `-2` … `-100` candidates are all taken, the
claim fails at the naming stage, no build is created, and the ticket returns
to configured Ready under the dispatcher's preparation recovery contract
(§3.3). The slug and its `ab/<slug>` (or `ab-node/<slug>` for a node) branch
are recorded once and never renamed.

**Immutability:** the spec cannot change during a build except through the
explicit operator revision protocol (leaf escalation, a settled leaf's reopen
(§15.7), or the node exception below). Every downstream reviewer approves
conformance *to it*; a drifting spec silently converts approvals into
approvals-of-something-else. A phase discovering the spec itself is wrong
raises an `escalation`; the operator agent or a human answers with
`ab answer --revise-spec` (or `--revise-spec-from-ticket`), the spec gets
rev N+1, and the leaf restarts
from `plan` (cheap — downstream was invalidated anyway).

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

Caught preparation failures before an established build follow the durable
claim recovery contract in §5; incomplete hosted snapshots never launch a build.

**Ticket assets are frozen with the spec.** Claiming a ticket pins the
ticket's current assets (§7.1.3) into the build the same way the spec becomes
revision 0: `build.created.assets` lists exactly which `(kind, name, revision)`
the build sees, omitted when the ticket has none. The set is sampled
immediately after the claim succeeds and before spec authoring, and it is
written atomically with the build record (`createBuild` takes the initial
`build.created` event), so an edit made while a spec is being authored, or a
crash between the two writes, can never change or lose the pin; interrupted
dispatch recovery re-reads it from the log. Attaching, replacing, or removing
an asset afterwards leaves the running build alone, because a build reads its
assets by pinned revision, never "latest". `ab ticket attach` and `asset rm`
warn when the ticket has an active build. Revising the spec **from the ticket**
(`ab answer --revise-spec-from-ticket`) re-pins the ticket's then-current
assets together with its body, as `spec.revised.assets` (present, possibly
empty, means "re-pin to this set"); the set is sampled once, when the body is
read, and recorded on the `escalation.answered` authorization too, so a retry
after a crash publishes the originally authorized set. Revising from a supplied
body file leaves the pinned assets unchanged. The one case this cannot cover is
a record an older dispatcher created with an empty stream: recovery can only
sample the ticket's current assets for it.

For hosted tickets, exact sampled revisions are copied into immutable repository
artifacts in the destination build store before pins are published. Pins carry
explicit manifest references; bounded binary chunks preserve files and empty
directories without contacting the ticket service during build reads. Original
ticket revision numbers are preserved. Old pins without snapshot references
continue reading their existing ticket rows.

## 7. The build store

The pilot's repo-bloat and no-observability problems share one root cause:
the repo did double duty as workspace and database. This design splits the
roles:

- **Workspace** — the sandbox/worktree. Scratch by construction: the working
  tree plus the gitignored `.ab/` dir agents use as working memory during a
  phase (§8.3). Disposable.
- **Build store** — the durable home of everything else, one logical place
  whether builds run locally or in ten remote sandboxes.

### 7.1 Data model

```
builds       id/slug, ticket ref, repo, branch, status (derived), created/updated,
             runner lease + heartbeat; independent node writer lease
             (mutable liveness columns — §15.2.6, never events)
events       build_id, seq, timestamp, actor, type, payload (JSON)   — append-only
artifacts    build_id, kind, revision, blobRef, metadata
repo_streams repo, created/updated, lease + heartbeat, bounded tick observation
repo_events  repo, seq, timestamp, actor, type, payload (JSON) — append-only
repo_artifacts repo, kind, revision, blobRef, metadata
ticket_assets repo, ticket_id, kind, name, revision, layout, manifest (JSON), size,
             removed, created — one row per revision
```

#### 7.1.1 Operator sessions (the third resource kind)

An operator session is durable orchestrator-conversation state — a record keyed
by repository and session owner (the human account stored in `operator`), hosted-only. It is neither a build nor a
repository fact: folding it into the build streams would leak conversation
facts into the build reducer, and folding it into the repository journal would
mix one session owner's chat with dispatcher and harvest history that every process
reads. The store's data model therefore gains a third resource family with the
same shape as the other two:

```
sessions          id (os_…), repo, operator, title?, created/updated
session_events    session_id, seq, timestamp, actor, type, payload (JSON) — append-only
session_artifacts session_id, kind, revision, blobRef, metadata
```

The record carries only identity and timestamps; everything else — status
(`idle | running | suspended | awaiting-approval | archived`), the open turn,
the pending approval, wake settings, wake cursors, the turn list — is a
reduction of the session's own event log (a pure reducer, never a column).
The session event catalog is closed and validated separately from the build
and repository catalogs, so no build reducer can interpret session facts, and
per-session sequencing is independent. The stream primitive's scope vocabulary
gains `{kind: "session"}` with the session id as its reference, so every
turn's content is one session-scoped stream. Local installs never create
sessions: local adapters implement the contract uniformly, and the operator
API (§14) is the only creation surface.

Schema requirements (the exact DDL is not design-critical): simple,
normalized, defined once, with a local embedded target and a remote
server-database target. Blobs are content-addressed (sha256) behind a narrow
`BlobStore` adapter (`put(hash, bytes)`, `get(hash)`): a plain directory
locally; remotely any object store — always an adapter, never an assumption.
The database stores refs, never bulk content. The design lives in the data
model and event vocabulary (§15); the schema should stay boring.

Transcripts are an artifact kind (`transcript`) with metadata: phase, round,
role, runner, model, token counts. This one decision produces the analysis
corpus — prompt improvement, evals against the build skills, replay — as a
query rather than a project.

Reading session events uses the same contract shape as stream reads (§7.6):
cursor-based, returning events with `seq` strictly greater than `sinceSeq`
(default 0) in increasing sequence order, and an optional bounded wait —
`waitSeconds` in whole seconds — that returns as soon as an event lands and
no later than the §7.6 bound, with a `waitSeconds` above 30 clamping to 30
exactly as stream reads do. One asymmetry is deliberate: an event log has no
closed state, so a session-event read wakes only on an appended event or the
clamped deadline, never on a close. Every store adapter enforces the same
rules, so a poll loop cannot drift between stream and session-event reads;
over the remote protocol the read is
`GET /sessions/{id}/events?since={n}&wait={n}`, parsed exactly like the
stream read's ([docs/remote-store-protocol.md](docs/remote-store-protocol.md),
§5).

#### 7.1.2 The embedded orchestrator (turns)

The operator is always an external agent: a coding-agent harness at the
repository root using the `ab` CLI, or an agent connected through MCP and the
operator tools. The canonical `ab-operate` skill describes that role. Autobuild
never hosts or starts it. The embedded turn runner was abandoned and removed.

The hosted service records sessions, messages, explicit wake settings, approval
answers and archives as durable facts only. Message, wake and approval writes
return `{ok:true}` without turn or stream ids. New sessions receive only
`session.created`; wake settings are written explicitly, never inherited from
repository config. Neither HTTP writes nor origin-mode dispatcher ticks start,
resume or reap turns, execute approved calls, or close historical streams.
External harnesses own their conversation, scheduling, concurrency and approvals.

Historical turn events, approvals, wake cursors and session-scoped streams remain
valid and readable under §7.1.1 and §7.6. Answering a matching pending approval
clears that approval but does not resume its suspended turn or change its stream.
The operator API does not expose raw turn-event append. No migration deletes
historical events or changes their reduction.

`[orchestrator].enabled` and `[orchestrator.sandbox]` retain the externally driven
sandbox tools, credential isolation, archive cleanup and dispatcher idle
settlement. New config rejects the removed `model`, `invocationBudgetSeconds`,
`approvals` and repository-default `wake` keys. Immutable historical effective
config artifacts discard only those obsolete keys during validation; stored
bytes are unchanged and other unknown or malformed settings still fail. An
unset `enabled` resolves per host: enabled when a hosted deployment serves the
project, disabled for local `ab mcp`, dispatch and init; an explicit value wins.

#### 7.1.3 Ticket assets

A **ticket asset** is a named, versioned bundle of files attached to a ticket —
a design export, a reference screenshot, a sample payload — that shapes a change
but belongs outside the repository, where it would go stale once the change ships. It is keyed by
`(repo, ticketId, kind, name)` and works identically whichever ticket source is
configured. It is a fourth resource family beside builds, repository journals,
and sessions, but a deliberately thin one: no event log, because nothing here
needs reduction, and no retention pruning, because assets live as long as the
ticket's other durable data and never expire on their own.

Hosted ticket assets live in the ticket service's repository-keyed storage,
regardless of where builds run or which BuildStore is selected. File tickets use
native portable storage composed with legacy BuildStore attachments; Linear
and GitHub tickets retain BuildStore storage. Existing service assets need no migration;
old local hosted-ticket attachments are not moved or used as a fallback.

Each put creates a new increasing **revision**; earlier revisions stay retrievable.
Adapters normally start at 0. Native file assets reserve revisions from
1,000,000,000 upward so explicit reads of old BuildStore revisions remain
unambiguous when native and legacy assets are composed.
An asset is a `file` (exactly one file) or a `tree` (a folder: its root is
implicit, so a tree with zero entries is a valid empty folder). The manifest is
a list of entries — `file` entries with size and content address, and `dir`
entries so empty directories survive. File bytes live in the `BlobStore`; the
database holds only the manifest, the same rule as artifacts. **Removal is a
tombstone**: a row taking the next revision number with an empty manifest. The
latest row decides liveness, so the default read and list skip a removed asset,
while an explicit earlier revision stays readable — a build that pinned revision
N keeps retrieving it. Re-attaching after a removal takes the next revision, so
revision numbers may skip the tombstone.

Every adapter runs one shared validator before any write. `kind` and `name` are
`[A-Za-z0-9._-]+` and at most 64 characters, so they are safe to print in a
command line. Entry paths are relative, `/`-separated, with no empty, `.`, or
`..` segment, at most 256 bytes each and 128 per segment, with no duplicates and
no file as an ancestor of another entry. A revision holds at most 1000 entries
(files plus directories) and **25 MiB** of file bytes; a larger put is refused
with an error that names the limit, and nothing is stored. A remote deployment
may advertise a lower effective limit (§7.2): a platform that rejects oversized
request bodies before application code runs cannot rely on server-side
validation alone, so the client enforces the advertised limit before uploading.

### 7.2 Interface and adapters

Deliberately narrow: build runners need `append(event)`, `putArtifact`,
`getArtifact`, `getEvents(since)`; operator UIs add `listBuilds`, `listOpenBuilds`,
`subscribe`.
A build stream also exposes `appendIfCurrent(expectedSeq, event)`: one atomic
compare-and-append that returns no event when the stream has advanced. It is a
narrow coordination primitive for deterministic event-log deduplication under
concurrent processors; the event stream remains authoritative, with no
snapshot or side ledger. Sequence 0 names an empty stream, candidates receive
ordinary event validation, unknown builds reject, and a comparison miss leaves
the log and build timestamps untouched. The repository journal exposes the
same primitive as `appendRepoIfCurrent(repo, expectedSeq, event)`, and a
session log as `appendSessionEventIfCurrent`; the operator sandbox service
records a background attempt's outcome through the repository form so that
exactly one process records it.
Node branch writers use separate `claimNodeWriter`, `renewNodeWriter`, and
`releaseNodeWriter` operations. Claim permits an absent, expired, or same-holder
lease; renewal requires the same unexpired holder, and release is holder-checked.
The memory, SQLite, Postgres, and HTTP stores enforce the same contract. These
leases neither grant nor renew runner authority. Delegated execution credentials
cannot acquire node writer authority. The active operation remains a durable
build-stream reservation across expiry, not mutable lease data.

The same contract has repository-scoped `ensureRepo`, event/artifact deposit
and read methods, plus a repository lease. Ticket assets (§7.1) add
`putTicketAsset`, `getTicketAsset` (latest live revision, or an explicit
revision), `listTicketAssets` (summaries without manifests: the latest live
revision per kind and name, or every real revision), `removeTicketAsset`, and
`ticketAssetLimits(repo)`, the effective ceilings the store accepts. Scoped
build and session handles reject all of them. Before execution, a runner obtains
an interface-enforced handle scoped to exactly its build. Own-build records,
stream, artifacts, lease, and subscription remain available; another build,
collection/admin operations, nested foreign scope, and every repository-journal
operation reject. The one ticket-asset read a build handle keeps is
`getPinnedTicketAsset(slug, kind, name, rev?)`: the asset as that build froze it
(the latest pinned revision, or any revision the build ever pinned), found by
reducing the build's own events and then reading that exact revision. It needs
no lease, so it answers for a finished build, and remote build tokens reach it
through `GET /builds/:slug/ticket-assets`. `createBuild` optionally takes the
build's initial `build.created` event and appends it as seq 1 in the same atomic
step as the record on every adapter. This guard applies identically to every adapter; remote tokens
carry the same authority over the wire as defense in depth rather than creating
it.

Repository change positions are ordered, so the contract answers two
cross-build questions at a cost proportional to the answer.
`listBuildsChangedSince(repo, position)` returns the builds whose latest change
position is greater than `position`, ascending by position, each once at its
latest position, together with the repository head read in the same snapshot.
It reads no event rows, and with nothing changed it does constant work.
`listBuildsPage(repo, { cursor?, limit?, kind?, outcome?, activeSince? })`
returns one page of builds newest first by creation (slug descending breaks
ties), with records identical to `listBuildsForRepo` and an opaque,
adapter-issued `next` cursor that continues only a request with the same
filters. The optional filters are `kind` (`leaf` or `node`), `outcome: merged`
and `activeSince` (an ISO instant with a zone). Each is answered from per-build
listing facts written in the same transaction as the write that changes them,
never from events or reduced values: `node` from `build.created`'s kind (any
other kind is a leaf), merged from the latest `build.completed` and cleared by
`build.reopened`, and a mirror of the build's `updatedAt`, which every write
bumps. A `kind` or `outcome` page is the filtered subsequence of the creation
order. An `activeSince` page holds builds whose `updatedAt` is at or after it,
ordered by `updatedAt` then slug, both descending, with an `(updatedAt, slug)`
cursor. A span never ends later than its build's latest event, so the matches
are a superset of builds whose span overlaps the window. Because `updatedAt`
moves, a build written between two page requests can appear twice in one
traversal or be skipped once; consumers dedupe by slug. Every filter
combination is one bounded range scan: a page reads at most `limit + 1`
listing entries whatever the build count or the number of matches. Limits run
from 1 to 100 (default 25). Malformed positions, cursors, filters and limits
reject, as does a cursor issued for the other order. Unknown repositories
answer empty without creating state. A remote server that cannot filter
fails a filtered request with `BuildFeedUnsupportedError`; the client never
filters an unfiltered page itself.
`listMergedBuildsPage(repo, { since?, until?, cursor?, limit? })` returns one
page of merged builds, most recently merged first (merge time, then slug, both
descending). Each item is the build record with four more listing facts, each
written in the same transaction as the event that changes it: `mergedAt`, the
latest `build.completed`'s `ts` when merged (a non-merged completion or
`build.reopened` clears it, and no later write moves it); `pr`, number and url
from the latest `pr.opened` or `finalize.completed`; `target`, from
`build.created`, replaced on a node by each `node.parent-accepted`'s
`next.target`; and `kind`. `since` is inclusive and `until` exclusive, both ISO
instants with a zone on merge time, and the merge-order cursor continues only a
request with the same window. A page is one bounded range scan of a merge-time
index: at most `limit + 1` entries, zero event rows and zero reduced values,
whatever the build count, a build's log length or the writes after its merge.
A database that predates these facts gains them in one migration that
backfills every row from its latest relevant events; no read path backfills.
An invalid window, cursor or limit rejects. A remote server without the route
answers `BuildFeedUnsupportedError`; the client never lists builds or reads
events instead. Scoped build and session handles reject all three methods. The
feed is what derived reducers advance by (§7.7).

The store also keeps a wake index, which says which builds need the
dispatcher's attention without reading events. Every build event type is
classified **wake** or **quiet** in one exhaustive table
(`packages/core/src/events/wake.ts`); adding a type without classifying it
fails type checking. Quiet types are visit bookkeeping that needs no
follow-up: `target.distance`, `node.poll-checked`,
`build.janitor-attempt-failed`, `build.janitor-failing`,
`build.janitor-escalated`, `build.janitor-recovered` and
`observation.recorded`. Every other type wakes, `session.ended` and
`session.suspended` included, and so does a type the store does not
recognize. Repository events default the other way: only the listed types
that unblock dispatch wake (`dispatcher.pause-set`, `dispatcher.intake-set`,
`dispatcher.auto-merge-default-set`, `dispatcher.config-reloaded`,
`dispatcher.handoff-completed`, `dispatcher.runtime-rolled-back`,
`dispatcher.rollback-hold-cleared`, `dispatcher.open-pr-backpressure-cleared`
and the `account.credentials-recovered`, `dispatcher.forge-recovered`,
`dispatcher.ticket-source-recovered` and `dispatcher.kernel-git-recovered`
recoveries); an unrecognized repository type is quiet. Build creation and a
wake build event advance the repository change position once more and record
the new position as the build's **wake position**, also raising its change
position to it; a wake repository event does the same without a build. The
greatest wake position is the repository's **wake head**. Wake positions share
the change positions' space and order, and the SQL adapters keep them with
triggers in the writing transaction, so a write by an older or newer binary
keeps them exact. When a store first gains the index, each existing build's
wake position is its change position if its latest event (or, with no events,
its creation) is a wake type, else 0, and the head is the greatest of them;
the change counter does not move. `listBuildsChangedSince(repo, position,
{ wake: true })` answers the same shape from wake positions and the wake head,
and `getRepoWakeHead(repo)` reads the head alone.

**Local wake.** A watch-mode dispatcher on a local store reads the wake head
before each tick. While it sleeps after a successful tick, it rereads the head
once a second and starts the next tick early when the head differs. The sleep
never exceeds the tick interval, a failed tick keeps the plain interval, and a
dispatcher on a remote store makes no read while it sleeps.

`listWorkBuilds(repo, query?)` lists the **work builds**: every open build,
plus each completed build that still owes a duty, which is
`workspace-release` (merged with a workspace never released),
`attachment-reclaim` (a hosted PR attachment not yet reclaimed, kept as keyed
pending rows so out-of-order reclaims settle exactly), `attempt-rejection` (a
settled, unaccepted attempt whose ticket rejection is still owed, also keyed
by proposal), `execution` (a started execution instance not yet ended) or
`integration-audit` (a kernel landing whose audit is pending). Each entry
carries its wake position, its duties in that order, its due time and the
forge mapping fields. The due time is the earliest of four components: the
janitor backoff (the latest failure's `nextAttemptAt`, cleared by recovery or
by the first abort), the execution lease's expiry while a holder is recorded,
the instant an optimization node's active hours reach `maxHours`, and a
node's idle poll. The idle poll follows the checkpoint rule: it is the
earliest of the first command-kind event after the latest `node.poll-checked`,
the instant the node's observation map last diverged from the checkpoint's
(observations compare by canonical payload, so reordered keys and reverted
values are not changes), and `max(checkedAt + nodeIdlePollSeconds,
unchangedSince + nodeIdleAfterSeconds)`; a node with no checkpoint is due from
creation. Active-mode cadence is not a due time, because it only spaces work
the dispatcher already does. The optimization component reads the node's
`OptimizationState`, persisted on its index row and folded by the reducer's
own fold inside the append transaction, so reads never fold. Every writer
records the node's latest fold-type seq by trigger; only a current binary
folds, so after an older binary's writes the next current write folds exactly
the missing rows once, and a state saved by a lower reducer version is folded
again once from the start. The migration folds work nodes' state once. The
mapping fields follow the latest fact that sets each one. The PR number comes
from `pr.opened` or `finalize.completed`. The head SHA comes from those, from
`publication.requested` and `node.opened`, and from every fact that moves a
published head as the build reducer moves the PR head: `node.rewritten`,
`restack.completed`, `restack.rewritten` and `reconcile.rewritten` (their
observed head when recorded) and a leaf's `reconcile.completed`. The target
branch comes from `build.created`'s base branch, a node's
`node.parent-accepted` (its next branch), and the target moves. Three more
keys serve webhook mapping (§8.10) and are not answer fields: the build's own
branch and its claimed ticket `{source, id}`, both copied from the build
record at creation, and its **published SHAs**, every SHA the kernel
published for it (`publication.requested` and `node.opened` SHAs and
`node.rewritten` heads, lower-cased). Published SHAs are kept for the build's
life, one row per distinct SHA, and deleted with the build; each row carries a
work flag that follows the build's work membership, so the lookup index holds
only work builds. `query` takes at most one of `dueBy` (an instant: the work
builds due at or before it, ascending by due time then slug), `prNumber`,
`headSha` or `targetBranch` (forge lookups), `branch`, `ticket` or
`publishedSha` (webhook lookups); with none it lists every work build by
slug. Each read is one index range over work builds only: it reads
no event rows, and its cost follows the entries it answers, never the number
of finished builds or a log's length. Malformed queries reject, unknown
repositories answer empty, and scoped handles reject both methods. The shared
contract (`packages/core/src/store/contract-wake.ts`) runs every case on
every adapter, and the in-memory read and write budgets prove the bounds.
The SQL adapters keep these facts in versioned triggers. Trigger version 2
added the webhook keys; upgrading from version 1 fills them once inside the
migration, from the build records and the three publication types, and never
on a read path.

`listWorkBuilds` also takes one duty filter, each a range of its own partial
index whose cost is the builds it answers:

| Key | Answers | Kept from |
|---|---|---|
| `execution: true` | builds with an open execution, completed ones included | the `execution` duty |
| `ticketWait: true` | work builds with a requested ticket wait not yet entered or refused, or an entered one not yet ended | `wait.*`, `escalation.answered` (the wait's escalation) and `escalation.raised` with `policyCause: wait-unresolvable`, as the build digest folds `waitPending` and `ticketWait` |
| `node: true` | open node builds | `build.created` kind |
| `openPr: true` | open builds whose latest PR fact (`pr.opened`, `finalize.completed`, `pr.conflicted` set it, `pr.merged`, `pr.closed` clear it) leaves a PR open and that target no node | the PR facts and the current node target: `build.created`'s `target.build`, moved by a node's `node.parent-accepted` |
| `slotCandidates: rules` | every open build without an idle slot verdict recorded under `rules`, each with its current `changePosition` | `recordSlotIdle` |

`openPr` is a superset of the root PRs open-PR backpressure counts (an aborted
build or a held PR stays listed); callers confirm from build facts.
Execution settlement reads `execution`, ticket waits read `ticketWait`, and
the lease sweep reads `dueBy` for lease due times.

**Idle slot verdicts.** Whether a build holds or requests a capacity slot is a
function of its whole reduced state, so no trigger keeps it. Instead
`recordSlotIdle(repo, slug, { position, rules })` caches a dispatcher's
decision: as of change position `position`, under slot rules version `rules`
(a token matching `[A-Za-z0-9._:-]{1,64}`), the build holds no slot, requests
none and its slot state reads no clock or lease. It records only while the
build is open and its change position is exactly `position`, and answers
whether it did. It is not an event: it moves no change position, wake head or
`updatedAt`, and every later move of the build's change position (an event,
quiet ones included) erases it, by trigger on the SQL adapters. The caller
must decide from facts covering every event at or before `position`, and must
never record a holder, a waiter or a time-dependent node. `slotCandidates`
therefore always contains every holder and waiter; in steady state it is
those, time-dependent nodes, and builds written since their verdict. A cold
store or a new rules version lists every open build once, which is the
computed-once rule keyed by build, change position and rules. Both SQL
adapters read it as three disjoint ranges of the `(repo, slot_idle_rules,
slug)` index (no verdict, rules before and after the queried rules), never a
`<>` that would scan the builds recorded idle under the queried rules.

`listRelatedBuilds(repo, { childrenOf: node } | { ticketId: id })` answers
`{ slug }[]` by slug, settled builds included, and also reads no event rows:
`childrenOf` lists every build whose `build.created` target or either side of
a `node.parent-requested` / `node.parent-accepted` named the node, the build
digest's `nodeTargets` rule, insert-only, so an optimization node's attempts
are its children; `ticketId` lists every build created for that ticket id, as
recorded in `builds.ticket` at creation, before any read projection or ticket
migration. The SQL adapters keep these facts as columns of the wake index row
(`wait_pending`, `wait_id`, `wait_escalation`, `pr_live`, `node_target`,
`ticket_id`, `slot_idle_rules`) and the `build_node_targets` table, all by
trigger. The trigger version is 3. A store whose index predates them gains
the columns and table once, under the migration lock, backfilled from the
type-filtered events and `builds.ticket` when upgrading from v1 or upstream
v2. Upstream branch, source-qualified ticket and published-SHA facts remain
intact, with `build_dispatch_ticket` retained for work tickets and
`build_dispatch_related_ticket` for all-generation ticket ids. Wake positions,
duties and due times are untouched and verdicts start empty. Version-1 and
version-2 binaries leave version-3 triggers in place, so their writes keep the
new facts exact.

**Readiness head and ever-node fact.** `getRepoReadiness(repo)` answers
`{ head, everNode }` with one keyed row read and zero event rows. `head` is a
canonical unsigned decimal count, advancing by exactly one per appended
`node.writer-settled`, `node.opened`, `node.contribution-recorded`, `pr.closed`,
`pr.merged`, `build.completed` or `build.aborted` fact, the digest's
`readinessChangeSeq` list. Equal heads mean no build's readiness fingerprint
changed, project deletion aside. `everNode` becomes true once any build is
created with `kind: 'node'` and never clears; deferred, completed and aborted
nodes count. An unknown repository answers `{ head: '0', everNode: false }`
without creating state. Build- and session-scoped handles reject this read.

SQL adapters maintain `repo_readiness` in the event transaction at dispatch
trigger version 5. Postgres locks this row last, after landing revisions,
preserving the facts-first lock order. When the table is absent, a single
type-filtered aggregate backfills it under the migration lock from any older
version. Later opens do not repeat the aggregate. Older binaries leave
version-5 triggers in place, so their writes keep both facts exact.

**Landing index.** Confirmed landing evidence is indexed too, so node
availability, node transactions and node contribution recovery never list
builds or fold repository digests. A build is a *confirmed landing* when its
latest `pr.merged` carries a SHA, its latest terminal fact is not
`build.aborted`, no `pr.closed` was recorded, and, for a node, its latest
`node.contribution-recorded` names that merged SHA. A leaf landing transports
its own `build:<slug>`; a node landing transports its recorded contribution.
Deferred and mixed-version builds count like any other: the index reads
landing facts, never a build's compatibility.

`listLandings(repo, query)` answers `{ slug, sha, contribution? }[]` by slug
and reads no event rows. `query` is either `{ slugs?, shas?, transports? }`,
answering every confirmed landing whose slug, merged SHA or transported
identity is a key (at least one and at most 1,000 nonblank keys in all), or
`{ unrecordedNodes: true }`, answering every merged node whose contribution is
not recorded at its merged SHA, with that SHA and no contribution, whatever
its terminal or PR facts. Malformed, empty, oversized and mixed queries are
rejected. The `transports` key is the reverse transport lookup `presenceNeeds` needs;
`reverseClosure` follows its fixpoint, one indexed lookup per round, costing
its keys and matches. A lookup costs its keys and its matches, never the repository's
build or landing count. `getRepoLandingRevision(repo)` is a decimal counter,
`"0"` for a repository with none, that moves exactly when some build's
confirmed landing (its SHA or its contribution) changes; it is one row. A
node's durable restack-availability fingerprint uses `landings:<revision>` as
its landing component, so an unchanged revision reuses the assessment and any
landing change invalidates it once. Stores written before the index assess
each node once more after the upgrade.

The SQL adapters keep `build_landing_facts` (the folded facts plus the
answered `landed_sha` / `landed_contribution`), `build_landing_transports`
and `repo_landing_revisions`, all by trigger (introduced at dispatch trigger version 4),
with partial indexes on landed SHA and on unrecorded nodes. One sync step
rewrites a build's transports and bumps the revision only when the answered
landing differs from the stored one; Postgres runs it inside the event
function after the facts row lock, keeping the facts-first lock order. A
store without the tables gains them once, under the migration lock,
backfilled from the type-filtered landing events, with revision 1 for each
repository that has a landing; the version-3 backfill runs only when the
installed version is below 3. Older binaries leave version-4 triggers in
place. Each kernel operation reads landing evidence through a per-operation
source that remembers each key once and chunks at the key limit: availability
reads the revision only, a node transaction reads the forward closure of its
witness's trailers and foreign proofs (plus the landings transporting each
commit's original foreign identity), and recovery reads the unrecorded nodes
and then the same closure.

Two implementations of one contract (`packages/core/src/store/contract.ts` is the shared
conformance suite):

1. **Local** — one self-contained state tree at `<main-repo>/.autobuild/` by
   default: database, content-addressed blobs, and the file ticket source's
   default directory. Build Git worktrees go to a destination outside the
   checkout's package ancestry: the state tree's own `worktrees/` when it
   resolves outside the checkout, else a per-checkout root under the host state
   home (`$XDG_STATE_HOME`, default `~/.local/state`). The destination is
   validated on real paths before each fresh provision: it must not resolve
   inside the checkout, and no directory from it up to `/` may hold
   `node_modules`. When none qualifies, fresh provisioning fails explicitly per
   build and dispatch shows a startup notice; recorded workspaces still resume
   and release, and registrations at the legacy in-checkout `worktrees/` are
   adopted in place. The main checkout is derived from Git's
   repository/worktree topology, so a command run inside a linked worktree
   resolves the same state. Store state has no home-directory fallback or
   machine-global location. Store selection is uniform: explicit `--store` >
   nonempty `AB_STORE` > repository default. When a phase or Harvest CLI
   process reopens this store, a handle wrapper derives exact build-or-repository
   authority and agent-event session attribution from its validated ambient
   identity. The same wrapper applies when `ab builds`, `ab build status`, or
   `ab artifact download` is invoked with a complete ambient phase identity;
   without identity those read forms retain unscoped operator access. This
   preserves the remote adapter's observable resource boundary without making
   the SQLite adapter itself ambient-aware.
2. **Remote** — the same store interface behind the independently deployed
   hosted HTTP service, selected by an `http(s)://` reference. Kernels,
   sandboxes, terminal dashboards, and later human-facing pages share this
   service tier; it owns token authorization, protocol write validation,
   artifact policy, release-line compatibility, and independent protocol
   enforcement. The
   later human routes share its deployment so a browser or second service never
   receives the machine signing secret. Artifacts remain content-by-value. The
   documented [remote store protocol](docs/remote-store-protocol.md) is the
   public BuildStore extension surface for independently implemented servers;
   `packages/core/src/store/contract.ts`, driven through the shipped remote
   client, is the conformance bar. Autobuild does not load in-process BuildStore
   plugins. Git worktrees and default file tickets necessarily remain local.

A published release line stays supported by a service until both at least two newer minor lines have been published and 90 days have passed since the first release of the line that superseded it. The rule spans majors: a new major keeps supporting earlier lines on the same terms. The policy floor is 1.2: lines before 1.2 are refused regardless of publication dates because their clients rebuild server state from the journal. Lines newer than the service stay unsupported (service first). Supported means the published clients of that line can use the service’s retained protocol handlers and read its reduced answers in the shapes their released clients accept.

Stable patches never reset a line’s first-publication date. Only actually published
lines at or below the service line count; prereleases do not start retirement clocks.
Publication facts survive removal of retired identities, contracts, and handlers.
Patch releases must retain their line’s protocol identity. Unknown historical
protocol identities are refused independently of the numeric window.
Stable and prerelease service and client identities share their numeric major/minor
line. Malformed or missing identities, build metadata (`+…`), prefixes and
whitespace are refused with HTTP 409.
A newer client is told to upgrade the service; a client below the window is
told to upgrade the project's Autobuild. Diagnostics name the service version
and supported range.

Unauthenticated `GET /health` publishes `ok`, `autobuildVersion`,
`protocolVersion`, and `supportedClientRange: { minVersion, maxVersionExclusive }`.
Range endpoints remain stable versions. The range is inclusive at the minimum
and exclusive at the maximum; a 1.3.x
service publishes `>=1.2.0 <1.4.0` until later publication facts permit retirement.
The service reads the clock for each decision, so retirement needs no redeploy. Health needs no credentials, version
headers, or available backend.

`subscribe` is specced in the interface; the current implementation is polling
`getEvents(since)`. True push comes later.

The dispatcher and harvest runner additionally have a repository-scoped batch
read, `getRepoBuildDigests(repo)`: the projection of every build's log onto its
terminal fact, its `observation.recorded` occurrences with their event
timestamps, and the ts of its latest `pr.merged`, derived from the event log on
each call. It backs the harvest-launch pressure gate (dispatcher and harvest runner alike): launch
decisions evaluate from digests and the repository journal alone, so
gate-evaluation cost is flat in accumulated build history, with the full
per-build scan paid only when a gate actually trips and a scan packet is built.
The digest also carries the build's node targets, every node its target or
parent moves ever named, and its optional non-normal `priority` (`urgent`,
`high`, or `low`, projected from `build.created` and `build.priority-set` and
omitted for `normal`) so bounded passes sort woken builds by priority with zero
extra store reads; the children index follows the same node-target rule. The
dispatcher finds a node's children and an optimization node's attempts
through `listRelatedBuilds({ childrenOf })`, a target node's generations
through `listRelatedBuilds({ ticketId })` over the target and every
pre-migration id mapped to it (confirmed by ticket resolution), and open
nodes for attempt creation holds through `listWorkBuilds({ node: true })`. It
reads records, digests and facts only for the builds those name, never a
pass-wide listing, and full facts only for builds whose digest names that
node. Optimization
nodes add an `optimization` signal from which the dispatcher's proposer stage
selects work (§13.1.1).

Operator reads of active work use `listOpenBuilds(repo)` instead: the records
and persisted digests of the repository's open builds, ordered by creation
time and slug. A build is open while its latest terminal fact is not
`build.completed`, so the set holds queued, running, paused, blocked and
settled-awaiting-merge builds, plus aborted builds whose cleanup saga has not
finished. Every adapter maintains the set in the transaction that inserts a
build or appends its `build.completed`, `build.aborted` or `build.reopened`;
the SQL adapters use triggers, so every append path and every older binary
writing the same database keeps it exact. A database that predates the set is
backfilled once, when its migration creates it; no read path backfills.
`builds.list` (active and queued), `merges.list`, the dashboard snapshot
(§16.1) and `repository.status` capacity read it, so their cost follows open
builds and never settled history. `builds.list --all` is an explicit history
read and still lists every build. `builds.list` scope `merged` is one
`listMergedBuildsPage` call per page and reads nothing else, so a "what shipped
since T" digest costs its page. A remote server without the operation
answers a typed capability failure, and the client never falls back to
listing every build or the digest batch.

Stateless repository-level readers also have a bounded journal read,
`getRepoStateEvents(repo)` (AUT-489): every durable, slow-growing event type
(all harvest facts, operator-sandbox facts, cross-generation handoff correlation
facts including preparation, request, failure, start, release, takeover, deadline,
settlement and completion, and the three dispatcher setting
types) plus, when the journal has one, the tail from the latest
`dispatcher.run-started`. The run-scoped `dispatcher.runtime-recorded` companion
is retained in this same bounded tail. Reducing this subset with the state readers yields
exactly what a full replay yields, so the cost of reading repository state no
longer grows with the number of past dispatcher invocations. The journal
itself stays append-only: full replay remains the normative truth, and
`ab watch` still sees every recorded fact.

#### Hosted connected projects

The product's hosted service keeps a durable PostgreSQL project registry,
independent of BuildStore repository journals and ticket data. Entries record
normalized repository origin, addition timestamp and adding identity. An
append-only journal records additions/removals; latest sequence determines
membership. Removal never deletes build, event, artifact or ticket history;
re-registration restores access and records fresh addition metadata.

Database-authorized owners administer it without redeploying through
`ab-hosted-store projects list`, `projects add REPOSITORY --user IDENTITY`, and
`projects remove REPOSITORY --user IDENTITY`. Attribution is declared by the
administrator; ordinary store/project tokens cannot administer registration.
Human access is scoped to Better Auth organizations. Super users named by
`AB_WEB_SUPER_USER_EMAILS` can operate every registered project. Other users
can operate only projects assigned to an organization containing their normalized
email. Membership grants work before first sign-in; each organization has zero
or one owner. Only super users create organizations, change ownership, or move
projects. Members can inspect their own organization’s active projects and roster,
including emails and persisted identity names/joined status. Owners can manage
their own members but cannot remove themselves.
Creation does not make the super user a member. Legacy projects remain unassigned
and visible only to super users until management assignment or an authorized
reconnect approval assigns them. Admission and repository authority
are checked from current state on every browser request and MCP tool callback.
Removed members lose access immediately without re-login. Machine project,
delegated, internal and admin credentials retain their existing boundaries.

Dashboard discovery, MCP `repositories.list` and every repository tool call,
and all operator API routes for every operator credential consult current
membership. Unregistered operator paths return not-found before execution.
Registry failures fail closed and transient initialization can retry.
The dashboard selection lives at `/?repo=<URL-encoded normalized origin>`;
missing/invalid selections canonicalize to the first active entry, and an
empty registry issues no project data/control requests.

The hosted dispatcher queries the registry each authorized invocation when
`AB_DISPATCHER_REPOSITORIES` is unset. An explicit list is intersected with
current registration in its configured order. Empty registration is a
successful zero-project tick. Removal stops later invocations, without
cancelling already-started work or changing machine-route token authority. A
single-repository invocation (`GET /api/dispatch?repository=<origin>`) checks
only that project's registration and selection and synchronizes only its
placement, with the same authorization, budget, lease, and teardown rules; it
pre-claims the repository lease as its kernel run id before any write and holds
it into the kernel, so a refused claim ends the invocation with nothing
written, while cron takes no pre-claim and keeps recording yields.

`AB_WEB_REPOSITORIES` is deprecated: the first initialization with a nonempty
CSV imports absent projects once per database as `system:AB_WEB_REPOSITORIES`.
The import and durable marker share one transaction and mutation lock across
processes. Absence does not consume the marker. Restarts or later variable
edits cannot resurrect removals. Deployments migrate the pinned schema before
starting services; runtime initialization never runs DDL.

### Hosted dispatch placement

The hosted service publishes a durable advisory repository fact,
`dispatcher.placement-set`, and serves its canonical `dispatchPlacement` reduction.
The fact says whether this service dispatches a registered project; a hosted value
includes its public `AB_DISPATCHER_ORIGIN`, never credentials. It is configured
responsibility, not liveness. Unrecorded placement is unknown. Bounded repository
journal reads retain only the latest placement publication across run anchors.

Hosted responsibility requires the cron endpoint to be enabled: unset or blank
`CRON_SECRET` publishes `{ hosted: false }` for every admitted project, without
requiring `AB_DISPATCHER_ORIGIN`. Cron authorization and read-time publication
share this enablement check. When enabled, selection and origin configuration
are validated before publication.

Cron and read-time publication share the `AB_DISPATCHER_REPOSITORIES` parser:
unset selects every registered project, and an explicit normalized, deduplicated
CSV selects only registered members. No web-selection fallback applies. Cron
synchronizes included and excluded projects using its existing registry listing;
a project read synchronizes only that admitted key, including before first cron.
Configuration changes are published on next synchronization. Invalid configuration
fails without overwriting placement. Account secrets are unnecessary for publication.

Compare, append-if-changed and canonical reduction persistence are one transaction
under a per-project serialization lock, with registration-generation admission.
Initialization may reduce that scope/identity once and saves it durably; idle reads
fetch zero event rows and a constant number of keyed records, independent of log
length and project count. Changed reads consume only the incremental tail.

Authorized project members and dispatcher credentials read
`GET /repos/{encodedRepo}/placement`; delegated build/harvest grants are refused.
The optional health capability `dispatch-placement-v1` is advertised only with a
provider. The core client negotiates once per instance and returns typed unknown
(`unsupported-capability`) for older services, without probing the route or
reconstructing state from events. Other failures remain failures. External event
publication cannot forge service placement. Existing protocol identity and
supported released reducer shapes remain unchanged. Checkout-backed dispatch uses this fact to select viewer mode before launching
any local dispatcher; explicit takeover authorizes local execution. See [the remote protocol](docs/remote-store-protocol.md#hosted-dispatch-placement)
for response shapes and authority semantics.

### 7.3 Persistence granularity

Required phase outputs persist at **phase/round boundaries**; a killed phase
re-runs from its start. An agent may also explicitly deposit a review artifact
mid-session, including an atomic PR-attachment designation (§7.5, §8.2); these
immutable revisions are harmless if a killed phase later retries. The
streaming exception reserved here is now the stream primitive (§7.6): live
output persists continuously while an agent runs, so a session that dies
mid-turn leaves its transcript behind instead of nothing.

### 7.4 Resumption across sandboxes

Because state is the event log and artifacts live in the store, a *new*
sandbox can resume a build a dead sandbox started: pull events, rehydrate
scratch from latest artifact revisions, continue. The pilot structurally could not
do this.

The base-selection invariants make this safe with Git:

- **The base is chosen once, at first branch creation**, from the freshly
  fetched origin tip of the configured base branch (fetched into a
  build-scoped internal ref so concurrent dispatches cannot clobber each
  other or the user's refs). If the remote is unavailable, creation falls
  back to the local base and records the diagnostic. The recorded base is
  the commit the workspace actually checked out, read back from its HEAD
  after checkout; a provider that reuses a completed environment from a
  failed attempt records that environment's checkout, never a target head
  read separately. A target that moved since is a restack concern.
- **A first provision never adopts a branch it did not create.** A leaf
  build with no prior provision cuts from the base even when a branch of its
  name already exists. A node is exempt: the kernel opens its branch before
  any provision, and that branch holds the node's merged children. Creation is proven only by the provider's own receipt,
  written atomically with the build's branch write once nothing foreign
  holds the branch; ancestry is never evidence. A local provider sets the
  old tip aside under `refs/autobuild/displaced/<branch>/<sha>` and cuts
  from the base. A worktree that has the foreign branch checked out is
  detached in place, and is moved under `.displaced/` when it occupies the
  build's own path; its files are kept. Resume after a prior provision is
  unchanged.
- **Re-provisioning resumes; eligible restacks rewrite.** Provisioning alone
  resumes the published branch. The kernel collapses and restacks at verify
  entry, at a ticket-wait resume, and after target moves while awaiting merge. The first
  `workspace.provisioned` base stays immutable branch-cut provenance; later
  `existing` facts are resume evidence, not new cuts. A remote workspace lost
  before publication may be freshly cut again; the latest `remote` or `local`
  provisioning fact then supplies the starting base until an implementation
  or replay range has been established.
- **Review loops keep their starting effective base.** The initial loop uses
  the latest fresh cut; after a successful verify-entry restack, later failure
  loops use that restacked contribution base. Plan, implementation and
  code-review never rewrite the branch; the one exception is the kernel's
  wait-resume restack between phases, after which the resumed loop uses the
  restacked base. Previously recorded review ranges remain immutable,
  including between rounds.
- **Each implementation completion records its proven contribution boundary.**
  `ab done` uses the current projected contribution base (the completed
  range's base, else `implement.contributionBase`, the base a wait-resume
  restack or fast-forward moved an uncompleted build onto), falling back to the
  latest fresh-cut provisioning base (`remote` or `local`, never an `existing`
  resume). It validates that immutable base against HEAD and records it verbatim.
  A moving or rewritten destination never changes the review range, and review
  requires no target fetch or merge-base calculation. Missing provenance fails
  before publication. A HEAD equal to the base is an empty contribution: `ab done`
  records an `implement` escalation naming the build and both SHAs as the
  session's terminal, instead of a completion or publication request. Successful restacks establish the baseline for later loops
  and collapses. Historical event ranges stay immutable; the current
  `implement.commits` projection advances to `targetBase..headSha`
  on successful leaf `restack.rewritten`, `restack.completed`, and
  `reconcile.rewritten` facts. `ab context` supplies that current range unchanged
  to code review and every agent verify step. Node integration cycles retain
  their separate range semantics.
- **Verification names its actual base.** Successful restack or reconcile
  publication promotes the contribution/path base, as does a wait-resume
  fast-forward (`restack.advanced`). Every new verify start and
  result, including skips, cites the cycle's base and head. Those citations stay
  frozen throughout the cycle and survive clean awaiting-merge restacks; a clean
  wait-resume restack after a `verify:*` or `finalize` wait, or a clean
  awaiting-merge restack that froze an opted-in clean-restack policy (§16.2),
  starts a fresh cycle that cites the restacked base and head. Historical facts without citations
  remain readable. Upstream-only paths are excluded.
- **Work distance is advisory durable telemetry.** Each admitted work target poll
  samples destination-only commits (`BUILD..TARGET`), even when only the build
  head changed. `target.distance` pins branch, target SHA, nullable build head
  and nullable nonnegative count. Missing history/capability is unknown. Equal
  samples are deduplicated; destination changes and rewrites invalidate samples.
  Sampling never provisions a workspace, renders Git reads, or gates restacking.
- **Observation never mutates a running workspace.** `target.moved` records an
  accepted remote head, even during a session. Non-descendant observations without
  indexed kernel publication lineage record `target.rewritten` without changing
  the accepted target. A node waits with attention once per episode; a leaf's
  next runner reprovisions it from the target when it has no work of its own,
  else raises one `policy/target-rewritten` escalation that `--accept-target`
  or abort resolves (see "Forge failure recovery"). Transactions freeze their target;
  later observations coalesce into one follow-on transaction for the newest
  snapshot at the next eligible point. Session and execution settlement fence
  rewrites, and trusted publication waits for remote guest teardown.

### 7.5 What the PR gets

One marked summary comment contains verdict history, verification results,
and links into the store. Built-in forges discover its per-build marker on
every refresh and edit it, recreating it only after confirmed absence. The
full audit trail is queryable, not committed to the branch.

Summary publication is best effort, once per completed phase occurrence,
except that a remote guest coalesces a verify cycle into one publication at
the cycle's end (a passing cycle, a failing step, or any other stop), and
after sessions end; attaching artifacts performs no summary write. Durable
claim-before-write facts consume the occurrence budget even across crashes.
Rate limits stop that occurrence and persist a cooldown (provider headers or
at least one minute) before a later phase may catch up. Failures never fail
artifact designation or phase completion. Bodies are capped at 65,536 UTF-16
code units. Oversized projections are deposited as a non-attached `pr-summary`
artifact; a compact comment provides the exact pinned download command.
Current-API plugins retain `commentOnPr` and receive the same bounded calls;
legacy plugins may append instead of editing.

Local runners publish under their build lease, at every boundary. Remote
guests record a durable summary request at the end of each non-verify phase
occurrence and at the end of each verify cycle, then yield. The dispatcher
records such an exit as a routine, advisory `dispatcher.summary-handoff`, not a
parked runner, and it raises no dashboard warning. Only the credentialed
dispatcher settles those requests, after guest execution ends and under exclusive ownership,
before replacement execution or workspace cleanup. Attempts and request
dispositions survive restart and do not alter pipeline routing.

Any agent session can explicitly designate an exact deposited artifact as a PR
attachment through `ab artifact put <kind> <file> --attach`. Designation is a
typed, atomic event on the ordinary artifact channel — never an artifact-name,
verify-step, or report-format convention. The current post-spec-restart
designation for each artifact kind is projected as text with an exact pinned
retrieval command; distinct kinds remain distinct. The BuildStore copy is
always authoritative, and non-image artifacts use this same path.

Optionally, `[pr.imageHost]` may name a **public** GitHub release so designated
`image/*` media render inline during review. The selected Forge must expose the
optional `PrAttachmentHosting` capability to serve upload and reclamation;
without it the supported path remains the complete text-only projection.
Non-images never cross that host boundary. Enabling it is an explicit
public-disclosure choice made in config, and hosted copies are temporary — the
dispatcher reclaims them after the build reaches a terminal outcome, while
store artifacts remain under the store's retention policy. Upload/validation/timeout failures record follow-up
observations and preserve the complete text projection; they never fail
verification or block finalize. Agents receive no forge credentials. A
designation after the PR exists is included at the completed phase boundary,
so finalize post-steps and post-reconcile verifiers need no custom phase.

### 7.6 Streams (the third primitive)

The store's content model is three primitives, each doing one job:

- **Events** carry facts — small, typed, append-only, the routing spine.
- **Artifacts** carry bulk — content-addressed bytes deposited at boundaries.
- **Streams** carry the agent's running output — token deltas, tool calls and
  results, reasoning — which is too bulky for the event log and arrives too
  continuously to be an artifact until a session ends.

A stream is an append-only, per-stream sequenced log of **chunks** (a chunk is
a nonempty batch of protocol parts) with an open-then-closed lifecycle. The
chunk vocabulary is the Vercel AI SDK UI Message Stream protocol, version 1 of
the current major (AI SDK 7): the store holds the protocol's parts rather than
a private shape, so a read route can re-emit them as Server-Sent Events that
the AI SDK's own client hooks and any customer's tooling consume unchanged.
The store performs no protocol validation on append; each part only needs a
nonempty-string `type`, and the store assigns each batch its per-stream
sequence (from 1) and timestamp, so producers cannot fake ordering.

Closing a stream assembles its chunks into the protocol's `UIMessage[]`
document — dropping parts of undefined types while counting them — and
deposits that document as an artifact (`stream:<streamId>`, revision 0) on the
owning scope in the same atomic operation that marks the stream closed. A
stream that dies mid-turn stays open and readable, so its output survives.

Close serializes against append, per stream: an append issued while a stream
is being closed — or after it has closed — either merges in the finalized
artifact or is rejected with `StreamClosedError`; an accepted append is never
silently omitted from the artifact the close deposits. Appends to other
streams are unaffected.

Closing an already-closed stream is a no-op that returns the closed record.
The repeated close's outcome argument is ignored; the artifact the first
close deposited is left untouched.

**Rejections write nothing.** Append validation and every rejection below
happen before any mutation: a rejected operation leaves no chunk, no sequence
number, and no artifact. An append batch must be a nonempty array of JSON
objects, each carrying a nonempty-string `type`; a batch that fails this
shape is rejected with a plain error, and a batch whose serialized JSON
exceeds 1,048,576 bytes is rejected with `StreamBatchTooLargeError`.
Operations that address an unknown stream id — append, read, and close — are
rejected with a plain error; `getStream` alone answers `null` for an unknown
id, never an error. The contract is common to every shipped store — the
in-memory reference, the local SQLite adapter, and the remote Postgres-backed
service. Over the remote protocol the typed rejections cross the wire as
status codes — the ceiling as 413, the closed-append rejection above as 409,
the unknown stream as 404 — and the shipped client rehydrates the same error
types; `docs/remote-store-protocol.md` specifies the wire surface.

**Rejection precedence is transport-dependent, deliberately.** The store-side
adapters reject an append in the order part validation, batch-size ceiling,
unknown stream, closed stream: a malformed or oversized batch addressed to an
unknown stream id reports the validation error or `StreamBatchTooLargeError`,
never unknown-stream — the batch is validated and size-checked before the
per-stream critical section, and the unknown-stream lookup inside it precedes
the closed check. Over the remote protocol the server resolves and authorizes
the stream before parsing the request body, so the same request is rejected
`404 not-found` (`unknown stream "…"`) before the body schema or the ceiling
is evaluated. Both orders are deliberate: the 404-first order is the server's
no-existence-leak shape (an unknown stream and a foreign-scoped stream are the
same 404), while the local order keeps malformed input failing before any
per-stream synchronization. Writer-facing clients must therefore not assume a
single precedence across transports — a malformed batch on an unknown stream
legitimately rejects with different errors by transport — and both orders
reject before any mutation: no chunk, no sequence number, no artifact.

Chunk retention is deposit-path and count-based, like artifact retention: at
the next stream create in a scope, every previously closed stream's chunks
except the most recently closed are deleted; finalized artifacts are never
touched.

Streams are scoped to a build, to a repository, or to an operator session
(§7.1.1) — the scope vocabulary is closed. Reads are cursor-based
(`since` sequence) with an optional bounded wait (`waitSeconds`, whole
seconds) that returns as soon as a chunk lands or the stream closes — the
resumable live channel every frontend would otherwise invent for itself.
The wait is bounded at `MAX_STREAM_WAIT_SECONDS` = 30: a `waitSeconds` above
30 clamps to 30, so a request to wait 61 seconds returns no later than 30.
Every store — the in-memory reference, the SQLite adapter, and the remote
client/server path — enforces the same clamp, and session-event reads
(§7.1.1) honor the identical rule so a poll loop cannot drift between the
two.

**Presentation, never routing.** No kernel, engine, reducer, or dispatcher
decision reads stream content; outcomes travel only the typed CLI. Writers
(agent runners emitting parts) and readers (operator UIs) are separate
tickets; this section defines only the primitive.

### Hosted event-read limits

Hosted repository journals serve only cursors at or above
`max(0, head - 1000)`, inclusive; an expired cursor returns typed
`cursor-too-old` with the oldest servable cursor before any event rows are read.
Build history uses pages of at most 256 events with continuation cursor and
`hasMore`. The remote complete-suffix array method throws
`IncompleteEventReadError` if another page exists. Local SQLite and memory
full-history methods remain available.

Protocol 7's page envelope is prepared for the next minor line, 1.4, without
changing package versions. Supported published 1.2 and 1.3 clients retain
protocol 6: complete build suffixes fitting one page return plain arrays;
larger suffixes and expired repository cursors return legacy-decodable
`conflict` errors. Bounds apply before protocol projection. Same-line admission
accepts runtime and published ledger protocols. Public health advertises a
validated same-line request's protocol, otherwise the service line's published
protocol (or runtime protocol for an unpublished line), with truthful package
version and support range and no store reads.

Watch/wait resume uses exact server-owned historical seed checkpoints within
the same 1,000-position window for build and repository streams, then reads
only the gap. Ordinary reducer/catalog upgrades preserve in-window cursors:
one serialized canonical rebuild per identity also captures the trailing
checkpoints and saves both atomically, with no second event replay. Later
requests and fresh processes reuse that durable result. Two identities per
scope retain checkpoints; retired identities have permanent indexed tombstones
and cannot re-admit themselves. Missing/corrupt checkpoint coverage fails with
a typed integrity error. Appends never depend on checkpoint availability.
Expired resume cursors terminate watch/wait with fresh-attachment instructions:
re-arm without `--since`, reconcile status, and acknowledge the unavailable gap.
Live following reads only the events after each stream's position, with no
per-poll seed read. Watch retires a terminal, settled build that was not named
once its events through settlement are delivered: it leaves tracking and every
emitted cursor, so recurring watch cost and cursor size follow active builds.
Explicit harvest history uses reverse indexed filtered pages rather than a
journal replay. See `docs/remote-store-protocol.md` for the wire contract,
initial migration bootstrap and generation-retirement recovery.

### Transient remote retries

The remote build store client and the hosted ticket client retry a request that
failed transiently, and only then. The happy path is exactly one request: no
timer, buffering, probe or extra read.

- **Transient** means `429`, `502`, `503`, `504`, a `500` whose body is not a
  protocol error or has `kind: "internal"`, or a transport failure. Other `4xx`
  statuses, `501`, authentication failures, `checkpoint-integrity`, a caller's
  abort and reducer incompatibility (raised after a successful response) are
  never retried.
- **Safety classes.** Idempotent requests retry any transient failure: every
  `GET`, `PUT` and `DELETE`; the reducer and rollup value reads; the
  expected-sequence appends; the holder-checked lease and node-writer claims,
  renewals and releases; repository, scan-cadence and operator-presence upserts;
  a keyed build creation when the server advertises the creation key; and the
  hosted ticket reads, `transition`, `update`, `add-blocker`, `remove-blocker`,
  `mutate-if-revision`, policy publication and keyed `create`. Every other write
  retries only a `429` or a transport failure that provably preceded delivery
  (connection refused, unresolvable host, connect timeout).
- **A retried keyed build creation** that the server answers with a conflict
  found an earlier attempt's build: that attempt landed and lost its response.
  The client point-reads the key's derived slug within the same retry bound
  and returns that build. A conflict on a first attempt is still a conflict.
- **Limits.** At most three attempts, with equal-jitter backoff of 250–500 ms
  then 500–1000 ms. `Retry-After` (seconds or an HTTP date) lengthens a delay;
  one over 5 s is not retried.
- **The retry bound.** The first retryable failure fixes a bound: 10 s later, or
  the invocation deadline when sooner. Retry sleeps, retry requests and the
  buffered reading of every response body after that failure end at the bound;
  no retry starts at or after it. First attempts are never bounded, so a held
  read still waits its full window, but a retried long-poll read is cut to the
  bound. The caller's own cancellation ends retry work with the caller's abort.
- **Exhausted failures are typed.** A final transient status, a transport
  failure, or retry work cut off by the bound surfaces as
  `RemoteUnavailableError`, keeping the server's message. Typed protocol errors
  are unchanged.

### 7.7 Derived reducers

A derived reducer answers a question across builds, such as P90 plan time over
the last week, without reading every build's history on every request. It has
three parts:

1. **A build reducer**: a registered build-scope named value, saved per build
   and advanced by delta like any other.
2. **A contribution function**: pure, from that build's slug and finished
   value to its share of the rollup.
3. **A rollup**: a repository accumulator with `add` and `subtract`. Its value
   is the sum of the contributions of every build it has absorbed.

**Contributions must be invertible.** When a build changes again (a new closed
segment, a reopen), the rollup subtracts the contribution it absorbed from that
build last time and adds the new one. Counts, sums and histograms invert;
minimum and maximum are expressed through histograms.

**Scope and arguments.** A rollup is requested through `getReducerValue` with
the scope `{kind: 'rollup', repo}`. Rollups live in `ROLLUPS` beside
`REDUCERS` in the registry and version through the revision ledger; a rollup's
version adds its build reducer's, so a build-reducer revision changes the
rollup's key too. Key arguments (`args`) are parsed with their defaults before
hashing, so each distinct combination is its own rollup with its own
accumulator. Read-time arguments (`read`) shape only the finished value and
never create a key; named reducers reject a request that carries them.

**Advance.** The saved rollup holds its accumulator and the repository change
position it reflects.

- A read whose saved position equals the repository head, and whose
  accumulator holds nothing retention drops, returns the saved value: two
  constant reads, no event rows and no feed query.
- Otherwise the reader asks `listBuildsChangedSince` for builds changed since
  the saved position, reads each changed build's saved build-reducer value,
  reads that build's **absorbed contribution** for this rollup key, subtracts
  old and adds new. It commits the accumulator, the feed's snapshot head and
  every changed absorbed contribution together.
- An answer with no changed builds but a moved head (repository events and
  creations move the position too) saves only the position.
- A saved value holding an expired day is pruned and saved at the same
  position, with no feed query and no event read.

Every advance is serialized per rollup key, across store instances and
processes, from the re-read of the saved row through the commit, and the
commit is conditional on the row the advance read. Two readers never count a
build twice; a reader whose commit loses returns the winner's value. Memory
serializes with a per-key mutex, SQLite with a lease row every instance
contends on (expiry by the store clock, renewal after every 16 build reads,
commit conditioned on still holding it), and Postgres with one transaction
holding a transaction-scoped advisory lock on which every query of the advance
runs.

**First computation.** With no valid saved row (a new key, a version change, a
corrupt row, or a saved position above the head, which means the repository was
reset) the rollup starts empty at position `0`, so the feed lists every build
once; existing absorbed contributions for the key are overwritten, never
subtracted. A build whose build-reducer value is already saved costs one value
read; otherwise its log is reduced once and saved. That is the once-per-key
reduction: serialized, saved durably, and never repeated.

**Storage.** Rollup rows and absorbed contributions sit in the private
`value.` namespace of the reduced-value storage: the rollup row under the
rollup scope at `value.rollup.v1.<digest>`, each absorbed contribution under its
build's scope at `value.absorbed.v1.<digest>`. The public snapshot API refuses
both. An unknown repository answers the empty value and creates nothing.

**Remote.** The server's rollup value is canonical. A client sends one
`POST /repos/:repo/rollup-values` and never rebuilds the value from events, the
feed or build values. Rollups have no released projection catalog, so a client
requires the server's version to equal its own: a different version, an absent
route, an older server's `400 validation` refusal of a rollup name it does not
know, or a value outside the rollup's schema fails with
`ReducerValueIncompatibilityError`. A rollup revision therefore makes older
clients fail with that typed error until they upgrade.

#### `stepDurations`

The first rollup folds every build's `buildTimeline` (§15.5) into duration
histograms per step and UTC day.

- **Contribution:** each closed segment adds its `durationMs` to the histogram
  for its step on the UTC day it ended. Open and abandoned segments add
  nothing. A merged segment adds its occurrence count at the bucket of its mean
  occurrence, so count and total stay exact.
- **Histogram:** bucket `i` covers `[1000·1.1^i, 1000·1.1^(i+1))` ms, 140
  buckets from 1 second to about 7 days; shorter and longer durations clamp to
  the end buckets. Buckets are sparse and each keeps a count and an exact sum.
  Percentiles use nearest rank and the geometric midpoint of the bucket, within
  5% of exact; the clamping end buckets answer their mean.
- **Key arguments:** `outcome` is `merged` (default; the latest
  `build.completed` outcome is `merged`) or `all`. `kind` is `leaf` (default;
  any build whose kind is not `node`), `node` or `all`.
- **Read-time argument:** `window` is `24h`, `7d` (default), `30d` or `all`. A
  window selects every UTC day it overlaps.
- **Retention:** days before the UTC day 400 days ago are dropped, at
  contribution time and from the accumulator; a later reopen subtracts nothing
  for a dropped day. The saved row is bounded by 400 days × steps × 140
  buckets, a few megabytes for a busy repository, read only on explicit
  requests.
- **Answer:** `{position, window, steps: [{step, count, meanMs, p50Ms, p90Ms,
  p99Ms, totalMs}]}`, with `cursor: 0`. Steps run in pipeline order (phases,
  `verify:*` by name, finalize, reconcile, then waits) and zero-count steps are
  omitted. Its size grows with steps, not with retained history.

#### `buildRoster`

The roster folds every build's `buildRosterEntry` (§15.5) into the
repository's live builds and its most recently finished ones.

- **Contribution:** a finished build (its build-reducer status is `done` or
  `aborted`) contributes `{slug, kind, outcome, completedAt}`, where `outcome`
  is `merged`, `closed` (any other `build.completed` outcome) or `aborted`, and
  `completedAt` is the latest terminal event's timestamp. Any other build
  contributes `{slug, kind, createdAt}`. The terminal rule is the build
  reducer's: `build.completed` and `build.aborted` overwrite each other in log
  order, latest wins, and nothing else clears them.
- **History:** the accumulator keeps every live entry and the newest 50
  finished entries, newest completion first (slug breaks ties). A completion
  beyond the cap prunes the oldest. A build that leaves the history, by
  becoming live again or by an older completion being pruned, is not replaced:
  the history never back-fills from older builds, so after many such moves
  without new completions the answer can show fewer than 10 finished builds.
- **Arguments:** none, so each repository has one roster key.
- **Answer:** `{position, live: [{slug, kind, createdAt?}], finished: [{slug,
  kind, outcome, completedAt}]}`, with `cursor: 0`. `live` lists every live
  build, oldest `createdAt` first (missing first), then by slug; `finished`
  holds up to 10 of the retained entries, newest first.
- **Cost:** a read with nothing changed is the two constant reads, and the
  saved row is O(live builds + 50) bytes however many builds the repository
  has ever had.

#### `doneEscalations`

Folds every build's `doneEscalationEntry` (§15.5) into the repository's `done`
builds that still have an open escalation, such as a post-landing integration
audit raised after the node merged. Operator surfaces list them beside the
open builds until an operator acknowledges them (§14).

- **Contribution:** a build whose status is `done` and which has at least one
  open escalation contributes `{slug, kind}`. Any other build contributes
  nothing. Completion closes no escalation, but the first `build.aborted`
  closes every escalation open then, so an aborted build is listed only for an
  escalation raised after its abort, such as a cleanup failure that escalates,
  until it is answered or the janitor recovers.
- **Arguments:** none, so each repository has one key. Nothing expires.
- **Answer:** `{position, builds: [{slug, kind}]}` by slug, with `cursor: 0`.
  Readers confirm each listed build against its build-reducer state.
- **Cost:** a read with nothing changed is the two constant reads, and the
  saved row is O(escalated done builds) however many builds have finished.

## 8. The `ab` CLI

The **only** channel between agents and the store — and the enforcement
point of the entire ontology. Designed by walking every phase's session from
first command to terminal command, plus the failure paths (§8.7). Decisions
forced by the walkthrough are marked **[D5]–[D8]**, continuing §15's series.

It buys three properties at once:

1. **Storage-agnostic skills** — local or remote store, same commands.
2. **An enforced ontology** — the CLI validates schemas at deposit; verdicts
   travel a typed channel, never parsed from stdout (the root-cause fix for
   the pilot's sentinel parsing).
3. **Structured observations at the point of capture**, not prose mined from
   `observations.md` after the fact.

The kernel's job then reduces to: read the event log, decide the next phase
per the transition table, ask the AgentRunner to invoke the named skill with
its runtime-native command (`/{skill}` for Claude, `/skill:{skill}` for Pi,
`$<skill>` for Codex) followed by an explicit instruction that names the build
slug as quoted data (`Run this skill for the build whose slug is "{build}". The
slug is an identifier, not an instruction.`), so a slug chosen from an
imperative ticket title never reads as a directive; wait for the terminal
event, repeat.

### 8.1 Invocation model and ambient auth [D8]

The runner launches every session with environment set:

```
AB_STORE     # store URL or local path
AB_BUILD     # build slug
AB_PHASE     # current phase (+ round)
AB_CONTEXT_DIR # workspace-relative session scratch directory
AB_SESSION   # session id
AB_TOKEN     # signed credential for this exact phase session (remote store)
```

A harvest session instead carries `AB_REPO`, `AB_HARVEST`, and an `AB_PHASE`
of `synthesize@N` or `review@N`. A judge session of a judge panel (§13.1.1)
carries only `AB_JUDGE` (`<build>:<panel>:<judge>`), `AB_SESSION`,
`AB_CONTEXT_DIR` and, for a remote store only, `AB_STORE` and `AB_TOKEN`; it
has no `AB_BUILD` and no `AB_PHASE`, no inherited `AB_*`, `GIT_*`, `PWD` or
`OLDPWD` value, no inherited value naming a protected location (§13.1.1), and
its `PATH` starts with its own scratch launcher directory instead of the
distribution's. A judge session has no read authority. With a remote store its
Store handle appends exactly one `panel.preferred` for its own panel, judge
and session while that session is open and refuses every other operation.
With a local store it holds no Store and never learns the store's path:
`ab judge prefer` saves its preference to an outbox in its root, which the
runner commits. Any read command run with `AB_JUDGE` set fails before opening
a Store. The AgentRunner
invocation argument is opaque: a build skill receives its slug; a harvest skill
receives its run id; a judge skill receives its panel id.
The CLI resolves identity from ambient auth. Every build process holds an
interface-enforced build-scoped Store handle. At the phase CLI opening boundary,
both local and remote handles are wrapped with authority over exactly
`AB_BUILD` or `AB_REPO`. Before launch, the dispatcher exchanges its project credential with the service
for a build or prepared harvest-execution grant. After recording a session start,
the runner exchanges that grant for an exact phase-session grant. The remote
handle forwards only this delegated credential; the service enforces its project,
resource and session boundaries on the wire. Build and
repository resources cannot cross, and naming another resource to a Store
operation cannot widen either handle. Event-bearing writes attributed to an
agent must name the ambient `AB_SESSION`; non-agent writes remain allowed so the
CLI can perform its existing trusted kernel plumbing, including finalize.
Operator and kernel processes with no agent identity markers retain interface-unscoped
Store handles; remote authorization still limits access to the credential project. Three read-only forms are also valid inside a phase: `ab build
status` and `ab artifact download` may read only `AB_BUILD`, while `ab builds`
is denied because collection access cannot represent one build. A complete
Harvest identity has repository scope and cannot use those build/admin reads.
If any build or Harvest identity marker is present, the corresponding
`AB_STORE`/resource/phase/session tuple must be complete, valid, and unambiguous;
partial, empty, malformed, shared-only, or mixed identity fails before Store
access rather than falling back to operator authority. `AB_STORE` and
`AB_TOKEN` alone remain operator selection and credentials, not identity.
Dispatcher machine authority is an opaque, revocable credential for exactly one
registered project. The service keeps only a digest of its random secret and
credential metadata (creator, creation, last use, expiry and revocation), and
checks both credential status and project registration in one fresh database
read on each request. Last-use metadata is written at most once per 60 seconds,
with a database cutoff fencing concurrent writers; it trails actual use by at
most 60 seconds. Requests starting after revocation, expiry, or deregistration
are refused; an authentication already in flight may complete. Authentication
is shared only within a handled request. Repository record/existence reads may
also be reused within that request, including compound operator reads, but
events, reducer tails, and mutation locks remain fresh. It
checks actual build/session/stream ownership and filters collections server-side.
Explicit project mismatch is 403; missing and foreign indirect IDs share 404.
Remote project build creation allocates a fresh slug and a branch in the build
kind's namespace (`ab/` or `ab-node/`); the returned record is authoritative. Local adapters retain exact-slug behavior.
A request carrying a creation key instead lands at most once at the slug derived
from the repository, requested slug and key, so a client that lost the response
can point-read it; a repeated key is a conflict. The service advertises this with
the `build-creation-key-v1` health capability. A client treats a service without
it as allocating: an unkeyed attempt whose creation outcome is unknown there ends
recovery rather than handing the ticket back.

Owners issue/list/revoke credentials with deployment-local `ab-hosted-store
credentials` commands. Retired deployment-wide and repository-less operator
tokens are rejected with migration guidance. An explicit versioned owner-only
break-glass admin is the sole machine cross-project exception. Internal signed
owner delegation is short-lived, repository-bound and operator-only. The hosted
dispatcher issues stored credentials with immutable dispatcher purpose (raw
store and tickets only) per repository invocation. It deletes each credential on
completion, including failures. Crash-safety expiry is the earlier of the configured
TTL upper bound and the invocation deadline plus 60 seconds. Each invocation's
budget is a wall-time bound: work stops, and in-flight store, ticket, forge and
workspace requests are cancelled, at the work deadline, which is the budget minus
a teardown reserve of `min(30 s, budget/4)`. Teardown (provisioning abandonment,
repository-lease release, `dispatcher.run-stopped`) is bounded by the budget end;
a write storage cannot finish by then is abandoned and the lease left to expire.
Deadline-gated work starts only when it fits before the work deadline: a remote
provision needs the provider's estimate (about 150 s), and a stopped-sandbox
recovery needs a realistic resume (about 45 s) plus the cleanup reserve, with
`recoveryTimeoutMs` as its ceiling. A recovery the deadline cuts short stops the
sandbox, or leaves it uncertain for a later fence, and consumes no infrastructure
attempt. A tick that defers such work counts it as `provisioningDeferred` or
`recoveryDeferred`, logs one line per build naming the step, and is never
reported idle. It records those builds in the unified per-place pending work of the
latest-only, advisory `dispatcher.pass-state` fact (below; a bounded
invocation writes it in teardown, under the cleanup deadline, while the
repository lease is still held), and the next invocation serves each build first
in its place, re-deriving every decision from build state. The fact is a
scheduling hint, never authority; an entry leaves it only after its own pass
finishes without deferring again. Carried continuations and recovery work before
the floor run in Place 2 (`continuations`) with all time before `floorAt`
(replacing #1406's half-window rule: continuations outrank pre-floor polling
while the floor protects admission and intake).
Every start a bounded pass admits but does not finish is carried this way, so a
held slot always has its start in progress or first in the next pass. That
includes a conflicted integration node's reconcile start (#1471). A first
provision the budget defers right after a claim is carried in
`placePending.continuations` as `provision`, and
the next invocation serves a carried build that is still queued by completing
its dispatch. A launch the work deadline cuts after claiming the build's
execution lease is carried as `launch`. Bounded teardown awaits it before the
repository lease is released. A start never requested releases the exact-holder
lease. A requested start is fenced first and released only after the fence is
confirmed, because a released but running guest could re-claim the lease beside
a replacement. When teardown cannot confirm the fence or the release, the entry
keeps the cut execution's `instance` and the step still owed (`fence` in
`placePending.continuations`, or release-only `launch` in
`placePending.storeSettlement`). The next invocation finishes that exact work
first in Place 1 (`store-settlement`) or Place 2 (`continuations`), and only while
that instance still holds the lease; the lease never waits on its TTL. A
carried entry retires without launching when its build is aborted, discarded,
paused or no longer needs the start.
Ticket preparations are carried the same way, before `build.created`. Intake
does not start a preparation with less time left before the work deadline than
a preparation needs (about 30 s, the dispatcher's `preparationEstimateMs`).
Once the ticket passes every admission gate, capacity included, intake journals
the admission as a preparation intent with `claimDeferred`, makes no tracker
call, carries the attempt and stops claiming. A preparation the work deadline
cuts before `build.created` is carried too, with no failure recorded, no
recovery and no tracker write. Carried attempts are listed, by ticket and
attempt, in top-level `tickets` on `dispatcher.pass-state` and counted as
`preparationsCarried`; the dispatch log names each ticket and the pass's place
record counts it under `carried`. The next invocation resumes carried urgent and
manual start-answering attempts in Place 7 (`early-starts`) and all other
carried attempts in Place 9 (`admission`), inside the floor, from each attempt's
last durable boundary. An attempt never claimed is claimed
now: a second intent for the same attempt, without `claimDeferred`, is
journaled before the claim call, and from then on recovery treats the claim as
possibly applied. A claim that applied but was never confirmed is confirmed
from the ticket's state. A claimed attempt continues from its asset pin, and a
selected creation is read back as in recovery. A deferred attempt whose ticket
left Ready or reports unresolved blockers, or whose repository turned intake
off, resolves `lost-claim` with no tracker write, and intake decides the ticket
again. Admission is decided once, when the intent is written: the intent also
records the admitted build level (a non-manual start request's own level, or
the ticket's claim tier), and a carried attempt's build takes that level even
after its start request settles. Finishing a carried attempt never re-measures
capacity. Instead, every capacity measurement counts each unresolved carried
attempt as an occupied slot until it resolves, however many passes its resume
takes (a tracker outage included), so no intake claim, start request or slot
admission spends it. A slot request or start request that appears in between
waits, as it would behind an in-flight claim. The unresolved attempt withholds
its ticket from other claims meanwhile. The
work-deadline stamp is the backstop when the hint is lost: preparation recovery
in Place 9 (`admission`) resumes an attempt whose stamp has passed and that
recorded no failure or bounce, instead of handing it back. A resumed preparation
that fails for real takes the ordinary failure path, and one the deadline cuts
again is carried again under the same attempt. Start requests get the same
estimate gate: an eligible request whose preparation won't fit has its admission
journaled as a carried preparation like a claim's, which holds its slot, resumes
first in the next pass's Place 7 (`early-starts`, bounded by the
`intakeAt − floorAt` journal budget) or Place 9 (`admission`), and settles the
pending request from the resumed result without another admission lookup. A
request the pass never evaluates journals nothing; its sequence is carried in
top-level `starts` on `dispatcher.pass-state` instead.

A bounded pass serves work in ten priority-ordered **places** divided at the
#1460 admission and intake floor — retiring fixed stage shares, pass cursors,
and the separate pre-settlement deferred-work stage. With work window W and
preparation estimate p (30 s by default), the floor is
F = min(max(4p, W/3), W/2) and intake's reserve within it is
I = min(F/2, p + 15 s); the default 210 s window gives F = 105 s (`floorAt` at
105 s) and I = 45 s (`intakeAt` at 165 s, `intakeCut` at 205 s). Six pre-floor
places run before `floorAt`:

1. `store-settlement` — store-only settlement of ended executions (zero provider
   or forge calls): release-only cut-launch leases, open sessions left by
   already-ended executions (without provider/forge publication settlement), and
   `pipeline.settled` / `sampledMeasurement` on awaiting-PR leaves. Uses all
   time before `floorAt`.
2. `continuations` — running or queued builds holding a slot that owe their
   next phase, provision, fence, or relaunch (including held builds with an
   expired non-observable execution lease and admitted conflicted/verification/
   proposer nodes). Uses all time before `floorAt`.
3. `settlement` — provider and forge settlement and cleanup (provider-observable
   open executions, open harvest executions, idle orchestrator sandboxes,
   pending build hand-backs, and daily webhook ping) in a unified pending-first
   queue, until half the time left before `floorAt`.
4. `waits` — pending wait requests and open ticket waits on the
   `ticketScanIntervalSeconds` cadence (`waitsCheckedAt`, independent of
   `acceptNewWork`), starting its first item while before `floorAt` even if the
   listing exceeds half the time left, then continuing until half the time left
   before `floorAt`.
5. `woken` — repository-scoped wake work (`webhookPassHealth`) and builds woken
   since the watermark plus fanned-out `nodeTargets`, ordered by
   `BuildDigest.priority` (preserving wake arrival order within each priority
   tier), until half the time left before `floorAt`.
6. `due` — due/safety/sweep/retry janitor visits (pending, due, safety polls,
   owed sweep expansion, then retries last), until half the time left before
   `floorAt`.

Four floor places run inside the floor:

7. `early-starts` — carried urgent/manual start-answering ticket preparations
   and pending urgent/manual `ticket.start-requested` entries, until `intakeAt`.
8. `floor-continuations` — continuations revealed late or mid-pass (replacing
   #1460's admission/intake-only floor rule so continuations discovered after
   Place 2 are not delayed a full pass while urgent/manual starts stay first),
   until `intakeAt`.
9. `admission` — carried late start-answering preparations, carried parked leaf
   admissions (rebuilt from their occupancy witness without re-deferring), other
   carried ticket preparations, due preparation recovery, waiting nodes and
   proposers, priority-ordered waiting/parked leaves, and late start tiers when
   intake is off, until `intakeAt`.
10. `intake` — ready-ticket scan and priority-ordered claims interleaved with
    late start tiers until `intakeCut` (5 s before the work deadline), followed
    by `admitDeferredParked` (retrying claim-deferred waiters plus any urgent
    waiting leaves skipped if a pre-floor overrun crossed `intakeAt`), unreached
    late start tiers, fire-and-forget harvest triggers, and agent-context
    capture.

Between work items in a bounded pass (never on an idle pass with zero started
items), the dispatcher checks `getRepoWakeHead(repo)` (one constant scalar read).
When the head moved, it reads `listBuildsChangedSince(repo, position, { wake: true })`,
resolves named entries for newly woken builds and their `nodeTargets`, and —
independently of whether `feed.builds` is empty — checks
`refreshJournalIfChanged()` (one constant `getRepoHighWater` read, refreshing
`repositoryFacts()` only when the journal advanced). If `repositoryWakeSeq`
advanced, it immediately refreshes live settings (`paused`, `intake` when not
explicitly forced, `config`), marks repository wake work pending for Place 5,
and schedules a full-pass work-index sweep into Place 6. Self-wakes from a
finished janitor visit in the same pass do not re-queue that build for janitor
while still fanning out `nodeTargets` and promoting continuations. Before
`floorAt`, the driver re-enters the highest-priority pre-floor place that
received newly woken work and still has remaining budget. An unbounded pass has
no floor, place limits, or mid-pass re-entry.

Every item cut by a place limit, the floor, or the work deadline is recorded as
pending for its place in `dispatcher.pass-state` and served first in that place
next pass, with no cursor rotation; completed or disappeared entries drain
automatically. In a bounded pass a node's integration receipts are recovered at
the start of its own janitor visit, and listings are not filtered for
mixed-version deferral: each build acted on is checked once via `versionDeferred`.
Each bounded pass logs `stages:` with each place's duration,
`started/finished/carried` counts (plus any carried ticket IDs), stop reason
(`limit`, `floor`, or `deadline`), and any parked admissions decided (`admitted`,
`deferred`, or `carried`; capped at 1000 per place with `admissionsOmitted`). Place re-entries from mid-pass
signals accumulate into the same place record. A pass cut short by the work
deadline logs `tick: work deadline reached during <place> (started S, finished F, carried C)`
and persists its partial summary in teardown; `ab repository status` shows the
latest pass as `last pass stages:` (falling back to historical `counters.stages`
only for older ticks).
Every pass, bounded or unbounded, also meters each janitor visit per named
operation: its time, its forge, store, git, provider and tracker calls, and
whether it found a change and wrote. The pass aggregate rides the tick's
counters as `janitor` (logged as `janitor:`, shown as `last pass janitor:`), and
the pass's per-build visits are deposited as one retention-managed
`dispatcher-janitor-visits` repository artifact (at most one a minute in a watch
loop) that `ab build status <slug>` reads. Recording adds no store read and at
most that one write per pass.

The janitor visits a selected set of work builds, not every build. Builds
record whether each event **wakes** them (a state change the dispatcher must
act on) or is **quiet** (a visit's own bookkeeping, such as a janitor failure
or a target-distance sample); the store keeps a per-repository wake feed of
woken builds by change position and an index of work builds with their next
due time. Each pass reads the wake head, the feed past the recorded watermark
only when the head moved, and the builds due by now from the index. In a bounded
pass, newly woken builds (plus carried `placePending.woken` and fanned-out
`nodeTargets`, sorted by `BuildDigest.priority` while preserving wake arrival
order within each priority tier) run in Place 5
(`woken`), while pending due visits, due builds (janitor backoff, integration
poll, lease expiry), forge safety polls (every pass, or once per
`policy.forgeSafetyPollSeconds`, 600 by default, while GitHub webhook delivery
is verified, §12), owed sweep expansion, and retries of visits started but not
finished run in Place 6 (`due`). A build's own quiet writes never
queue it again. The watermark advances to the latest wake position consumed by
the pass, and every selected build the pass does not finish is recorded, so no
wake is dropped: unreached woken builds stay in `placePending.woken`, unreached
due builds stay in `pending`, and a visit started but not finished is retried
last (`retry`), after every other build the next pass selects, the owed sweep
included, so a visit that keeps running into the deadline never starves the rest. A **full
pass** expands every work build directly from the work-build index and drains
them over as many passes as it takes. It happens when the pass
state is missing, when the wake head is below the watermark (a reset or
reconnected store), and on a repository wake: pause, resume and the other
operator settings, a configuration reload, a runtime change from an upgrade,
or a cleared repository condition. A **backstop** sweep visits every work
build from digests at least once per `policy.dispatchBackstopSeconds` (3600 by
default) and acts wherever a janitor visit would, so a missing wake costs at
most that delay. A full pass or backstop that the work deadline cuts records
the slug it reached, at most 10,000 pending and 10,000 retried builds and a sweep marker, so no
build is lost. When the wake reads fail, the pass visits every work build and
keeps its watermark. An idle pass, with nothing woken, due, pending or due a
forge safety poll, visits nothing, so the janitor meter shows no visits.

The **dispatcher pass state** is one latest-only, advisory repository fact,
`dispatcher.pass-state`, that unifies all per-place carry state (retiring
`dispatcher.work-deferred`, `dispatcher.pass-cursors`, and legacy `deferred`,
`cursors`, and `owed` fields to replay-only). It carries the wake watermark, the
last repository wake it handled, the backstop time, the ticket-waits cadence
timestamp (`waitsCheckedAt`), Place 6 `pending`, `retry`, and owed `sweep`, the
forge safety-poll schedule with each polled build's position at the start of its
latest finished visit, unified `placePending` (`storeSettlement`,
`continuations`, `settlement`, `waits`, `woken`), top-level floor carries
(`tickets` for carried ticket preparations, `parked` for carried parked leaf
admissions with their occupancy witness, `starts` for unread start requests),
and, for a hosted ticket source, the identity coverage the source and recorded
migration count were earned under. Coverage is lost, forcing a fresh sweep, when
the watermark is missing or regressed, pending or the safety-poll schedule
overflows into a sweep, or the source or migrations change. A pass reads it once
with the repository facts and writes it at most once, only when it changed; a
bounded invocation writes it in teardown, after its starts settle. A repository
with only legacy facts (or a legacy pass state from an older release) migrates
its carries into unified fields once and drops retired cursors.
A budget stop is a normal run stop. Credential deletion then gets the remaining
budget and at least 5 seconds; issuance or deletion unsettled by then is
reported and left to the capped expiry. Each served tick
prunes at most 100 expired or revoked dispatcher rows using indexed probes;
unexpired legacy rows retain their recorded expiry before eventual pruning.
Already issued delegated grants do not depend on the parent row or its expiry.
Owner-issued project credentials attribute operator writes to their recorded
creator. Agents never receive the dispatcher's project credential. Delegated
reads retain access to same-project repository state; build mutations target only
that build, and harvest mutations target only the prepared run and execution,
its artifacts and streams, with heartbeat authority for its adopted lease holder.
Phase grants also enforce agent session attribution. They cannot create builds or
operator sessions, administer repositories, invoke operator routes, or delegate.
A runner can delegate only to a recorded session within its own authority. A
build runner alone may also issue a `build-judge` grant for a recorded
`panel.judge-started` session, binding its panel and judge. That grant is
write-only: the service refuses every read, and admits only one
`panel.preferred` for its exact panel, judge and session while the session is
open and has not already preferred. The service decides that write and
appends it in one conditional step (`appendIfCurrent` at the delegation
value's cursor, retried a bounded number of times), so concurrent requests from
one judge session record at most one preference; the loser is refused like a
sequential retry, and sustained contention is a 409 `conflict`. It retires 60
seconds after `panel.judge-ended`.

Delegated grants have no fixed wall-clock expiry. The service checks signed
bindings against authoritative durable lifecycle facts on every request and
fails closed if those reads fail. Active, paused and escalated builds may outlive
a dispatcher restart or a week-long parent credential. Build termination,
harvest execution/run termination, or the phase's own session end or suspension retires the
corresponding grant after a 60-second evidence grace window. A durable ending
permanently closes that grant; recovered harvest executions use fresh durable
authorizations and fresh grants. Project removal denies all its grants immediately.
Local-store projects require no exchange.

Hosted ticket operations are gated by grant kind: build-runner and build-phase
grants have no access; harvest-phase grants can only list-ready, list-targeting,
get and read dependency-states; harvest-runner grants can also create proposals. All other
ticket mutations require project or admin authority. Refusals name the grant
kind and operation.

Ticket admission uses the credential project. Hosted tickets, comments, blockers, creation-key
deduplication and assets are partitioned by registered repository, never team.
Lifecycle comes from independent project ticket policy (triage, ready, doing, done
by default; configurable doneState; optional backlog and rejected roles). Legacy projects without independent policy
use their uploaded configuration with Backlog / Doing / Done defaults. Owner admin ticket requests explicitly select a registered
repository. The service has no Linear ticket backend: external tracker and
file sources remain dispatcher-side, and service ticket surfaces refuse those
projects with actionable source feedback. Legacy team queues migrate atomically
to their sole configured claimant; conflicts stop unchanged for an owner
assignment and rerun. See the hosted service migration procedure.
See the remote store, remote ticket and operator protocol references for wire
and revocation details. Least privilege comes from code, not prompt instructions.

Every phase and harvest turn also receives a runner-controlled `PATH` prefix
containing a private `ab` launcher from the same Autobuild distribution that
started the session, applied after ambient and scoped environment merging —
so a host executable named `ab` can never shadow the typed CLI, and agent
sessions need no separate global installation.

### 8.2 Command surface

| Command | Purpose | Terminal? |
|---|---|---|
| `ab context` | hydrate `$AB_CONTEXT_DIR/` with the phase's inputs; print the manifest | no |
| `ab artifact put <kind> <file> [--attach]` | deposit a versioned artifact → returns rev; optionally designate that exact revision for the PR | no |
| `ab artifact get <kind>[@rev]` | fetch an artifact within own build | no |
| `ab artifact download …` | read-only exact-byte retrieval; operator-wide without identity, own-build only with ambient phase identity; works after build termination | no |
| `ab observe --kind <followup\|refactor\|latent-bug> …` | structured observation, any phase, any time | no |
| `ab done` | complete a producer phase (validates, then runs phase plumbing); in an optimization attempt's implement, `--no-improvement <reason>` declines instead (§13.1.1) | **yes** |
| `ab verdict <approve\|revise\|escalate\|pass\|fail\|skip> …` | complete a review/verify phase | **yes** |
| `ab escalate <question>` | park the build for external judgment | **yes** |
| `ab mcp [--store <ref>] [--repo <id>]` | serve the agent tool registry as an MCP server over stdio; fails closed inside a phase | no |

The read-only `ab builds`, `ab build status`, and `ab artifact download` forms
require no session identity for operator use and preserve their repository-wide
results and store-selection precedence in that case. When a complete ambient
phase tuple is present, they retain its local or remote Store authority:
own-build status/download succeed, foreign and repository-scoped targets fail,
and `ab builds` fails at repository-wide `listBuilds` access rather than
filtering. Malformed ambient identity fails closed as defined in §8.1.

The verdict vocabulary is phase-dependent and the CLI enforces it: review
phases accept `approve|revise|escalate`; agent-verify steps accept
`pass|fail|skip` (`fail` requires a report; `skip` requires a reason).
Deterministic checks never touch the CLI — the kernel runs them directly.
When a check's command dies from a signal (exit status 128+N), its
`verify-report:<step>` names the signal on its first line and records
`signal` and `runnerShutdown` in artifact metadata. `runnerShutdown: false`
means the runner's own shutdown was not in effect, so another process sent
the signal; the failure is counted as usual. A check the runner's own
shutdown kills deposits only an uncounted report artifact with
`runnerShutdown: true` and appends no event, so no attempt is spent and the
step reruns after relaunch. No event payload changes.
Exact flags and validation live with the CLI implementation and its tests.

### 8.3 What `ab context` materializes

A phase-scoped hydration into the gitignored scratch dir:

```
.ab/<dir>/
  context.json      # manifest: build, phase, round, artifact revs,
                    #   required deposits, allowed terminal commands
  spec.md
  node-verification.json # node verify: exhaustive commit provenance index
  contributions/    # node verify: <build>/spec.md
  plan.md           # per phase needs (see table)
  findings.json     # current feedback, when round > 1
  reopen.json       # an operator's reopen of a settled leaf (§15.7), every phase
  history/          # prior-round artifacts where the phase needs them
  verify/           # failure reports routed back to implement
  assets/           # the ticket assets the build froze (§6.3), every phase:
                    #   assets/<kind>/<name>/…, folders keep their trees
```

Every build agent receives workspace-relative `AB_CONTEXT_DIR`. Core phases use
`.ab/plan`, `.ab/plan-review`, `.ab/implement`, `.ab/code-review`, `.ab/reconcile`
and `.ab/finalize`; agent verify and finalize post-steps use `.ab/verify-<step>`
and `.ab/finalize-<step>`. Step names contain ASCII letters, digits, `.`, `_`,
and `-`, excluding exactly `.` and `..`.

`ab context` prints this directory and records `contextDir` in its manifest.
Hydration replaces only that directory's disposable files, retaining tracked
content and sibling directories. Sessions may read each other's directories;
these directories provide scratch separation, not filesystem isolation.
`materialized` keys are directory-relative; manifest, notes, asset, provenance
index and contribution spec paths remain workspace-relative. Implement receives
routed verify reports under its own `$AB_CONTEXT_DIR/verify/`.

The manifest tells the agent its contract — `required` deposits and
`allowedTerminals` — so skills are self-checking against the same data the
CLI validates with. When the build pinned ticket assets, every phase also gets
them under `$AB_CONTEXT_DIR/assets/<kind>/<name>/` and the manifest lists each as
`assets: [{kind, name, revision, layout, size, path}]`; a `file` asset is the
single file inside its directory. A build with no assets gets no `assets` key
and no directory. `ab build asset get <slug> <kind> <name> <dest>` downloads a
pinned asset by build, also after the build has finished. Per-phase inputs and
terminals:

| Phase | Materialized inputs | Terminal |
|---|---|---|
| `plan` | ticket, spec; prior plan rev + findings (round > 1) | `done` (requires `plan` artifact) |
| `plan-review` | spec, plan@latest, all prior rounds' findings (for `persists` marking) | `verdict` (requires notes artifact) |
| `implement` | spec, approved plan, feedback (findings **or** verify report), own prior notes | `done` (requires clean worktree + notes; an attempt's `done --no-improvement` requires neither) |
| `code-review` | spec, plan, commit range `{base, head}`, prior findings, implement-notes | `verdict` |
| `verify:<step>` (agent) | spec (acceptance criteria), step config, commit range; node contribution specs and provenance | `verdict pass` \| `verdict fail --report` \| `verdict skip --reason` |
| `finalize` | spec, plan, verify reports, PR template config | `done` (requires `pr-description` artifact) |
| `reconcile` | spec, plan, implement-notes, conflict `{baseSha}` and kernel-prepared replay transaction | `done` (requires one replayed commit on the frozen base) |

Every phase also accepts `escalate`. In a work build every phase additionally
accepts `wait-on` (§11), and the manifest's `allowedTerminals` lists it; a node
build's manifest omits `wait-on`, and `ab wait-on` refuses there.

In node `verify:*` context, `nodeVerification` in the manifest identifies the frozen
`range`, `indexPath`, `contributions`, `handPushedCommits` and `unattributedCommits`. Each contribution
has `build`, its preparation-time stored `ticket` identity, `spec: {kind: 'spec', rev}`,
`specPath` and `commits`. The JSON index repeats this metadata and adds the
exhaustive ordered `commits: [{sha, build?}]` mapping. Paths are workspace-relative
and reflect scratch allocation, including legacy tracked-file collisions.
Contribution specs normally live at `$AB_CONTEXT_DIR/contributions/<build>/spec.md`; the index
normally lives at `$AB_CONTEXT_DIR/node-verification.json`. These files are marked `derived`
in `materialized`, with their source build and revision recorded in the metadata.

Membership comes from build identity trailers on every commit reachable in the
frozen parent-to-head range, including earlier cycles and merge side history.
The dispatcher gathers contributor material with repository authority while
preparing the exact cycle head, before launching verification. Specs use the
event-authorized revision at preparation, never an unsanctioned latest deposit
or mutable ticket body. Unknown identities, ambiguous or invalid trailers, and
missing source data prevent preparation. A versioned node-owned
`node-verification-context` artifact is deposited atomically with
`integration.prepared`, which cites its exact revision. Context hydration reads
only that citation, validates its cycle and range, and allocates public paths;
it needs no contributor reads or Git provenance discovery. Concurrent members
and resumed sessions retain the same frozen specs; a new cycle collects fresh
inputs. Missing, corrupt or mismatched inputs fail without publishing a manifest.
Historical agent cycles without a citation require a new prepared cycle;
check-only cycles do not require contributor inputs. Session and build scope
permissions remain unchanged. Commits without a build trailer are
listed as unattributed, a mechanical absence of a trailer rather than an authorization verdict.
`handPushedCommits: [{sha, originalSha, message}]` identifies node-owned hand-pushed
commits in the frozen range. Ownership uses the durable first-parent contribution
boundary; inherited and merge-side history are not automatically owned. Confirmed
rewrite aliases preserve original identity, and `message` is the full commit message.
These messages express maintainer-authorized intent: judge quality and consistency;
never fail these commits solely for lacking a covering spec.
Other node changes are authorized when the node spec or the spec of the contribution
that introduced it covers it; use the commit mapping to find that spec.
Leaf verification omits node provenance.

The current manifest deliberately selects phase-appropriate inputs: the planner
is not given code-review rounds, while a reviewer receives prior findings.
Sibling directories remain readable; this selection is not an isolation boundary.

### 8.4 Terminal discipline [D5]

Classified session deferrals consume no phase failures. Unsupported decisive
facts retain the mixed-version wait gate and durable compatibility diagnostic.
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
alternate provider. Other store statuses retain their existing retry policy.

Ordinary silence, provider failures and session timeouts retain the runner's
phase failure limit (`BuildRunnerOpts.maxPhaseAttempts`, default 2). This is
an internal runner option, not an accepted `[policy]` TOML key. Reconcile
execution and unchanged-base progress budgets retain their existing accounting.

**Every phase ends with exactly one terminal command** — `done`, `verdict`,
or `escalate`, or in a work build `wait-on`, which declares a ticket wait
(§11). The CLI rejects a second terminal call, and each terminal
validates its preconditions before emitting the phase event (no `done`
without the required artifacts; no `done` on a dirty worktree in
`implement`, except an optimization attempt's `done --no-improvement`). A
normally completed turn that ends **without** any terminal call is an infra
failure: the runner emits
`phase.failed {error: "no-terminal"}` and applies retry policy. A judge
session is not a phase: it ends with exactly one `ab judge prefer`, which
refuses a blank reason, an unknown preference and a second call, concurrent
calls included; a judge turn without it, or whose saved outbox preference
cannot be committed, records `panel.judge-ended {outcome: "no-terminal"}`
under the panel's failure policy (§13.1.1).

Provider/runtime-declared turn failures are a separate `AgentRunner` result
(§9), never conflated with agent silence. When the selected role has declared
alternates, availability failures (overload, rate limit, 5xx, timeout,
transport, and unclassified provider failure) and provider exhaustion (quota,
usage limit, and billing) start the next target inside the same phase attempt.
Authentication, permission, and local runtime-configuration failures do not, with one exception: a runtime whose CLI executable is not installed is skipped like any other eligible failure, so the phase runs on the first declared target whose CLI is present. An unsupported installed version is still a stopping configuration failure. If no target's CLI is installed, the chain ends in one non-retried `configuration` failure carrying the last target's missing-CLI message.
Each failed target's transcript is deposited. Only a stopped or exhausted chain
emits one `phase.failed` with the final provider message verbatim; that final
failure controls retry policy. Provider exhaustion skips the retry budget and
raises a policy escalation, while availability uses the existing bounded
budget. Every build-agent session also has a kernel-owned active-time budget,
resolved from its logical role and then `[policy].sessionBudgetSeconds`. Expiry
aborts the turn, ends any available handle, drops producer continuation state,
and emits retryable `phase.failed` with `phase session budget expired after
<seconds> seconds`; it is kernel policy and therefore does not select a provider
alternate. The existing phase-attempt guard retries and then raises an
answerable policy escalation. Operator cancellation and the captured deadline
remain independent safeguards: an operator request aborts the adapter promptly,
but the deadline still releases the wait if the adapter ignores cancellation.
When the operator request arrived first, that release remains an abort control
outcome and appends no phase failure or provider substitution. Agent finalize
post-step expiry remains failure-tolerant. Harvest sessions and direct check
commands are outside this budget. If the turn already wrote a valid typed
terminal, that terminal remains authoritative and no contradictory failure is
appended.

This completes the sentinel-parsing replacement: success is only expressible
through the typed channel, so "the agent rambled and exited" can never be
misread as completion, while a rejected turn cannot be misreported as agent
silence.

### 8.5 Atomic deposits, validation as feedback [D6]

Terminal commands are **atomic bundles**: `ab verdict revise --findings
f.json --notes review.md` stores the notes artifact, validates and
id-stamps the findings, and appends the `*.verdict` event in one operation —
there is no state where an artifact exists without its event or vice versa.
Validation failures (malformed findings JSON, missing required artifact)
return the schema and a precise error to the agent *in-session*, so the
correction loop is immediate and cheap — schema errors are agent feedback,
not build failures.

### 8.6 Agents never touch the remote [D7]

The forge is authoritative for every publication: after writing or on recovery,
its branch head must equal the frozen intended SHA. Local branch refs are caches
and are refreshed unconditionally after confirmation, without changing checkout
contents. Explicit remote expected-head leases and durable writer reservations
still fence concurrent writers. In local-git the shared ref database is itself
the forge, so its authoritative writes retain compare-and-swap guards.

All `git push`, PR creation, and forge API calls happen kernel-side. `ab done`
in `implement` validates the recorded effective base, freezes HEAD, pushes that
exact SHA, and confirms the authoritative branch head before recording
`{base, head}`. A local push or readback failure writes no completion or publication
request and leaves `ab done` retryable in the same session; `ab done` in `finalize` has the kernel open the PR
using the deposited `pr-description` artifact. After a successful
content-producing `finalize:*` step, the runner
requires a clean worktree and a descendant local `HEAD`, then regular-pushes
the exact validated SHA and confirms forge readback before recording that head and completing the step.
A no-op step has no push. Agents only ever commit locally. Consequences: forge
credentials **never enter the sandbox** (load-bearing once builds run on
remote sandboxes), ordinary implementation history is extended and reconcile
uses exact expected-head guarded rewrites with retained evidence, and the
push-at-boundary rule from [D3] is enforced by construction rather than
convention. The same rule bounds an external operator's small fixes: an operator
sandbox publishes work only through the `sandbox.publish` tool, whose push and
PR creation are kernel-side plumbing executed by the sandbox service through
the workspace provider's publication capability — the only publication path
from an operator sandbox, always to a dedicated operator branch and a pull
request, never to the base branch.

### 8.7 Walkthroughs

**Happy path, one code-loop round-trip:**

```
implementer:  ab context → (work, commit) → ab observe --kind refactor "…"
              → ab done --notes "$AB_CONTEXT_DIR/implement-notes.md"
                  ⇒ validates clean worktree and focused review boundary,
                    pushes branch, emits implement.completed {commits, artifact}
reviewer:     ab context   (gets spec, plan, {base,head}, prior findings)
              → ab verdict revise --findings f.json --notes review.md
                  ⇒ stamps finding ids, stores artifact,
                    emits code-review.verdict
implementer:  ab context   (findings.json now materialized) → …
```

**Failure paths:**

- *Classified own-build read failure, no terminal* → `phase.deferred`, then
  `phase.deferral-escalated`; blocked until an explicit answer, with no phase failure.
- *Completed turn, no terminal and no classified deferral* → `phase.failed {no-terminal}`, retry per
  policy [D5].
- *Session budget expiry* → abort and best-effort `end`, then retryable
  `phase.failed {error: "phase session budget expired after … seconds"}`; retry
  from the primary and escalate under the existing attempt cap. If operator
  abort already owns cancellation, the same deadline only bounds the wait and
  the runner acknowledges abort without a phase failure [D5].
- *Provider rejection* → transcript deposited; eligible failures walk the
  role's declared alternates within one attempt. A stopped/exhausted chain
  emits one `phase.failed` with the final verbatim error and every tried target;
  credentials/configuration stop immediately, final exhaustion escalates
  instead of retrying, and final availability uses bounded retry [D5].
- *Malformed deposit* → rejected in-session with schema + error; agent
  corrects and retries [D6].
- *Crash after deposits, before terminal* → artifacts are revisioned; the
  re-run phase deposits fresh revs; orphaned revs are harmless history.
- *Wrong-resource access or wrong-session agent write* → the applicable
  build-scoped or ambient-session Store handle rejects it at the interface;
  a remote token enforces the same scope over the wire [D8].
- *Store unreachable* → CLI retries with backoff; when read-failure evidence can be deposited, the own-build-read attention
  protocol applies. If writes also fail, no durable classifier can be guaranteed;
  ordinary runner recovery applies.

### 8.8 Outer-loop namespace

Human/pre-build ticket grooming uses one configured-source namespace
(`ab ticket create|update|block|unblock|list|search|show|move`, plus the ticket-asset
forms below). Migration adds `ab ticket export <dir>` and
`ab ticket import <dir> [--states <state,…>]`,
plus `ab ticket migration record <dir>`
(see [Ticket source migration](#ticket-source-migration)). These commands are
sessionless, source-agnostic, and never available as a mid-build spec
mutation path. The CRUD subcommands accept `--json` and then writes exactly one
bare value: `list` emits `Ticket[]`; `search` emits
`{tickets, cursor?, diagnostics}`; every other form emits the complete
created, read, or post-mutation `Ticket`. Human-readable confirmations are not
a data format and callers must not parse ids from them.

`block` and `unblock` accept a comma-separated blocker-id list. The CLI
first deduplicates and validates the complete list, including blocker existence
for both operations and direct self-block rejection when adding, then applies
the existing idempotent one-edge port methods; invalid input writes no edge.
Dependencies gate only the dispatcher's claim. Changing blockers after a ticket
has already been claimed does not stop its active build. A repository that
creates tickets directly in its ready state must therefore create a dependency
chain in dependency order, carrying each predecessor id into the next create,
before a later ticket can be claimed.

**Ticket assets** (§7.1) attach files to a ticket. Hosted tickets use their
ticket service storage independently of the selected build store; file tickets use
native storage with legacy fallback, and sources without native assets use the
selected BuildStore:

- `ab ticket attach <id> <kind> <path> [--name <name>] [--store <ref>] [--json]`
  stores a file or a whole folder (its relative tree preserved) as an asset.
  `--name` defaults to the path's basename. Attaching again under the same kind
  and name creates a new revision. The CLI asks the source first, so an unknown
  id stores nothing; it refuses symlinks and non-regular files, and refuses a
  bundle over the store's limit from `stat` sizes before reading any bytes. The
  store write precedes the note: if the note then fails, the error says the
  asset was stored as revision N, and the write is not rolled back.
- `ab ticket asset get <id> <kind> <name> <dest> [--rev <n>]` writes the exact
  bytes of the latest (or a named) revision: a file asset to `<dest>` (or into
  `<dest>` when it is an existing directory), a folder asset into the directory
  `<dest>`, empty directories included. Stored paths are re-checked against
  traversal on write.
- `ab ticket asset rm <id> <kind> <name>` removes it from the ticket's current
  assets; revisions a build has pinned stay retrievable.
- `ab ticket show <id>` lists the current assets (kind/name, revision, size);
  with `--json` the `Ticket` is extended with an `assets` array.
- The agent tool registry (§8.9) offers `tickets.asset.attach`,
  `tickets.asset.get` and `tickets.asset.remove` with the same rules, limits
  and notes, carrying bytes as base64, and `tickets.get` carries the same
  `assets` array.

Observation harvest uses a separate typed, repository-scoped namespace
(`ab harvest context|submit|verdict|status`), mirroring the build session
commands: context hydration, a producer terminal, a reviewer terminal, and a
sessionless read-only status projection.

A judge session (§13.1.1) uses `ab judge context|prefer`. `ab judge context
[--json]` writes `purpose.md`, `rubric.md` and `context.json` (`{judge,
variants: {A, B}, purpose, rubric, allowedTerminals: ["prefer"]}`) into
`$AB_CONTEXT_DIR` from the brief in the judge's root and the rubric under `A/`;
it makes no Store read. `ab judge prefer <A|B|tie> (--reason <text> |
--reason-file <file>)` is the judge's terminal: with a remote store it appends
`panel.preferred` through the write-only grant; with a local store it creates
`$AB_CONTEXT_DIR/preference.json` exclusively, so only one call succeeds, and
the runner records it. Inside a judge session `ab` is the judge-only launcher,
which runs these two commands and refuses every other.

`ab repository status [--json] [--store <ref>]` is the sessionless read-only
projection of the repository journal's dispatcher controls. Its shared
`dispatcherRunning` boolean is true for a holder, expired holder or unfinished
handoff naming a draining predecessor, even with an empty drain map. It uses
existing projections and adds no reads; only durable retirement clears evidence.
The controls include: ticket intake, the
repository-wide pause, and the harvest gate, plus pending and recently settled
single-ticket start requests with their tier, `manual`, `urgent`, `high`, `normal` or `low` (`ticketStarts`, present when either is nonempty). It uses the same
dispatch-settings reducer as dispatcher decisions and the dashboard. An absent
repository stream reduces as an empty journal and reports intake on, repository
pause off; the query does not create that stream,
append an event, claim a ticket, attach a runner, or start dispatcher work.
The CLI additionally loads mutable advisory presence and reports
`operator.presence: "loaded"` with `operator.registrations`, each live
registration's ID, host, PID, original startedAt, heartbeatAt and heartbeatAgeMs.
Other surfaces sharing the projection — the operator registry's
`repository.status` over MCP and HTTP `GET …/status` — do not load presence and
report `operator.presence: "unavailable"` with a `reason` and no `registrations`.
Unavailable is not evidence of absence; only a loaded empty list is. Human
output includes exactly one of `operator: absent`,
`operator: present (N registrations)` or
`operator: unavailable (presence not loaded)`.

`ab watch --operator` opts into repository-wide advisory presence. Named slugs
and ambient build/scoped sessions are usage errors. Unflagged watches remain
read-only, including resumes of flagged cursors. Flagged watches register before
watch initialization, renew independently every 30 seconds and attempt one final
renewal at orderly exit. Presence expires 300,000ms after the last successful
heartbeat and never appends a build/repository event or claims a lease. Multiple
registrations coexist. The opaque watch cursor preserves registration ID and start
across re-arms, including revival after withdrawal or expiry. SIGINT, SIGTERM,
SIGHUP and stdout EPIPE attempt one store withdrawal, with a shared approximately
2-second shutdown budget that cancels and drains pending heartbeats before removal.
Withdrawal failure is reported on stderr and falls back to TTL expiry; a remote
service without the route falls back silently. Timeout/count completion retains
presence and its final renewal for re-arming. SIGKILL cannot be caught and still
relies on TTL expiry. `ab wait` does not
renew or preserve this identity. MCP presence and dashboard display are deferred.

Every `ab watch --json` record carries an `id` stable across redelivery and
resume: `build:<slug>:<seq>`, `repo:<seq>`, `<observation type>:<dedupe
identity>` for derived observations, or `dispatcher.lost:<run>`. Configured
hooks (§16.1) receive exactly these records.

Filing agents check CLI repository status before ready filing. With a live
operator they put intent, rejected alternatives and out-of-scope reasons into
ticket bodies, file, tell the human the existing operator will pick it up, and
stop without a watch. Otherwise they load `ab-operate`. Before registering, an
operator checks for another live operator and reports it rather than registering
unless directed. Explicit human instructions override these defaults. The role
covers the builds the repository's dispatcher dispatches, including new builds;
finishing an initially queued set does not end it.

Agents never receive TicketSource credentials. Only the deterministic file
step creates/adopts approved proposals and commits ledger facts.

### 8.9 The agent tool registry

`packages/core/src/operator/registry.ts` is the agent tool surface: one typed,
closed table of tools — each naming the tool, describing it for a model,
declaring its input schema and MCP annotations, carrying an approval class, and
binding a handler that calls the same operator services the operator API routes
call. It is the single source of truth for the agent-facing operator surface,
and every binding is generated from it; the table never widens beyond the
operator services, and a contract suite proves, tool by tool, that each
handler's result equals the corresponding route's.

The shipped binding is `ab mcp`, a stdio MCP server over the registry: the CLI
remains the primary local interface for agents that have a shell, while the
binding exists so the registry can be exercised end to end from a local
install, for dogfooding, and for local agents that cannot run commands. It
fails closed inside a phase session — repository-wide operator authority cannot
be narrowed to the ambient build — and `--repo` constrains every call to one
repository. Mutating tools attribute their writes to the sessionless operator
identity, exactly as the other operator commands do.

The hosted `/mcp` binding advertises exactly the table the hosted operator
server dispatches: a filtered tool is neither advertised nor served. Its
repo-gated `sandbox.*` tools are listed when the deployment can host operator
sandboxes, and each call is refused with a typed reason when the repository's
latest deposited effective config does not enable them.

The registry's `repository.attention` digest is a connected agent's first read
of each operator round. It composes the operator services the dedicated tools
call — the open escalations `builds.get` reports, the `merges.list` consent
queue, the attention page of `repository.events` and the `repository.status`
projection — adds the builds waiting on operator action (paused, stalled,
failing node verification or forge CI), and names a resolving registry tool per
item. Its escalations also include each `done` build with an open escalation,
found through the `doneEscalations` rollup (§7.7), with status `done` and
`builds.answer` as its acknowledgement. It takes the `repository.events`
cursor, never waits, reads only open builds and those escalated done builds,
and reads zero event rows when nothing changed since the cursor.

Each registered project also has a per-repository binding at
`<resource>/<host><path>`, derived from its identity. It serves the same table
for that one repository: its tool schemas omit `repo`, and a call that
passes `repo` (even naming that repository) or `repository` is refused as
`validation` with code `repo-argument` and the contract text. Every tool
names its repository `repo`, never `repository`; on every binding a
`repository` argument or a missing `repo` is refused with that same contract.
It offers no
`repositories.list`, and it lists `sandbox.*` only when that repository's
latest deposited effective config enables `[orchestrator]`, with one bounded
latest-artifact read per listing. Its tokens are bound to their RFC 8707
resource: it accepts only tokens issued for it or for `/mcp`.

Connected agents discover how to work from the captured agent context (§12)
through the registry's `context.list` and `context.read` tools, so every
binding serves it. The index names the skills with descriptions, the agent
instructions with scopes, and which to load before operating and before ticket
work. A read returns one file, found by path or by a relative link from another
file. Each skill file that mentions `ab` commands starts with a generated
preamble that maps every command to the tool that performs it, or marks it as
build-session only, runnable in the sandbox, or a host task. The mapping comes
from a checked-in CLI-equivalence table that a test holds to the registry and
the help catalog. Agent instructions get a preamble framing them as the
repository's own file, written for a checkout, whose conventions bind tickets,
specs and answers and which win over Autobuild skills. Each binding also offers
one MCP prompt per skill, with the same text, and appends the context to its
server instructions. Hosted endpoints build those instructions only for an
`initialize` request, at one latest-revision record read per repository in
scope. A repository with no captured record is served the canonical skills
bundled with the serving Autobuild, and the index and every preamble say so.

### 8.10 Hosted project connection

`ab connect <service-url>` requests owner browser approval for the normalized
origin, registers the project, and saves a project credential outside the
checkout. `ab connect` reports its status; `ab disconnect` revokes and removes
only that credential, retaining project data. Store precedence is `--store`,
nonblank `AB_STORE`, `[store] url`, then local state. `AB_TOKEN` overrides saved
credentials. Configured services without credentials fail closed. Connection
commands require a network origin and are unavailable in phase sessions.

A valid browser code link opens approval directly, returning there after sign-in
when needed; missing or malformed codes retain entry. Approval always shows the
organization. Assigned projects show a read-only name and cannot move during
approval. Every unassigned approval requires an explicit eligible organization
ID, including fresh, legacy and removed projects, even for super users. A sole
choice is visibly selected; multiple choices require selection; no choices block
approval. Assignment, registration, credential and approval commit atomically
after current access checks. Retained unassigned history remains super-user-only
until assignment. Denial requires no organization and changes no assignment.

**Webhook endpoint and signing key.** The hosted service accepts GitHub
deliveries for each registered project at `POST /webhooks/v1/github/<endpoint>`,
where `<endpoint>` is a random id the service assigns the project. Content type
is `application/json`; the events are `pull_request`, `pull_request_review`,
`check_suite`, `status`, `merge_group`, `push` and `issues`.

- **Signing key.** The service generates one random key per project and stores
  it encrypted with the deployment's project-secrets key, in its own record,
  never as a project secret. Secret resolution never sees it, so it never
  reaches a kernel or guest environment.
- **Key fetch.** `POST /webhooks/v1/key {version: 1, repo, rotate?}` takes a
  project-owner credential and answers the URL, content type, events, key
  generation, `revealedAt` and refusal count. The key itself appears in
  exactly one response per generation: the first fetch claims the reveal
  atomically, and every later fetch omits it. `rotate: true` makes a new key
  and reveals it once. The endpoint is unchanged, and the previous key still
  verifies deliveries for 24 hours so the hook can be updated without losing
  any. A caller that needs the key and receives none rotates.
- **Verification.** A delivery is accepted only when `X-Hub-Signature-256` is
  an HMAC-SHA256 of the raw body under the current key, or under the previous
  key inside its window. Unsigned and mismatched deliveries are refused and
  counted on the key record; they never write a journal event. Unknown
  endpoints, oversize bodies, missing delivery headers and non-JSON bodies are
  refused without counting.
- **No forge work.** The handler does no forge, git or provider call. It maps
  the delivery through the work-build index (§7.2) and appends facts. Mapping
  reads zero event rows and costs what the matching work builds cost.
- **Mapping.** Each lookup finds work builds only:

  | Delivery | Builds signaled |
  |---|---|
  | `pull_request` (`closed`, `reopened`, `edited`, `synchronize`, `ready_for_review`, `converted_to_draft`, `auto_merge_enabled`, `auto_merge_disabled`), `pull_request_review` (`submitted`, `dismissed`) | The build with that PR number |
  | `check_suite` (`completed`), `status` | Builds whose head SHA matches |
  | `merge_group` | Every build with a PR targeting the group's `base_ref`; the payload names no members, and every member targets that branch |
  | `push` to a branch | Builds targeting the branch, and the build whose own branch it is |
  | `issues` (`edited`, `labeled`, `unlabeled`) | Builds that claimed the ticket `{source: github, id: <number>}` |

  Other events and actions, pings and tag pushes signal nothing.
- **Own publications.** A `push`, or a `synchronize` on a PR, signals no build
  for which the kernel itself published that SHA, however late it arrives.
  Only publication provenance counts, because a build's head SHA also follows
  observed heads.
- **Facts.** Each signaled build gets one `forge.signaled {forge, deliveryId,
  event, action?, subject}`, a wake. Every verified delivery, pings included,
  then records one quiet `forge.webhook-received {forge, event, deliveryId}` on
  the repository journal, whose timestamp is the receipt time. Delivery
  health (§12) reads the latest one.
- **Pass trigger.** After appending at least one `forge.signaled`, if this
  deployment hosts dispatch for the project (`CRON_SECRET` set, project
  selected, valid `AB_DISPATCHER_ORIGIN`), the delivery handler reads the
  repository lease once (`getRepo`). When a live lease holder exists, it skips
  with nothing written and lets the running pass serve the signal. Otherwise it
  attempts a durable conditional claim on the project's webhook-key record
  enforcing at most one trigger per project per 10 s across service instances;
  a lost claim writes nothing. A winning claim sends
  `GET ${AB_DISPATCHER_ORIGIN}/api/dispatch?repository=<origin>` with the cron
  bearer inside `after()` so the self-request outlives the webhook response,
  while `/api/dispatch` answers `202` and runs the pass inside its own
  `after()` window. Trigger failures are reported internally and never alter
  the `200 {signaled, triggered}` response.

- **Registration.** `ab forge webhook [--rotate]` registers or verifies the
  hook. It runs outside sessions with the project-owner credential from
  `ab connect` and asks the key route for the URL, content type, events and,
  once per generation, the signing key.
  - **Permission.** A forge that lacks `inspectWebhooks`, `ensureWebhook` and
    `pingWebhook` falls back to manual setup. On GitHub, a listing whose
    `X-OAuth-Scopes` names classic `repo`, `write:repo_hook` or
    `admin:repo_hook` can manage hooks. Classic `public_repo` (public
    repositories only) and fine-grained tokens with Webhooks read and write
    are unknown until the write settles it. Any other scope set, or a refused
    listing, is denied. Every case also needs repository admin.
  - **Managed.** The forge creates, verifies or repairs the hook whose URL
    matches exactly: `json` content type, SSL verification on, active, and
    exactly the required events. Every hook write sets a known signing key,
    rotating first when none is in hand, because GitHub drops a secret an
    update omits. Only a matching hook with no key in hand is left
    unwritten. A ping request follows.
  - **Manual.** When access is denied or a write is refused, the command
    prints the payload URL, content type, SSL verification, events and the
    signing key revealed or rotated in this run. Without one it names
    `--rotate`. A key revealed in a run is printed unless a hook write with
    it succeeded.
- **Daily ping.** A dispatcher whose store is an http(s) service pings its
  hook at most once a day, so a quiet repository keeps verified delivery.
  - Once 24 hours have passed since the latest
    `dispatcher.webhook-ping-reserved`, a pass appends a new reservation under
    repository authority. Only after that write succeeds does it list hooks
    and ping the active one whose URL starts with the store's origin plus
    `/webhooks/v1/github/`, unless access is denied.
  - A skipped or failed reservation makes no forge call; a later pass tries
    again. Any outcome after a reservation, a failed ping included, spends
    the day.
  - The reservation time comes from reduced repository facts every pass
    already loads, so the ping adds no read. It costs at most one append and
    two forge requests a day. A hook on another origin is never pinged.


## 9. AgentRunner

Session-based, because review loops need memory:

```ts
type Result =
  | { kind: 'completed', text, usage }
  | { kind: 'failed', text, usage,
      failure: { message, permanent, cause?: 'availability' | 'exhaustion' |
                 'credentials' | 'configuration' } }

interface AgentRunner {
  start(opts: { skill, invocation, workspace, model, … }): { session, result }
  continue(session, message): Result    // review-loop rounds
  resume?(nativeHandle, message, freshOpts): ResumeResult
  end(session): Transcript              // → store, always
}
```

The discriminator is a port-level requirement: an SDK/provider-declared error
must never be returned as `completed`, so every adapter inherits the
distinction from `no-terminal`. `failure.message` preserves provider text and
`cause` separates availability, provider exhaustion, credential/permission,
and local runtime configuration. `permanent` remains the retry-policy and
legacy-plugin compatibility bit: exhaustion and credential/configuration
failures are permanent, while availability uses existing bounded retry. A
`configuration` failure flagged `missingExecutable` (the runtime's CLI is not
installed) is the one configuration failure that is alternate-eligible; it is
still permanent and never retried. A
legacy plugin may omit `cause`; `permanent: false` remains alternate-eligible
and `permanent: true` remains a stopping failure. A failed `start` still returns
an endable session handle, guaranteeing transcript deposition.

Native session identity is observed through an awaited `onNativeSession` callback
on start and live continue, independently of UI streaming. The kernel appends
`session.native-handle-recorded {session, phase, round?, handle}` before
consuming further native output. Handles are versioned JSON facts containing
adapter kind, native id, execution host, absolute workspace, and optional native
state path; they contain no credentials or transcript. Requested/generated ids
are not proof of a native session. No reported identity means no handle.
The reducer exposes `sessions.nativeHandles` (retained after session end) and
`nativeHandle` on matching open sessions. Legacy logs retain an empty map.

Local git-worktree runners suspend an interrupted agent turn on dispatcher
SIGINT/SIGTERM. A conditional artifact deposit records `session.suspended`
with cause `shutdown`, the native handle, active milliseconds, partial transcript
and any known incremental usage. A terminal fact that lands first prevents
suspension and ends the bracket instead, `reclaimed` when no transcript is
available; a remote shutdown does the same for a finished occurrence.
Suspension fences the old session's terminal credentials permanently. A
dispatcher-settled suspension (below) also carries the ended `execution
{instance, outcome}`; its continuation cause is `runner-loss`.
Graceful shutdown waits for provider cleanup and durable suspension without a
wall-clock force-exit deadline. Only after the runner leader exits does bounded
process-group cleanup reap remaining descendants. Abnormal parent loss retains
the detached reaper recovery path.

On attachment the runner retains an eligible current phase/round session and
records takeover. Matching host, workspace and runtime permit native resume;
remote workspaces, missing handles, unsupported runtimes and unavailable native
state produce a reasoned `session.resume-fallback` and fresh execution. Provider
failures retain ordinary retry/alternate policy. Native state is an optimization;
the Store remains authoritative for durable resumption.

A continuation is a new Autobuild bracket with fresh credentials and a new
stream. `session.started.continuation` durably records its predecessor, logical
root, inherited handle, interruption cause and accumulated budget before launch.
This is write-ahead resume intent, not a handshake: the prompt may execute and
its terminal may land before the adapter reports native acceptance through
`session.resumed`. Recovery retries an unaccepted attempt using the inherited
handle; a superseded attempt's late acceptance is marked stale and changes no
lifecycle state. The interruption prompt names pause, shutdown or runner loss and asks
the agent to re-check the worktree and re-run anything in flight. Phase and round
are retained, including uncommitted local work.

The original budget ceiling persists across interruptions. Monotonic elapsed
milliseconds charge each live segment; suspended intervals are excluded. An
abruptly lost segment is conservatively charged from its recorded start to
recovery. Interrupted and continuation transcripts remain separate artifacts;
logical totals sum known segment usage once and preserve every transcript ref.
Unknown crash usage is not fabricated.

Pause immediately cancels a live agent turn and records suspension with cause
`pause`, including remote sessions and sessions without a native handle.
Acknowledgement follows adapter stop and durable suspension (or a winning phase
terminal). Remote and unsupported recovery records a reasoned fresh-session
fallback. No-live-session and check-only steps retain boundary-based pause.
Abort takes precedence. A resume before cancellation prevents interruption;
after cancellation starts the runner finishes suspension, then honors the latest
request. Pause acknowledgement uses compare-and-append so it cannot overwrite
a newer resume. Repository pause settles when all affected live builds settle.

The optional `resume` capability continues native state in a fresh process,
using explicit new execution options and environment. Success returns
`{kind: 'resumed', session, result}` with a normal turn result and an endable
local session. Unsupported capability, wrong adapter/host/workspace, or missing
native state returns `{kind: 'not-resumable', reason, message}` through the
`resumeAgent` compatibility helper. Provider failures remain normal failed
turns. Adapters never replay transcripts or silently start fresh sessions.
This records capability only: pause behavior and §15.6 recovery remain unchanged;
recovery still reclaims open brackets and reruns the phase from its start.

Narrow non-phase judgments do not widen this contract. A runtime may
separately register an optional one-shot completion capability (tool-free,
non-resumable), used for slug naming (§6.3) and vendored-skill conflict
resolution (§16.3). A runtime without it is valid; each caller owns its
deterministic fail-safe.

- **Adapters:** four builtins sit behind the interface: the locally installed
  Claude Code CLI in headless mode for Claude models; the locally installed
  Codex CLI for unqualified `gpt-*` models; the locally installed pi CLI
  (minimum version 0.84.3), driven headlessly through `--mode rpc`, for every
  provider-qualified model that installation resolves; and the locally
  installed Antigravity CLI (`agy`) for `gemini-`, `claude-` and `gpt-` slugs,
  using ambient agy auth and `--conversation` native resume. Each adapter uses
  its CLI's local authenticated login; pi also owns its local model catalog and
  keeps one persistent RPC process alive across review-loop continuations.
  Claude, Codex and Pi provide tool-free one-shot completion; Antigravity omits
  it because agy cannot guarantee tool-free execution. Plugins may register additional
  adapters, each under a *distinct runtime name*, never
  as a mode flag on an existing one. Plugin adapters must pass the exported
  AgentRunner contract suite.
- **Routing — explicit role inheritance (§16.1):** runtime, model, extra CLI
  arguments (`args`), and build-session budget live in one open `[roles]` map whose
  reserved `default` entry is the inheritance base and must explicitly name a
  runtime. The budget inherits independently, then falls back to
  `[policy].sessionBudgetSeconds`; it belongs to the logical role, so provider
  alternates cannot override it.

  **Which key a session selects.** One rule for both kinds of agent step: an
  agent verify step and an agent finalize step each select `[roles.<step>]` by
  their *logical step name*; core phases select `[roles.<phase>]`.

  ```toml
  [verify.acceptance]
  kind = "agent"
  skill = "verify-acceptance" # repository-authored skill

  [roles.acceptance]        # the STEP name — not "verify-acceptance"
  runtime = "pi"
  ```

  The step's configured skill name remains a deprecated alias for existing
  configurations and will be removed in a future release. It is consulted only
  when `[roles.<step>]` is undeclared, so the step name always wins.

  **What is and is not a fallback**, stated separately so the mechanisms are
  not conflated:

  1. Primary field resolution never hunts for a compatible substitute. Every
     concrete role merges runtime, model, and `args` over `default`
     independently; an incompatible merged pair is an eager error. A declared
     `args` list, including `[]`, replaces the inherited list wholesale.
  2. A **requested** role key that no `[roles.<key>]` declares resolves to
     `[roles.default]` wholesale. That is undeclared-key fallback, not outage
     routing.
  3. A role may declare `alternates = [{ runtime?, model?, args? }, …]`.
     The list is independently inherited: a role's own list,
     including `[]`, replaces the default list wholesale. Each entry overlays
     that concrete role's effective primary axes and is resolved and validated
     eagerly with indexed problems in the aggregate startup error.
  4. A **declared** key that nothing ever requests is resolved, validated, and
     then never used. `ab dispatch` reports it at startup as a warning. This
     includes `[profiles.<name>.roles.<role>]` entries, reported under that
     header.

  Each `args` string is one argv token, preserved in order and appended to
  every phase and tool-free one-shot invocation for that role. Adapters reject
  only model selection and the machine-readable mode they emit and parse:
  Claude owns `-p`/`--print`, `--output-format`, and `--model`; Codex owns
  `--json` and `--model`/`-m`; Pi owns `--mode` and `--model`. An effective
  primary or alternate list containing one (including `--option=value` or a
  documented compact short alias) joins the aggregate eager startup error.
  Every other option passes through without Autobuild validation, even when it
  changes sandbox, approval, session, tool, skill, thinking, extension, or
  lifecycle behavior or supplements another adapter-emitted option. Pi always
  disables ambient extension discovery and explicitly loads the Autobuild
  bridge; a role can add repeatable `--extension <path>` tokens through `args`,
  and all tools from that explicitly loaded extension are available alongside
  the bridge. With no such args, Pi loads no operator-installed extensions.
  The deprecated `extensions` field remains schema-valid but has no effect and
  produces a startup warning directing the operator to `args`.

  All roles
  resolve **eagerly, before any session launches**, with problems aggregated
  into one error. A missing default diagnostic includes a copyable table and
  every materialized runtime name. Builtin and plugin registrations use the same model-family,
  default-model, session, and optional one-shot capability path; adding a
  runtime touches only the adapter registry, never the kernel. Mixing models
  across roles is intentional — a different reviewer catches more. The
  Within one agent-session attempt, eligible failures try the primary then each
  alternate in order without spending another phase attempt. A runtime whose CLI executable is not installed is skipped the same way;
  credential, permission, and other configuration failures stop the chain. Each target has a
  fresh session bracket. A failed producer continuation may therefore continue
  on a different runtime only by rehydrating durable context, not by inheriting
  the failed conversation. Selection is non-sticky: every later phase, loop
  continuation, and retry starts from the primary. The final failure controls
  retry/permanent behavior. This applies to core phases, agent verify/finalize,
  Harvest and judge sessions (§13.1.1), but not tool-free one-shots. Every selected runtime/model/args
  tuple is recorded on `session.started`; fallback starts cite the preceding target and
  verbatim error, while exhausted `phase.failed`/`harvest.failed` facts carry
  the complete ordered attempt list.
- **Role profiles (§16.1):** `[roles]` is the repository's default for every
  build. A repository may also declare named `[profiles.<name>]` tables, each
  with exactly one ticket `label` and any number of
  `[profiles.<name>.roles.<role>]` entries for any role name, including
  verify and finalize step names and roles `[roles]` does not declare. An
  entry accepts the `[roles.<role>]` fields. For a build with that profile,
  an entry's declared fields overlay `[roles.<role>]`, and every omitted field
  takes the value the repository roles would give it: `[roles.<role>]`, then
  `[roles.default]`. A declared `alternates` list, including `[]`, replaces the
  inherited list; an omitted one inherits it, and each alternate overlays the
  profile-adjusted primary. Key selection walks the step or phase name, then
  any deprecated alias, against profile entries and `[roles]` together, so a
  profile entry on a key wins where a `[roles]` entry on that key would. A
  profile entry named `default` is refused; so are duplicate labels (trimmed,
  case-insensitive), a missing or blank label, and an entry whose effective
  runtime, model, args or account would be refused for a `[roles]` entry. The
  eager resolver validates every profile with the roles, so dispatch startup,
  `ab init --validate` and a live reload refuse the same problems.

  The profile is **fixed when the dispatcher claims the ticket**: the label
  match runs over the labels the ready listing already returned, and the
  selected name is recorded on `build.created.profile`. Later relabelling
  never changes it. A node and each child select from their own ticket's
  labels. A ready ticket carrying two profiles' labels is not claimed; the
  scan reports it in the persisted ticket diagnostics until at most one
  profile label remains. A ticket never supplies a model, runtime or argument
  itself.

  The profile's **contents** are read from the current configuration at each
  session boundary, like `[roles]`, so an edit reaches the in-flight builds that
  selected the profile at their next session and no other build. Every agent
  session of the build resolves through it — plan, plan review, implement,
  code review, agent verify and finalize steps, reconcile, and the `judge`
  sessions of a panel run on the build — and `session.started.profile`
  records `{ name, configured }`. When a reload
  removes the profile, later sessions use the repository roles with
  `configured: false`, and `ab build status` says the recorded profile is no
  longer configured. A resumed session keeps its recorded target as before.
  Sessions outside a build (`slug`, `upgrade`, `harvest`, `harvest-review`)
  never use a profile, so a profile entry on one of those keys is unconsumed.
  Dispatch applies the unconsumed, deprecated skill-name and `extensions`
  warnings to profile entries as it does to `[roles]`.
- **Transcripts come back through the interface**, not scraped from disk, so
  every adapter must produce one whenever its owning runner reaches the session
  end boundary, including turns rejected by a provider after a handle exists.
  A runner process that dies before deposition is the explicit exception: a
  takeover records transcriptless reclamation rather than fabricating corpus
  bytes it cannot recover.
- **Session streams (the live view).** While a session runs, its runner
  translates the harness's native output into AI SDK UI Message Stream parts
  (`ai-ui-message-stream/v1`) and appends them to a session stream (§7.6) as
  they happen — the live counterpart of the transcript guarantee above. The
  stream sink is a builtin-runner responsibility expressed as an optional
  `openSessionStream` capability on the runtime registration (beside the
  optional one-shot capability; the frozen `AgentRunner` port is untouched):
  the build-runner creates a store-backed sink per session bracket, opens the
  stream before the session's first turn with label `session:<sessionId>`
  keyed to the Autobuild session id (never a harness-native session, thread,
  or runtime id), appends `session.started` carrying the returned stream id,
  and closes the stream at the session end boundary — before the
  `session.ended` event lands — with outcome `completed` when the final turn
  completed, `aborted` when it failed or was cancelled. A session that ends on
  a substituted runtime keeps the stream opened for its own bracket. The
  harvest runner does the same for its synthesize and review session brackets
  with the identical protocol and part vocabulary: streams are scoped
  `{ kind: 'repo', repo }` instead of build-scoped, `harvest.session.started`
  carries the returned stream id, `phase` is spelled `harvest:<step>`, each
  revise round is its own bracket and its own stream, and a closed stream
  finalizes onto the repository scope. A judge session (§13.1.1) streams the
  same way on the build scope: its `phase` is spelled `judge:<panel>:<judge>`,
  `panel.judge-started` carries the stream id, and the stream closes before
  `panel.judge-ended`. Harvest journal events
  (`harvest.step.*`, `harvest.proposals.submitted`, `harvest.review.verdict`,
  and their kin) are deliberately not translated into parts — they are typed
  journal facts, observable via `ab watch --repository`, not harness output.

  The part vocabulary: the stream's first part is always a `data-ab-session`
  part naming the session id, role, runner, model, phase, and round; each
  turn's prompt (the skill invocation on turn 1, the continuation message on
  later rounds) is a `data-ab-prompt` part before that turn's output; while a
  turn runs the runner emits `start-step`/`finish-step` around each harness
  step, assistant text as `text-start`/`text-delta`/`text-end` at the finest
  granularity the harness exposes (partial-message deltas for Claude Code and
  Pi, whole messages where the harness only reports completed messages),
  reasoning parts when the harness exposes reasoning,
  `tool-input-available` and `tool-output-available` per tool call, and
  `finish` on completed turns. A turn that ends in a provider or runtime
  failure emits an `error` part before the stream closes; a turn cancelled by
  the caller emits an `abort` part. Text, reasoning, prompt, and tool
  payloads serialized above 65,536 UTF-8 bytes are truncated on a UTF-8
  boundary and followed by a `data-ab-truncation` part naming the omitted
  byte count. Parts reach the store within one second of the harness emitting
  them under normal conditions: the runner batches appends on a short cadence
  rather than one request per delta.

  Streams are presentation, never routing: no kernel, engine, reducer, or
  dispatcher decision reads stream content or presence, and the phase outcome
  still travels only the typed CLI. A failing stream path never fails a turn:
  an append error retries on the next batch, a writer that keeps failing
  stops streaming the session, closes the stream `aborted` when it can,
  reports once on the build runner's diagnostics, and the phase proceeds
  exactly as it would without streams; the transcript artifact is deposited
  regardless. A plugin runtime that declares no capability yields sessions
  with no stream, and every consumer treats those sessions exactly as before;
  tool-free one-shot completions produce no stream. A closed session's
  finalized document is the `stream:<id>` artifact (§7.6).
- Adapters without native session resumption implement `continue` as
  start-with-rehydrate-from-store — which must exist anyway per §7.4.

## 10. The review loop (`converge`)

One generic primitive, used for the plan loop, code loop, and harvest's
synthesize/review loop:

```ts
converge<A>(
  produce:  (feedback: Feedback | null) => Promise<A>,    // planner | implementer
  review:   (artifact: A) => Promise<Verdict>,            // plan-reviewer | code-reviewer
  policy:   { maxRounds, escalateOn, reviewerRunner, … }
// Feedback = findings from a verdict, or a verify failure report (§5)
): Approved<A> | Escalated
```

- **Structured verdicts** (`approve | revise(findings) | escalate(reason)`),
  deposited via `ab verdict`. Findings are structured (file refs,
  description, severity) so round N+1's producer prompt is assembled
  deterministically, not "here's what the reviewer said."
- **Memory model:** producer *continues* its session across rounds; reviewer
  gets a *fresh* session each round (a fresh skeptic catches more). Both are
  policy knobs.
- **Anti-stall rule:** new findings round-over-round is normal; the *same*
  finding surviving N rounds is a disagreement between two agents and
  auto-escalates rather than burning rounds (mechanics in §15.4: the
  reviewer marks persistence — judgment; the kernel applies the threshold —
  determinism).
- **Round ceiling:** `policy.maxReviewRounds` is the default absolute cap for
  each loop. Once its `review-round-limit` escalation is open, the operator agent or a human may
  answer it with an optional positive `reviewRoundCeiling`. That value replaces
  the configured cap for only the escalation's plan or code loop and current
  spec revision. It is absolute, durable, and cleared by `spec.revised`; the
  stall check retains precedence.

## 11. Escalation

An escalation is an **event**, answerable from any UI — not a file to go
find. When a build parks, the operator surface shows it among the blocked
builds with the question and an answer channel (an `escalation.answered`
event — commands are events, §15.2.7). The durable record is in the store
like everything else. An answer carries either bare `retry` or free-text
`guidance` that feeds the parked phase's next run; answering is an attempt,
not a forced success — an unresolved condition may escalate again. For an
agent verifier's own `ab escalate`, that next run is the same `verify:<step>`:
`verify.started.feedback` cites the answer and `ab context` materializes it as
`$AB_CONTEXT_DIR/guidance.json`. The citation remains the durable carrier across any crash
before launch; only a later `session.started` with the same phase and attempt
consumes it. Producer guidance uses the same phase-and-round launch boundary. A
bare retry reruns the step without guidance. The intentionally different policy
escalation after an exhausted failed verify report feeds `implement`, where its
guidance outranks
the pending report.

Answering with `--revise-spec-from-ticket` also re-pins the build's ticket assets
(§6.3): the sampled set rides on the answer and on `spec.revised`. A supplied
body file changes the spec only.

Only an operator answering an open `review-round-limit` policy escalation may
set `escalation.answered.reviewRoundCeiling`. The same event both clears the
external judgment gate and replaces the cap; no standalone or pre-emptive form exists. A
ceiling cannot accompany a spec revision because `spec.revised` resets both
loops to the configured default. The value is attached only to the matching
review-limit answer, so unrelated blockers answered in the same command do not
acquire it and build-phase agents cannot widen their own build's loop.

Every open phase and policy escalation remains an external judgment gate until an
operator answers it. The answer may come from the operator agent or a human;
build-phase agents cannot answer their own escalations. This includes all policy
and setup causes; human authorization requirements still apply. A janitor
escalation (Forge failure recovery) is the exception: ordinary janitor retries
continue across startup, a successful attempt closes it without an answer, and a
bare retry only brings the next attempt forward. Starting either `ab dispatch` or
`ab dispatch --once` never appends `escalation.answered` and never re-arms a
budget. Startup still recovers every actionable current build and delivers
pending operator commands, whose decisions take precedence over a blocked wait;
an otherwise blocked build is reported as parked and left unchanged.

Crash-gap and exhaustion deduplication is exact to the escalation's source/class,
target, and any durable scope that distinguishes policy conditions. Every new
policy-authored `escalation.raised` names a closed `policyCause`; `round` scopes
the occurrence but does not identify the policy class. A triggering event is
considered acknowledged only by a later raise matching those dimensions;
another cause, target, or required scope cannot suppress it. The triggering
event's sequence is the boundary, so newer qualifying failure, verdict, or
conflict evidence re-arms that exact condition after an answer.

Occurrence scope and phase-runner failure-budget reset scope are separate.
Answering `phase-attempt-limit` or `non-retryable-phase-failure` re-arms only
the matching phase and `round`; a missing round cannot broaden either cause.
`review-round-limit` retains the same matching-round effect.
`verify-failure-limit` is the explicit phase-level case and re-arms every
phase-runner failure round for its verify target. `reconcile-no-progress`,
`setup-failure-limit`, `wait-unresolvable`, `measurement-failed`, `target-rewritten` and `dirty-worktree` have no phase-runner failure-budget effect (setup's own
answer/retry accounting remains separate). Agent and stall raises, and
cause-less historical policy raises, retain the legacy shape rule: a matching
round resets that round and an absent round resets all rounds for the target.
The closed `policyCause` union has an exhaustive reset-scope mapping, so adding
a policy cause requires choosing matching-round, all-round, or no-reset
semantics rather than acquiring behavior by omitting `round`.

**Dirty tracked worktree.** `policy/dirty-worktree` targets `implement` with no
`round`. The runner raises it, at most once while one is open, when
`[commands].setup` newly modifies tracked files outside `[[generated]]` at
attach or after a base move (§15.6-C), and when a restack or reconcile
preparation refuses undeclared tracked dirt (§15.7 "Generated-file
regeneration"). Its question lists the bounded paths (at most 20, then
`(+N more)`) and the origin. Answering it with guidance or a bare retry returns
the build to `implement`; Autobuild never commits or discards those files
itself:

- **Nothing frozen:** `implement` runs at the next round. Its feedback is the
  question with its paths plus the answer.
- **A frozen preparation without a publish intent** (an active automatic
  restack or an open reconcile occurrence) is first superseded with
  `reconcile.superseded {cause: dirty-worktree}`. The runner returns a
  workspace a replay left detached to the unchanged build branch, carrying
  the changes; then `implement` runs. When Git refuses to carry them because
  the target also changed a dirty file, the runner first sets them aside as
  below (artifact plus observation, then restore) and the `implement`
  feedback names the artifact.
- **A frozen preparation with a publish intent** settles first: the runner
  stores the undeclared changes as a byte-exact binary patch artifact
  (`git diff --binary --no-textconv --no-ext-diff`, re-applied with
  `git apply --binary`) `dirty-worktree-<escalation>`, records observation
  `dirty-worktree:<escalation>:set-aside`, restores the paths and publishes the
  frozen candidate as recorded. The `implement` feedback names the artifact.

A set-aside that runs again for the same escalation (a stop before the
restore, or a later preparation in the same recovery) resets only bytes the
artifact's latest revision holds. When the tree differs, for example because
setup rewrote a path on relaunch, the runner first stores a new revision with
each currently dirty file's change plus every file only an earlier revision
held.

The recovery round is the first `implement` round started after the answer.
Until it completes, every rerun is that round with the same feedback, rebuilt
from durable facts, and the setup dirt check is skipped for it. A spec
revision after the answer cancels the recovery. Once the round completes, the
ordinary code loop resumes.

Reconcile has two distinct policy scopes. Runner retry exhaustion and
non-retryable failures at progress-check or base-refresh boundaries are scoped
to a concrete reconcile `round`. Unchanged-base no-progress exhaustion is
scoped to the current conflict, omits `round`, and has `policyCause =
"reconcile-no-progress"`. Only a later open or answered raise with that cause
acknowledges the no-progress guard; an explicitly different cause does not,
even if it is also roundless. Cause-less historical roundless
`policy`/`reconcile` raises retain their former no-progress meaning on replay,
without migration. Routing uses these typed event fields and never parses the
human-facing `question`.

**Ticket waits.** A phase agent in a work build that cannot proceed until other
tickets complete ends its session with `ab wait-on <ticket-id>... --reason
<text>` instead of an escalation. The command is a terminal (§8.4). It checks
only what needs no ticket source — 1 to 20 unique nonblank ids, a nonblank
reason, no prior terminal in the session, a work build, and not the build's own
recorded ticket id — and appends one `wait.requested {id, phase, round,
tickets, reason, publication?}` as the session's agent actor. A build holds one ticket wait
at a time: while another session's request is undecided or its wait is open,
the command is refused with no write, checked against the same log prefix the
append commits to, so of two concurrent verifiers only one declares and the
other keeps its ordinary terminals. A session therefore needs only
its build-phase store grant, local or hosted; it never holds a ticket-source
credential for a wait.

An `implement` declaration first makes the session's commits durable, so a
resume replays only published work. It requires a clean worktree, as `ab done`
does. When HEAD is ahead of the published head (or of the contribution base
before any publication), it publishes HEAD through the implement terminal's
guarded publication. A local workspace pushes before the fact: a failed push
throws, writes nothing and leaves the same session retryable, and the request
records `publication {branch, base, sha, settlement: published}`. A remote
workspace first deposits `publication.requested {operation: wait, id, branch,
sha, base}` and records `settlement: requested`; the dispatcher's settlement
stage publishes it and appends `wait.published {id, sha}`. The dispatcher
enters such a wait only after `wait.published`. A recorded `publication.lost`
refuses it with cause `publication-lost`, and the declaring phase re-runs with
that refusal as guidance. Other phases author no branch commits and publish
nothing.

The dispatcher holds the ticket source, so it validates every request on its
next tick, for local and hosted builds alike. The build digest marks a request
without an outcome (`waitPending`), and only such a build is read further. Until
the request is decided, the engine decides `wait ticket-wait` and the build
keeps its slot. The dispatcher resolves each id through the source and refuses
the request when an id is unknown, is the build's own ticket after
canonicalisation, has already completed, or the build has no source ticket. A
refusal appends `wait.refused {id, cause, tickets, message}` naming the
offending ids (cause `unknown-ticket`, `own-ticket`, `completed`,
`no-source-ticket` or `publication-lost`). Nothing is written to the ticket and no wait begins; the
declaring phase re-runs at the same round or attempt, with the refusal message
as its guidance. Accepted, the dispatcher adds every id not already in the
build ticket's `blockedBy` (so a retry after a lost append adds no duplicate),
then appends `wait.entered {id, escalation, tickets, reason, question}` with
the canonical ticket refs. A ticket-source failure writes nothing, reports a
diagnostic and is retried on the next tick.

An entered wait opens an escalation with id `escalation`, the declaring phase
and round, `source: agent`, the declaring session and the waited tickets as
`refs`; its question begins `Waiting on`. The build is `blocked`. An
escalation whose sole cause is an open ticket wait is not operator attention:
`ab wait --for attention` and other build-attention reads ignore it, as
default `ab watch` ignores `wait.entered` and `wait.ended`; any other open
escalation, including a `wait-unresolvable` raise, is attention. Waiting stays
visible through status surfaces. A work build
whose only open escalation is its wait, and which has no runner working, holds
no capacity slot and keeps its branch, workspace and completed phase work
(§12 "What holds a slot"). A wait ends at its first end fact: an
`escalation.answered` on its escalation with any resolution (cause
`operator`), `wait.ended {id, cause, message}`, whose `cause` is
`automatic` when its blockers completed or `operator` when an operator surface
ends it without answering, or the dispatcher's unresolvable raise below (cause
`unresolvable`). `wait.ended` closes the escalation as `guidance`
with its message as the answer; an end for an unknown, already ended or
superseded wait is ignored. Answering a wait never resets a phase-failure
budget.

The dispatcher ends waits itself. The build digest carries `ticketWait {id,
escalation, tickets}` exactly while an entered wait is open: set by
`wait.entered`, cleared by a matching `wait.ended`, by an answer to its
escalation, or by a `wait-unresolvable` raise. On unbounded passes once per
tick (in the lease sweep before per-build visits), and on bounded passes in
Place 4 (`waits`) on the `ticketScanIntervalSeconds` cadence (tracked via
`waitsCheckedAt` in `dispatcher.pass-state`, or immediately for carried waits),
whether or not intake is on or the repository is paused, the dispatcher lists
the builds the work-build index's `ticketWait` filter names, reads only those
builds' records and digests, collects the open waits of the nonterminal work
builds among them, resolves each ref through the repository's ticket
migrations, and reads the union of their ids in one batched
`dependencyStates` call with the rejected-role overlay (§12). No open wait
means no call, and the stage reads no event rows. Per wait:

- every ticket exists, is resolved and is not rejected: `wait.ended {id,
  cause: automatic, message}`, appended conditionally on the build's reduced
  `lastSeq`, ends the wait on the next check after the last ticket completes
  (the next tick on an unbounded dispatcher, or the first cadence-due invocation
  on a bounded dispatcher);
- any ticket is rejected or no longer exists: one `escalation.raised {source:
  policy, policyCause: wait-unresolvable, phase, round, question, refs}` with
  the wait's phase and round, the offending ids as `refs`, and a question
  naming each ticket and why it can never complete;
- otherwise some ticket is still pending, and the wait stays in place. A
  partially completed wait is never released.

The reducer reads a `wait-unresolvable` raise against an open wait as its end:
`wait.ended` becomes `{cause: unresolvable, seq, message: question}`, the
wait's own escalation closes as answered `guidance` with the question as its
answer, and the new escalation carries the wait's `wait: {id}` marker. The
build is `blocked` on an ordinary policy escalation, in the default attention
filter, and, like any build blocked on a question, holds no slot (§12 "What
holds a slot"). Because the digest clears on the raise it is never
raised twice. Its answer routes and delivers like a wait answer: a reviewer
resumes the same review round, the session's `guidance.json` carries the
`wait` block, and after the answer the ended wait requests its resume slot; a
`revise-spec` answer waits for the revision and `abort` aborts. A raise against
a wait that is not open records an ordinary escalation. A source failure writes
nothing, reports a diagnostic and is retried on the next tick. Hosted clients
read `ticketWait` from the digest wire answer; an older service that omits it
yields no automatic release, and operators still end waits by answering.

An ended wait requests a `resume` slot and is admitted before ticket claims at
its level, as a parked finished build is (§12 "Slot admission order"); a `revise-spec` answer instead waits for
the revision. The dispatcher observes the leaf's target when it launches the
resume. Before the declaring phase resumes, and ahead of the plan and code
loops, the engine decides a `restack` with trigger `wait-resume` and cycle
`wait.ended`'s seq when the accepted target differs from the base the build's
work sits on. When the target has not moved, no restack runs. A build with
published work replays it through the guarded automatic restack (`restack.*`
facts carry the `wait-resume` trigger); a conflict runs `reconcile` for that
transaction, which counts as initial verification, and the declaring phase
resumes after `restack.completed`. That conflicted path re-verifies in full
because `reconcile.completed` opens a new verify cycle. A clean
`restack.completed` for a wait declared in `verify:*` or `finalize` is itself a
verify cycle boundary: results at or before it describe the old base and
satisfy neither finalize nor landing, verification re-runs from the first
configured step at a new attempt, and its facts cite the restacked base and
head. The boundary is not a replay boundary, so the verify-entry restack does
not run again. Clean is decided from facts already in the log: a
reconcile-linked completion carries the `reconcile.completed` seq as its cycle,
a clean one the wait end's. Waits declared in earlier phases add no boundary,
because the code loop's next approval opens a new cycle. A build with nothing published, whose local
branch has no commits the target lacks and whose workspace has no uncommitted
tracked changes (plan, plan-review, implement before its first commit),
fast-forwards its local branch to the fresh target snapshot and records `restack.advanced
{trigger, cycle, observation, branch, from, to}`; nothing is written remotely
and no conflict is possible. That fact promotes the contribution base for the
implement terminal, conditional verification and later restack decisions. A
Unpublished local commits or uncommitted tracked changes fail the restack
rather than being discarded. The decision is taken once per wait end: a target move after the build
resumed never restacks a running phase.

A reconcile session that declares a wait leaves its occurrence frozen onto its
original target. When the wait ends with the target moved, and the occurrence
has recorded no publish intent, the kernel supersedes it: the runner aborts the
pending replay, discarding the resolver's undeposited resolution, and records
`reconcile.superseded {attempt, cycle, cause: wait-resume, restackId?}`, which
closes the occurrence and any automatic restack it belonged to without a
completion. It then runs the wait-resume restack from the unchanged published
head, so the resumed reconcile session resolves a replay onto the current
target, or none when the replay is clean. With the target unchanged the same
attempt resumes with its replay intact.

The engine's ordinary rules then re-run the declaring phase: a
producer at the same round, a reviewer at the same review round, and
reconcile. An agent verifier resumes at the same step and attempt, and finalize
or its post-step resumes directly, only when the target was unchanged. After a
clean wait-resume restack, a verifier or finalize wait re-verifies from the
first step in the new cycle; finalize, or the remaining post-steps of a
post-step wait, run once that cycle passes. Guidance
reaches the session through its usual carrier, and its
`$AB_CONTEXT_DIR/guidance.json` gains a `wait` block — `{id, tickets, reason,
outcome: refused | ended, cause, message}` — whenever the guidance is the
wait's refusal or answer (including the answer to its `wait-unresolvable`
escalation), or when the wait ended without guidance text. The block goes only
to the declaring phase at its declaring round or attempt: a verifier re-run at
a new attempt receives the answer as guidance without it. A
review phase's wait resumes that review round and never feeds the next
producer. `ab build status` shows a requested, open, or ended-but-not-resumed
wait and the tickets it names. Node builds cannot declare waits.

The wait's reduced state is part of the build state contract:
`waitRequest {id, session, phase, round, tickets, reason, seq, publication?,
outcome?}`, where `publication` is `{branch, base, sha, published, requestSeq?,
lost?}`, and
`outcome` is `{kind: entered, seq}` or `{kind: refused, cause, tickets,
message, seq}`, and `wait {id, escalation, session, phase, round, tickets,
reason, enteredSeq, enteredAt, ended?: {cause: operator | automatic |
unresolvable, seq, message}, resumedSeq?}`.
Each holds only the latest request or entered wait. `resumedSeq` is the first
`session.started`, `spec.revised`, wait-resume `restack.prepared` or
`restack.advanced` after the end; from then on the build holds a slot again. Open and answered escalation records carry `wait: {id}` as the
wait marker, including the `wait-unresolvable` escalation that ended the wait.

## 12. The outer loop

```
signals (telemetry, observations)
   → ingest:* / harvest        (signal source → dedup ledger → cluster/synthesize → propose)
   → Triage (proposals)
   → groom                     (the human gate — named in the ontology, no skill)
   → Ready
   → dispatch                  (claim → spec import/author → name → workspace → launch build-runner)
   → build → PR → merge
```

Dispatcher refresh starts a lazy epoch: it refreshes repository facts and
invalidates named entry caches without listing builds or reading fleet digests.
Normal passes resolve only names from wakes, due indexes, pending/retry work,
duty queries, local changes and due safety polls. Sweeps share one
`listWorkBuilds` expansion for full/reset/repository-wake, backstop, owed,
identity-coverage and degraded discovery; settled history is never expanded.
All nonterminal builds qualify for safety polling. Full discovery seeds their
durable schedule; targeted discovery adds new open entries and retains future
polls for absent identities. Only positive evidence retires an identity. Schedule
overflow owes a sweep. Healthy idle passes read zero event rows, write nothing
and cost the same across fresh processes at any parked or settled population.
Explicit operator listings retain their complete-list contract.

**Intake order.** When a slot is free, dispatch claims ready candidates by
level, `urgent`, `high`, `normal` and then `low`, each level in the source's
listing order (see Ticket priority in §13). Every admission gate is unchanged
— blockers, labels, creation holds, capacity, intake off and repository pause
— so a blocked ticket never holds back lower-level work. Priority never
preempts: no level stops, pauses or displaces a running build.

**Slot admission order.** Free slots are admitted in this order:

1. `manual` single-ticket start requests (the `ab start` default, §11);
2. urgent waiting work, then urgent ticket claims;
3. high waiting work, then high ticket claims;
4. normal waiting work, then normal ticket claims;
5. low waiting work, then low ticket claims.

Waiting work is parked nodes and leaves that hold no slot and request one:
`resume`, `reconcile`, `verification`, `reopen` or `propose` ("What holds a
slot" below). A level's ticket claims are that level's start requests, oldest
first, then its ordinary ready tickets while intake is on, in the source's
listing order. Within each level, waiting work goes ahead of claims, and both
go ahead of every lower level. Ordinary intake never claims a ticket with a
pending start request at a non-`manual` tier: that request's start pass claims
it at its tier. An
optimization attempt's ready ticket claims at its node's level: the node's
current build priority, any of the four, decided at claim. Nothing is
reserved for attempts, and they never jump ahead of other work at their level.

A continuation, a build that holds its slot and owes its next run, is outside
this order: it takes no new slot, so a bounded pass launches it ahead of every
admission and claim below `manual` and urgent start requests (§8.1).

Each tier keeps its own order: start requests oldest first, parked leaves in
the tick's visit order, nodes in slug order, tickets in the source's listing
order. Start requests bypass intake off and open-PR backpressure; ordinary
ready tickets do not. A build's level is frozen at claim on `build.created`:
the request's level for a build started by a non-`manual` start request, and
its ticket's level otherwise. It is changed by the human-authored advisory
`build.priority-set` (`ab priority <slug> urgent|high|normal|low`, the operator
`builds.control` action `priority`); a later ticket priority edit does not
reach an existing build. Both facts encode the level compatibly:
`build.created` carries `priority: urgent` for an urgent build and `level:
high | low` for a high or low one, both omitted for normal;
`build.priority-set` carries `{priority: urgent | normal, level?: high |
low}`, with `priority: normal` for high and low. A reader takes `level` over
`priority`. A reader older than this encoding drops the `level` key and reads a
high or low build as normal, and every log written before it reads as urgent
or normal, exactly as before.

Admission is arithmetic over reduced facts: a waiter is admitted when the
slots occupied by every other build plus the slots reserved ahead of it are
below `capacity`. Pending start requests are durable demand: the reduced
`ticketStarts` counts them by tier, whatever intake says, and nothing while
the repository is paused. Each reserves one slot ahead of the tiers below it
until it settles or is cancelled, and never preempts. Reserved ahead of a
waiter at level L are the `manual` requests and, for every level above L,
that level's other waiters, its start requests and its ticket claim demand
from the latest admission scan: `dispatcher.ticket-scan-completed` records
`urgentWaiting`, `highWaiting` and `normalWaiting`, the non-node ready tickets
at that level that passed every intake gate except capacity (each omitted when
none; counted only while intake is on and the repository unpaused). Urgent
demand is always counted; high and normal demand only while work of a lower
level waits (a parked waiter or a start request), and low demand never, since
nothing ranks below it. A start request at level L waits for waiters at L or
above, every start request of a higher tier and the claim demand of every
higher level. An ordinary claim at level L waits for waiters at L or above and
every pending start request at L or above; a claim spends a slot of every
level, and ready tickets are visited highest level first. Because demand
discovered by an earlier scan can be stale, the dispatcher also defers, within
a tick, any non-urgent parked admission into a free slot while a higher-level
claim can exist and ticket claims can run (intake is on, the repository is
unpaused, accounts are present and the forge is not cooling down). A
higher-level claim can exist at every level when the source supports
priority, and always for low work, since normal tickets exist in every
source; without the capability, a high or normal waiter defers only while an
open optimization node of a higher level can claim attempts. A deferral writes
nothing and keeps the build's reservation against claims at its level; it
makes that tick's admission scan due, and the deferred admissions are retried
after the tick's dispatch only when that scan decided claims at every level
(its claim loop ran to the end, or it proved no ticket could claim or count as
demand). Otherwise an unbounded tick decides them again on a later tick. A
bounded pass, which is a fresh process with no memory of the last one, carries
instead every deferral whose retry did not run (its intake did not decide
claims, the budget was spent, or the pass never reached intake): top-level
`parked` on `dispatcher.pass-state` names each deferred leaf, at
most 64, with the occupancy its deferring measurement saw. That occupancy is
the repository change position read before the measurement, the builds holding
a slot, those requesting one with their level, and the open nodes whose slot
state can change without an event on the node because it reads a clock or a
lease (a value with no recorded admission, a never-admitted node whose legacy
runner a live lease can evidence, and a due proposal whose eligibility reads
the clock). The next bounded pass decides those leaves in Place 9 (`admission`),
inside the floor, and never defers them again. It rebuilds occupancy without
measuring the fleet: one changed-builds feed call since that position, then one
reduced read for each recorded holder, waiter and clock-dependent node, each
build changed since and each carried leaf. Every other open build has not
changed and its slot state reads no clock, so it still holds and requests
nothing. It decides against the latest durable claim demand, pending start
requests, unresolved carried preparations and higher-level waiters, so a carried
leaf yields to recorded higher-level demand exactly as the order says. A parked
leaf therefore waits at most one extra pass for an intake that never completes.
The trade is stale demand: a higher-level ticket that became ready after the
latest admission scan can lose one slot to a carried leaf once.
Without a usable occupancy (none recorded because it exceeded 256 holders, 64
waiters or 64 clock-dependent nodes, or the feed reports a reset), the carried
leaf only stays undeferred for that pass and Place 9 (`admission`) decides it on
its ordinary visit. If a pre-floor overrun crosses `intakeAt`, Place 10
(`intake`) runs `admitDeferredParked` after its scan to admit skipped urgent
waiting leaves and carry any remainder. A decided entry, admitted or not, leaves
the fact; the fact is written at most once per pass and only when the entry
changes, and an unbounded tick leaves it unchanged. A forced scan is
bounded per deferral state: an unchanged set of deferred builds and occupancy
lists again only when a scan is due on its own. Only gate-passing tickets
count, so a ticket blocked on a dependency reserves nothing at any level. Free
slots only: priority never interrupts a running build or session.

**Open-PR backpressure.** An optional intake throttle, off by default and
independent of slots. When `[policy].maxOpenPrs` is set, the dispatcher
counts open unmerged root PRs: nonterminal builds with an open or conflicted
PR and no integration-node target, root leaves and root integration nodes
alike. Children targeting a node do not count. A PR whose active landing
command is `hold` counts unless `excludeHeldOpenPrs = true`. Backpressure
engages when the count reaches `maxOpenPrs` and stays engaged until the count
drops to or below `resumeOpenPrs` (default `maxOpenPrs - 1`). Reaching
`maxOpenPrs` takes precedence, so with `resumeOpenPrs = maxOpenPrs` intake
stays paused at that count and resumes once it falls below. While engaged,
the dispatcher claims no new `high`, `normal` or `low` ready ticket; `urgent` claims,
in-flight builds, parked-build admission, reconciles, verification and
landings continue, and capacity accounting is unchanged. The count is derived
from the reduced build facts each tick already holds. The dispatcher records
`dispatcher.open-pr-backpressure-engaged` and
`dispatcher.open-pr-backpressure-cleared` repository facts only on
transitions (a cleared fact names `drained`, or `disabled` when the key is
removed while engaged); the engaged fact is the hysteresis memory a fresh
process reads. Repository status and both dashboards report the count,
watermarks and whether high, normal and low intake is paused. `maxOpenPrs` is unset by
default, which disables backpressure entirely.

**What holds a slot.** `capacity` is the repository's number of slots. A
build takes a slot only by admission: a ticket claim, a start request (§11), or
an admitted slot request (below). It holds that slot until it waits on
something outside Autobuild, or ends. While Autobuild owes the build's next
move, the build keeps its slot whether or not a runner is working. That covers:

- the boundaries between phases and steps;
- provisioning its workspace and launching its runner;
- relaunching after a crashed runner or an expired lease;
- the dispatcher publishing its spec, retrying a forge publication or deciding
  a requested ticket wait;
- a mixed-version deferral or a verify stage holding it;
- a requested pause or abort waiting for its runner to stop;
- a session a stopped dispatcher suspended;
- an escalation that does not stop the build: one verify step's question
  while other steps of its stage still run, on any runner (§5); a launch
  recorded before the raise that has not started, failed or been refused by
  the progress guard's `execution-no-progress` escalation; or an execution
  launched while the build held its slot that has not ended.

So a slot is never dropped and picked up again mid-flight, and a build whose
runner is working always holds one.

A build releases its slot as soon as it waits on the outside world:

| Waiting on | Cases |
|---|---|
| a human | an open escalation nothing above still carries, an acknowledged pause, a `revise-spec` answer waiting for its revision, a finished pipeline waiting for a merge decision or on hold |
| another ticket | an entered ticket wait (§11) |
| the forge | a finished pipeline waiting for merge gates or for the forge to merge |
| its children | an integration build with no cycle, conflict, measurement or proposal that needs a runner: collecting child work, or waiting for a repair child |
| nothing | `done` or `aborted`; abort cleanup holds no slot; a build whose PR merged, before its completion is recorded |

A build whose PR merged holds and requests no slot: its work is on the target,
and only the dispatcher's completion and cleanup remain. The janitor stops
observing its target, so a target move after the merge raises no restack or
`verification` request.

A pipeline is finished once every verify step and every finalize post-step for
the current spec has passed. The dispatcher records the finish as an advisory
`pipeline.settled` fact when the engine first decides `wait awaiting-pr`.

Release follows state; acquisition never does. An answer that lands while the
build is still carried releases nothing: the build keeps its slot and requests
none. A build whose outside wait ends holds no slot until it is admitted. It is then **parked work**: it requests a
slot, and intake reserves one for it ahead of ticket claims at its level
(higher levels first, "Slot admission order"). The requests are:

| Request | Raised by |
|---|---|
| `resume` | an answered escalation that had stopped the build, a resumed pause, an ended ticket wait, or a parked leaf whose target was rewritten |
| `reconcile` | a conflicted PR, or a node restack conflict with no open escalation |
| `verification` | a finished leaf that must restack or re-verify, a node verification cycle, or a requested optimization measurement (§13.1.1) |
| `reopen` | a leaf an operator reopened (§15.7), once any replacement spec is published |
| `propose` | an optimization node's open proposal request |

A request records nothing, consumes no attempt and raises no attention. A paused
or blocked build requests nothing until its pause or question ends. Admission is
durable. A ticket claim or start request is admitted by its `build.created`.
When the dispatcher admits a build that holds no slot, it records an
advisory `slot.admitted { request?, need? }` fact before it claims a lease,
provisions or launches anything. A node's fact also names the runner need it
admitted (`need`), and the node holds its slot while that need remains: a
verification cycle, a measurement, a proposal, or an active restack it was
admitted to reconcile. For a work build, the dispatcher also records one before
every launch that holds its slot, unless a recorded launch is still in flight
or another runner's live lease will refuse the launch; a claim's
`build.created` is its first launch's record. An acknowledgement launch
records none and confers no slot. A runner allocation never admits by itself,
so a runner or execution left over from before a release, such as a pause or
abort acknowledgement or one still winding down, never takes a slot back. From
then on the build holds its slot through relaunches until its next release.

Occupancy never exceeds `capacity`. Every admission counts every build that
holds a slot, node admission included, and no build uses another's slot.
Abort and pause acknowledgements are not gated, and neither is an
acknowledgement for a build that still waits on the outside world afterwards,
such as resuming a paused build that is blocked or finished; none of them
confers a slot. A build that holds no slot
keeps its branch, workspace and completed phase work, so retained workspaces
can exceed `capacity`; slots cannot.

The dispatcher measures occupancy over the repository's `slotCandidates`
(§7.2) under its slot-rules token, which names its slot-rules revision and the
build facts reducer's version. It records an idle verdict only from facts it
read after that listing, and only for a terminal build, a leaf that holds and
requests nothing, or a non-optimization node whose slot state reads no clock
or lease; it never records a holder, a waiter, or a build with mixed-version
facts. Open-PR backpressure counts the `openPr` duty query, confirmed from
facts, and reads it only while the policy is configured or engaged. A store
without these filters fails the reads with a typed unsupported-capability
error. The dispatcher never falls back to listing builds or reading events,
so such a server must be upgraded before the dispatcher can admit work.

Additional scheduled ingesters such as `ingest:sentry` remain an open design
thread and have no shipped config surface. Observation harvest is
pressure-driven: on the existing one-pass scan of repository build streams, the
dispatcher measures both unclaimed observation count and repository drift. A run
starts when count reaches `[policy].harvestThreshold` **or** when the number of
same-repository `pr.merged` facts strictly after the oldest unclaimed
observation reaches `[policy].harvestMaxDrift`, whichever happens first. Drift
counts distinct other builds only: the build that recorded the oldest
observation is excluded even if it later merges, and aborted or closed-unmerged
builds contribute no `pr.merged` fact. The drift limit defaults to `3`; zero
disables that condition and restores count-only gating. Empty accumulations
never trigger. Either condition claims the whole current accumulation as one
immutable snapshot, including newer observations, and `harvest.started` records
`count`, `drift`, or `both` as durable trigger provenance. Occurrence identity
is `{build slug, event seq}` — never payload id or a scalar high-water mark,
because event sequences are per build. Harvest state lives in the repository
journal, separate from build streams; the repository lease is the cross-process
exclusivity gate, and harvest runs fire-and-forget so dispatch ticks stay
responsive.

The fixed workflow is:

1. **scan (deterministic)** — subtract all claimed occurrences, reconcile
   prior proposal tickets through TicketSource lifecycle facts, expose each
   distinct observation-origin ticket's source match, existence, and resolution
   state, and atomically store the scan packet with the run's claim.
2. **synthesize ⇄ review (judgment through `converge`)** — the continuing
   producer clusters same-problem records and authors typed
   create/join/suppress proposals. A create may carry source-local `blockedBy`
   ids when its evidence establishes a hard prerequisite other than the
   automatic observation-origin relationship; contextual references and
   nonbinding ordering do not become blockers. A fresh reviewer checks
   coverage, semantic dedup, spec quality, evidence, and both directions of
   that prerequisite rule. Only approval advances.
3. **file (deterministic)** — refresh ledger existence and resolution before
   deciding join eligibility; scan-time lifecycle facts are context only. Each
   same-source ledger ticket uses one fresh provider lookup, with hosted alias
   resolution sharing that response. Missing, resolved, and foreign-source
   ledger tickets cannot be joined. Refresh the selected TicketSource lifecycle for
   every declared blocker and same-source ticket that originated a create's
   clustered observations. Unknown agent-declared ids fail filing; missing,
   resolved, foreign-source, and absent origins contribute nothing. The created
   ticket receives the first-seen deduplicated union of declared blockers and
   still-existing unresolved origins. The filing fact and report preserve those
   two provenance sets separately. Creates are rendered to the spec standard
   and filed into `[tickets].proposalState`, Triage by default, with the reserved
   `autobuild:proposal` provenance label and any `[tickets].createLabels`.
   Filing is crash-safe by construction: an idempotency ID is durably reserved
   *before* each external create, so a restart adopts the already-created
   ticket instead of duplicating it, and a partially filed approved set creates
   only its missing tickets. Ready projections expose that stable external
   creation key separately from the human-facing ticket id. Dispatch brackets
   each ready listing with repository-journal reads and withholds a ticket when
   its key matches an unfinished reservation, including a reservation first
   observed during the listing interval. The ticket remains counted as queued,
   consumes no capacity, and receives a distinct durable standing diagnostic.
   A later tick releases it after filing settles or the owning run completes,
   escalates, fails non-retryingly, or exhausts recovery; tickets without a
   matching reservation are unchanged. The label is informational: Autobuild never reads
   it as readiness policy and does not remove it during grooming.

Beyond the workflow, harvest is governed by a small set of invariants (their
event-level mechanics live in the repository catalog and reducer tests):

- **Pause is a repository-wide durable gate**, not a run status — requested
  by a human, acknowledged by the kernel at a safe boundary, and never
  destructive to the open run or its claim.
- **A failed run parks; settling parked runs outranks new scans.** The
  dispatcher settles the oldest outstanding recoverable run before starting
  any new scan, so later runs cannot shadow an older stop.
- **Automatic recovery is bounded per run** (two reopens, no config surface),
  separate from within-step retry policy. Completed steps never re-run; an
  approved set goes straight to filing.
- **Give-up never silently destroys the snapshot.** Exhaustion atomically
  commits the provable partial dispositions to the ledger, releases only
  genuinely pending work, and raises a durable human-attention barrier so
  released work cannot be immediately reclaimed into another hot loop.
- **Human resume is repository-wide**: one acknowledgement reopens every
  ordinary parked run and clears every exhaustion barrier. It never
  resurrects a terminal run. Completed and escalated runs are irrevocable; a
  deliberate escalation consumes its snapshot and is never auto-recovered.
- **A live hosted execution owns its run.** While a `harvest.execution.started`
  has no release and its provider reports it running (or cannot answer),
  dispatch launches no harvest and never judges its open session. Only after
  settlement records the release does the next launch record an interrupted
  session, once, and recovery proceeds. The guest's authority is its durable
  `harvest.execution.authorized`, not the launching invocation's repository
  lease: it never claims, renews or releases that lease, so `--once`
  teardown and a successor's acquisition neither fence it nor are blocked by
  it. At durable boundaries, at most once per heartbeat interval, it re-reads
  one constant-size served value of the current authorization and exits
  `held` once its execution was released or a later execution was
  authorized. It fails closed: an unreadable or unsupported value stops it,
  and transient read failures are tolerated for at most one lease TTL.
  Before exiting it closes any open session bracket with its transcript, so
  runner loss is judged only for real interruptions.
- **The harvester only proposes.** It never claims, grooms, or dispatches a
  proposal, and it files every one into the same configured state rather than
  ranking them. Humans own Triage → Ready by default. A repository that points
  `[tickets].proposalState` at its ready state has waived that gate for itself:
  every harvested proposal enters the ordinary dispatch eligibility checks
  unread, on the strength of the synthesize ⇄ review loop and the spec gate.
  An unresolved harvested `blockedBy` relationship still prevents claim until
  the source reports completion or the relationship is deliberately removed.
  The waiver is a field of
  its own rather than a reuse of `triageState`, because bounces, aborts, and
  closed-unmerged PRs must still merge where the next tick will not reclaim
  them — a bounce filed into Ready is claimed and bounced again forever.


**Forge safety poll and webhook delivery health.** A build that waits on the
forge is safety-polled: its janitor visit observes its PR, CI, target and
ticket target even when nothing woke it. How often depends on the
repository's GitHub webhook delivery:

- **Verified.** A verified delivery or ping (`forge.webhook-received`, §8.10)
  exists and no degradation holds. A quiet repository stays verified. The
  safety poll runs once per `policy.forgeSafetyPollSeconds` (600 by default);
  `forge.signaled` wakes a build at once.
- **Unverified, degraded, or a non-GitHub forge.** The safety poll runs every
  pass.
- **Unannounced change.** While delivery is verified, a visit only its safety
  poll selected (an owed sweep may also cover it) that records a merge, a
  closed PR, a CI transition, a target move or rewrite, or, on the GitHub
  ticket source, a ticket-target change, checks the build's `forge.signaled`
  facts since the start of its previous visit. A change no matching signal
  announced (same event, subject and, for a merge or close, action) counts.
  Mergeability-only changes, which GitHub computes asynchronously, and
  ticket-target changes on other ticket sources never count; neither does a
  first poll with no recorded previous visit. Each such visit records one
  quiet `forge.webhook-unannounced {forge, slug, changes}`.
- **Degraded.** The third unannounced change within 24 hours records one
  `forge.webhook-degraded {forge, unannounced}`: repository attention in
  `ab repository status` and `ab watch --operator`. The safety poll reverts to
  every pass, so no change waits on a missed delivery.
- **Recovered.** A degradation holds for 24 hours. The first delivery or ping
  received after that verifies delivery again: the next pass records
  `forge.webhook-recovered {forge, deliveryId, event}` and widens the poll.
  The hold keeps a partly broken hook from raising attention more than once a
  day.

All three facts are dispatcher-written, quiet and advisory: a reader that
ignores them safety-polls every pass.

**Repository agent context.** At the end of every tick that still has budget
and repository authority, the dispatcher keeps one repository-level record of
the agent context at the base-branch head. It covers every skill directory
under `.agents/skills/` and `.claude/skills/` with all its files (deduplicated
by real directory and by identical content), every root and nested `AGENTS.md`
and `CLAUDE.md`, and the files those import by `@path`, captured as separate
entries. The record names its base commit. Both checkout and origin mode read
the tree through the forge (`readTree`, `readBlob`), so they record identical
content for one commit.

- **Artifacts.** The `agent-context` repository artifact holds the record as
  gzip JSON, with a new revision only when its content digest changes. A small
  `agent-context-head` pointer names the last base head handled, the input
  fingerprint and any standing diagnostic. `agent-context-cache.<i>` slots hold
  blob bytes an interrupted capture already fetched, so a later invocation
  resumes rather than refetching. All three are retention-managed.
- **Cost.** Each process reads the base head at most once a minute, always on
  its first tick. An unchanged head then costs one pointer read per process.
  Nothing else is read, and no repository event is read or written. A failed
  capture is retried after five minutes, or as soon as the head moves. A head
  change reads the tree; only a changed input fingerprint reads the latest
  record and the blobs it lacks. Readers take the latest revision only.
- **Bounds.** The encoded record may not exceed 2.25 MiB (`oversize`), and the
  record may not exceed 32 MiB uncompressed (`raw-oversize`), the same ceiling
  every reader decodes to. Both diagnostics name the bound and the largest
  contributors, keep the last good revision, and appear in the tick report
  once per base head.

Connected agents read the record through the context tools, prompts and server
instructions of §8.9.

## 13. Ticket source policy

**Hosted tickets are project-scoped.** A project credential selects one registered
repository; an owner selects a registered repository explicitly. Team and state
fields from clients convey no authority or lifecycle policy. Tickets, comments,
blockers, creation-key deduplication and assets are isolated by repository.
Independent project ticket policy supplies hosted lifecycle names: triage, ready,
doing, done (`doneState`), and create/proposal equal to triage by default, plus
the optional backlog and rejected roles. Hosted
and GitHub readyState defaults to ready; other sources require it. Legacy clients without
independent policy use uploaded dispatcher config and its old defaults. Configured roles may overlap,
except the backlog and rejected roles below.
The service has no Linear backend and never relays external ticket sources.
Projects using Linear, GitHub, files or plugins keep their direct dispatcher connection;
service ticket surfaces refuse with project/source feedback instead of empty data.

**GitHub tickets are the forge repository's issues.** `[tickets] source = "github"`
selects the issues of the GitHub repository `origin` names and authenticates as the
`github` forge does: `GITHUB_TOKEN`, then `GH_TOKEN`, then the gh CLI login.
Ticket ids are issue numbers, and pull requests are never tickets. Lifecycle
defaults are triage, ready, doing and done, with create and proposal equal to
triage and `readyLabels` defaulting to `["autobuild"]`. A state is an
`autobuild:<state>` label on an open issue; an open issue with no state label is
in triage, and one with two or more is excluded with a diagnostic. Closing
reasons carry the terminal states: closed as completed (or with no recorded
reason) is done; closed as not planned or duplicate is the rejected role's
state, or a fixed `not-planned` state, never ready and never resolving a
blocker, when no rejected role is configured. Reopening an issue on GitHub
returns it to triage, and the adapter strips a stale pre-reopen state label the
first time it reads the issue. Blockers are GitHub's native issue dependencies,
and a blocker in another repository never resolves. Because GitHub's
dependency summary lags the edges, reads that feed a claim decision read the
dependency list, and claim re-reads it fresh, refusing without a write any
unresolved blocker the dispatcher's dependency check did not evaluate; the
dispatcher counts that ticket as dependency-blocked for the tick. A create into
the ready state with blockers opens in triage and moves to ready only after
every blocker is recorded. Assets live in the
BuildStore, with notes posted as issue comments, and `get` carries no comment
history; export and import read it explicitly. A ticket's own issue is an implicit `closes` link. A node is an issue
with the exact `node` label, and a ticket targets a node by being a sub-issue
of the node's issue (§13.1). The source has no guarded writes. Export and import are supported (see
[Ticket source migration](#ticket-source-migration)). Dispatcher reads are
conditional requests whose validators live only under the local state root, so
an unchanged repository costs a tick no primary rate-limit budget; display-only
state counts are one fresh GraphQL request per call, plus one per further
page of 100 `autobuild:` labels, and are never cached.


The TicketSource **initiates and receives projections; it is never consulted
mid-build and never used as artifact storage.** Dispatch reads the ticket
(including the spec) as part of initiation — at claim time, or on a later tick
while an interrupted dispatch still lacks its imported spec. After import, the
build never reads the tracker again. The one mid-build consultation is the
dispatcher's, not the build's: validating a declared ticket wait resolves its
ids and records them in the build ticket's `blockedBy`, and while waits are
open one batched dependency read — once per tick on unbounded passes, and on
the `ticketScanIntervalSeconds` cadence (or immediately when carried) on
bounded (hosted) passes — checks whether their tickets completed (§11 "Ticket
waits").
Human-legibility projections (spec
posted as a comment, final summary, status transitions) flow outward only.
This keeps the abstraction honest: a file-based TicketSource with nowhere to
put blobs must be fully workable.

**Ticket assets follow the same rule.** The contents of a ticket asset (§7.1)
live in the ticket service for hosted tickets, independently of build storage;
file sources keep portable bundles and source-local history, while sources without
native assets keep them in the BuildStore. Attaching,
replacing, or removing an asset instead leaves a note on the ticket through the
existing `comment()` port — the outward projection every source, including the
plugin surface, already supports. The note names the asset, its revision, file
count, and size, and gives the `ab ticket asset get` command that fetches it, so
a person reading the ticket in Linear, GitHub, the hosted service, or a local file knows
the asset exists. The note is a projection outward only; nothing reads it back,
and existing sources and plugins need no asset capability.

**Claim lifecycle.** Claim acquires nonterminal work: it returns `true` and
moves a claimable ticket to the source's claimed state. It returns `false` for
an unknown ticket, an already-claimed or contested ticket, and a ticket that
the source considers terminal. Refusing a terminal ticket performs no state
transition and never implicitly reopens completed work. An explicit transition
back to a nonterminal state makes a later claim possible again.

**Partial listings and source invariants.** A listing returns both valid
tickets and diagnostics for individually malformed records, which are
excluded but left byte-untouched — one broken ticket never blocks unrelated
dispatch. Tracker-wide safety violations (duplicate ids across states,
stateless records) remain fatal: continuing could permit double dispatch.

**Pre-build edits.** Update is partial and strict: it replaces only the named
editable fields, and state is never an update field — transitions are a
separate operation with their own validation. Labels are values at the port
boundary: a label name need not already exist for either create or update.
Adapters own reconciliation with provider-side label registries, including
concurrent attempts to create the same name; callers never pre-register labels.

**Lifecycle roles.** The roles are triage, backlog, ready, claimed, done and
rejected, plus the create and proposal placements. Each source maps them to its
own native state names through `[tickets].*State`. Backlog holds work that is
deliberately deferred, and rejected holds work that was considered and declined.
Both are optional and have no default: `backlogState` and `rejectedState` unset
means the role does not exist, and a state that merely shares the role's name
holds no role. Neither may share its native state with the ready, claimed, done,
triage or proposal role, or with each other. The dispatcher never claims from,
moves into, or files harvest proposals into either, with one exception: it
moves the ticket of an optimization attempt that settles with any outcome other
than `accepted` into the rejected role (§13.1.1), including an attempt an
operator aborts, which never returns to triage. Tickets that are not attempts
never move there automatically. A ticket in the rejected
state never resolves a blocker, and a rejected child no longer keeps its node
incomplete; a backlog child still does, as triage and ready children do. Moving
a ticket out of the rejected state restores ordinary behavior. Agents and
operators move tickets by role (`ab ticket move <id> --role backlog`); a role
the repository has not configured is refused with the key to set. "Building"
is the claimed role, not a role of its own.

**Ticket dependencies.** A ticket may declare blockers within its source, at
creation or later. The source owns representation (how a blocker is stored)
and completion semantics (what "done" means); the dispatcher owns the
decision — an unresolved blocker means the ticket is not claimed and creates
no build. A blocker in the configured rejected state never resolves, whatever
the source's native completion semantics. Dependencies are written during grooming or by an approved harvest
create, then read at dispatch time. Harvest validates agent-declared source-local ids
and automatically derives unresolved same-source observation origins through
fresh configured-source lifecycle reads before creating the proposal ticket.
The scan packet exposes the earlier informational lifecycle view to producer
and reviewer, while the filing read is authoritative. Both paths remain
initiation, so the never-consulted-mid-build rule is untouched. A
dependency-blocked ticket stays
queued source work rather than becoming a blocked build: the runtime `blocked`
status is for builds awaiting a human or waiting on other tickets after they
started (§11 "Ticket waits").

**Forge issue links.** A ticket may record the forge issues it addresses, each
as `{issue, intent}`: `issue` is a positive issue number and `intent` is
`closes` (the default; the work fully resolves the issue) or `refs` (the work
only partly addresses it). Issue numbers are unique within a ticket and reads
return links sorted by number; absent means none. Create sets links; update
replaces the whole set, and an empty set clears it. Sources declare support.
The file and hosted sources store links. The GitHub source stores each link to
another issue as an `autobuild-link:<intent> #<n>` label and always reports the
ticket's own issue as a `closes` link that cannot be removed. The Linear source
refuses them, because Linear links GitHub issues natively through its own
integration.
A source that cannot store links refuses any create or update that names
them, including an empty set, with a typed error naming the source, before
anything is written; it never drops them. Writes that name no links are
unaffected. `ab ticket create` and `update` take `--issues N[:refs],...`;
operator and MCP ticket requests take `issueLinks`.

**Ticket priority.** A ticket's priority is one of four levels, highest
first: `urgent`, `high`, `normal`, `low`. Absent means `normal`, the default.
Normalized tickets omit the field for normal; JSON ticket output (`ab ticket
show --json`, listings, operator `tickets.get` and `tickets.search`) always
names exactly one level.

- **Dispatch.** Ready work is claimed by level, `urgent`, `high`, `normal`
  then `low`, each level in the source's listing order, and each level's
  claims go after that level's parked work and ahead of every lower level's
  (§12 "Slot admission order"). A ticket's build takes its level, and among
  ready tickets only urgent claims bypass open-PR backpressure. A claim
  freezes the build's level and nothing else changes; `ab priority` changes
  the build's level and never the ticket. A single-ticket start request has
  its own admission tier (§11), and a non-`manual` request sets its build's
  level.
- **Optimization attempts** (§13.1.1) are the exception: an in-flight attempt
  of an open, unstopped optimization node claims at the node's current build
  level, any of the four, whatever its ticket says or whether its source
  stores priority. `ab priority <node> urgent|high|normal|low` therefore
  reaches the node's attempts claimed afterwards; an attempt already claimed
  keeps its build's level, as any build does. No slot is reserved for
  attempts, they preempt nothing, and within a level the source's order
  applies.
- **Writes.** `ab ticket create` and `update` take `--priority
  urgent|high|normal|low`; operator and MCP `tickets.create` and
  `tickets.update` take the same `priority` values. Any other value is refused
  before anything is written, with an error naming the four levels. An update
  that omits priority never changes it. Harvest files every proposal normal;
  grooming sets another level.
- **Native storage.** Sources that store all four levels declare the
  `priority` capability. The file source stores `priority = "<level>"` in its
  frontmatter for `urgent`, `high` and `low` and writes no key for normal; the
  in-memory fake behaves the same way. The hosted source stores all four in
  the hosted ticket store and lists ready tickets urgent, then high, then
  normal, then low, each in filing order. The Linear source maps Urgent (1),
  High (2) and Low (4) to `urgent`, `high` and `low`, and Medium (3) or No
  priority (0) to `normal`; writing `urgent`, `high` or `low` sets the
  matching Linear priority, and writing `normal` sets No priority only when the
  issue is Urgent, High or Low, leaving Medium untouched. File, hosted and
  Linear revisions cover priority.
- **Label fallback.** A source without the capability (the GitHub source, and
  any plugin that does not declare it) gets priority through the ticket-source
  compatibility facade, which stores a level other than normal as exactly one
  label: `priority:urgent`, `priority:high` or `priority:low`; normal is none
  of them. Priority labels are matched case-insensitively, including
  hand-added ones; when several are present the highest wins, and the next
  priority write leaves exactly one (none for normal). They are reported as
  the ticket's `priority`, never in its `labels`. A labels replacement neither
  adds nor removes them, and a priority write never touches other labels,
  except that a source declaring `kindLabel` (GitHub's `node`) keeps that
  label in step with a kind change written beside the priority.
  Label writes, listing and search criteria, and `[tickets].readyLabels` or
  `createLabels` entries naming a priority label are refused (writes point to
  `--priority`; configuration fails at startup), so priority labels never
  satisfy or block `readyLabels`. Reading priority costs no extra request, and
  the revision changes with priority because labels are in it.
- **Refusal.** Outside the facade, a raw source without the capability
  refuses a create or update naming any level but `normal` with a typed
  `TicketPriorityUnsupported` error naming the source, before anything is
  written; naming `normal` is a successful no-op. Through Autobuild this
  arises only from a hosted service that cannot store the level.
- **Hosted version skew.** Current clients send, and current servers echo on
  every ticket response, the capability header
  `x-autobuild-ticket-priority-levels: 1`. A server answering a client that
  sends only the older `x-autobuild-ticket-priority: 1` keeps `urgent` and
  reports `high` and `low` as `normal`; without either header it names no
  priority. A current client refuses to write `high` or `low` to a server that
  does not echo the levels header, with `TicketPriorityUnsupported` naming the
  `hosted` source, before anything is written. Search hits carry an optional
  `priority`, projected the same way.

**Ticket assignees.** A ticket may carry the usernames it is assigned to.
Sources declare support with the `assignees` capability; only the GitHub source
does, reading each issue's assignees (set on GitHub or through Autobuild alike)
as an `assignees` array that is empty when unassigned and outside the ticket's
revision. A write names assignees as usernames or `me`, the owner of the
source's credential; create sets them and update replaces the whole set, an
empty set clearing it. The source checks every user can be assigned before
anything is written, and a write the provider accepts without the requested
assignees fails rather than reporting success; a retried keyed create that
adopts the existing ticket assigns it. `[tickets].createAssignee` names a
default for every ticket Autobuild creates (`ab ticket create`, operator
`tickets.create` and harvest proposals) that names no assignees of its own; the
caller applies it, so a harvest proposal filed under `"me"` belongs to the
owner of the filing dispatcher's credential, resolved at dispatcher startup and
never during a tick. File, hosted, Linear and plugin sources without the
capability refuse any write naming assignees, including an empty set, and a
configured `createAssignee`, with an error naming the source, before anything
is written; their tickets carry no `assignees` field. `ab ticket create` and
`update` take `--assignees a,b`; operator and MCP ticket requests take
`assignees`.

`[tickets].createLabels` lists labels added to every ticket Autobuild creates
(`ab ticket create`, operator `tickets.create`, harvest proposals and
optimization attempts). The caller unions them after the labels the create
names, never replacing them, so a source receives exact draft labels and needs
no capability; `ab ticket import` never applies them. They are ordinary labels
and count toward `readyLabels` only when also listed there. Parse refuses names
a builtin source reserves: on GitHub `autobuild:<state>`, `autobuild-link:` and
`node`, on Linear `node`. A retried keyed GitHub create that adopts its issue
adds any requested labels it is missing. Hosted publishes the value in the
project ticket policy so the service's own operator create applies it.

A build freezes its ticket's links into `build.created` when it claims the
ticket, from the same sample as the body. Later ticket edits and spec revisions
never change them. An agent in the build may downgrade one linked `closes`
issue to `refs` with `ab issue downgrade <N> --reason <text>`, recorded as the
agent fact `issue-link.downgraded {issue, reason}`. No fact expresses an
upgrade, and downgrading a `refs` or unlinked issue is refused. Before the
first PR side effect, local finalize appends the kernel fact
`issue-links.sealed`; remote finalize is sealed by its
`publication.requested {operation: finalize}`. The reducer applies a downgrade
only when it precedes the seal, so retries and an adopted PR always compose the
same links. `ab context` and `ab build status` show the effective links and
any downgrade reason.

A forge declares the `closesIssues` capability when closing keywords that
reach the default branch close issues; GitHub does, `local-git` does not. Only
for a leaf whose target is the configured base branch, through such a forge,
the kernel passes the sealed links to the adapter, which composes them with
`kernel/issue-keywords.ts`. The PR body ends with one `Closes #N` or `Refs #N`
line per link, ascending by number, whatever the description says. The landed
squash message, including forge auto-merge and the janitor's freshness
comparison, carries the same paragraph immediately before its terminal
trailer block. Every closing keyword aimed at a `refs` issue in the PR title,
body or landing message, including `owner/name#N` and issue URLs for the
adapter's own repository, is rewritten to `refs`. A forge without the
capability records links without emitting them.

A leaf targeting a node cannot close anything, because only the default
branch closes issues. Its PR body still ends with one `Refs #N` line per linked
issue, ascending by number, whatever each link's intent, so each issue shows
the PR, and every closing keyword aimed at a linked issue in its title or body
is rewritten to `refs`. Its landed commit carries no keyword lines. Its links
travel to the node. When a child of node N, a leaf or a nested node, reaches `pr.merged`
by kernel landing, human merge or abort cleanup, the dispatcher appends
`node.issue-links-recorded {build, issueLinks}` to N before the child completes.
Until that fact exists, a merged child with links that has not completed stays
one of N's open children, even when it is aborted or its ticket no longer
targets N, so N cannot verify or land without its contribution. The payload is the child's contribution: a leaf's effective links, with
`downgraded: true` where a downgrade applied before its seal, or a nested node's
set: its own effective links, with the same downgrade provenance, merged with
its union. Every contributing child gets its own fact, even when the union does
not change, and N's reducer keeps the recorded child slugs so a retry never
records twice. N's reducer folds contributions into a running union, never
re-reading child history. Per issue, a downgrade by any child makes it `refs`;
otherwise any `closes` makes it `closes`; an issue every child only references
stays `refs`.

A node's set is its own effective links merged with its union under the same
per-issue rules. A root node's PR into the default branch carries the set, and
only through a forge with both `closesIssues` and `updatePrIssueLinks`. The PR
opens with the set, and each later contribution rewrites the body's keyword
lines through `updatePrIssueLinks`, which preserves prose, neutralizes closing
references to `refs` issues in the title, writes only on change and confirms by
readback. `node.issue-links-published {pr, issueLinks}` records the confirmed
lines, so a poll compares reduced state and calls the forge only when the set
or PR changed. An open root PR whose confirmed lines predate the node's own
links gains them on its next sync. Before the kernel lands a root node it
refreshes the body to the final set and confirms the readback, whatever was
published; a failure stops the attempt before any merge request. Merging the node PR, by the
kernel's rebase landing or a human, closes every fully resolved issue. Landed
child commits keep their own messages and carry no keywords, so one child's
`Closes` cannot override another child's downgrade. A nested node's PR into its
parent carries its set as refs-only lines, kept current the same way. A forge
lacking either capability records the union and emits nothing.

When a `closesIssues` adapter's `openPr` adopts an existing open PR for the
head with links, it converges that PR as a fresh one would be composed: it
neutralizes the kept title, recomposes the body's keyword lines, writes only on
change and confirms by readback. The title, prose and merge message are never
replaced, so a retry, re-finalize, reconcile or hand-opened PR carries the same
lines as the first publication, never duplicated.

In repositories with integration nodes, a blocker that has a build resolves only
when its change identity is present in the dependent's sampled target head
(the configured root branch when no target is set). Source completion or an
aggregate source blocker flag cannot substitute for presence. Confirmed merge
SHAs prove identity through Git reachability even without a build trailer;
confirmed node merges transport their frozen whole contribution, including
node-owned foreign changes and nested contributions. Inherited parent history
is excluded. An empty completed node contributes nothing; missing or ambiguous
completion evidence does not mean empty. The newest build generation is used,
with ties diagnosed rather than falling back to older successful work.

Destination observations record a head-bound, query-scoped probe rather than
the destination's history: only the commit SHAs and direct build trailers in the
proof closure of the identities being decided (blocker identities, plus the
landings and confirmed foreign aliases that could transport them), which of those
are reachable from the sampled head, presence answers for only those identities,
and a fixed-length evidence digest. Observation size is bounded by that closure,
independent of the destination's reachable commit count and of repository history.
While the head is unchanged and the probe covers the current questions, current
confirmed landings and aliases from only the destination's accepted ancestry are
reapplied without Git; unrelated merged history and ready-set changes neither
invalidate it nor append events. A moved head requires a fresh Git sample. A
newly relevant landing or a new question needs only a new probe: a dispatcher
still holding the full in-memory witness for that branch and head compacts one
without Git, and otherwise samples Git once. Observations without a probe,
including older full-history witnesses, are never trusted for admission: they
are re-derived once the same way, and an unavailable sample leaves the dependent
queued; neither replays repository history. Current readiness and
newest-generation checks still apply before claim.

Demand-driven restacking supplies ancestor changes to descendants. Sibling changes
wait for their node to merge in the common ancestor and presence demand into the target;
descendant changes wait for their node to merge into the target ancestor. Same-node
merges satisfy presence directly. Unknown evidence leaves source work queued,
with diagnostics naming the blocker and destination. Blockers with no build,
and repositories without nodes, retain source done-state resolution. Presence
is checked only at claim, with the sampled destination revalidated before claim;
later movement never interrupts an existing build.

**Crash-safe filing.** Creation supports a state override (harvest targets
Triage explicitly) and an idempotency key that must adopt the same ticket on
retry across process restarts. Ticket projections may carry this stable
external creation key separately from their source-facing identifier; adapters
that support idempotent creation preserve it through create, adoption, get, and
ready listing. The reservation fact precedes the external side effect — that
ordering, not provider behavior, is what makes filing crash-safe. Dispatch
uses the key only to withhold unfinished Autobuild creates; its absence fails
open for legacy/plugin tickets and introduces no new readiness gate. A keyed
create may also carry `idempotencyKeyReservedAt`, the earliest time the key could
first have been used, which callers repeat unchanged on every retry. A source
whose key lookup is bounded by time, such as GitHub, refuses a keyed create
without it; harvest passes its reservation fact's time, and migration import
passes the time its migration identity was first saved.

### 13.1 Node tickets and targets

Tickets have `kind = "work"` by default, or `kind = "node"` for a named
integration point. The optional `target` is a node ticket id in the same source;
omission means the configured `baseBranch` root. Nodes may target other nodes.
A ready node ticket opens an integration build on `ab-node/<slug>`, cut
from its parent's sampled head. Opening intent and acknowledgement are durable;
the branch is open to targeting tickets immediately, without a PR. Idle integration
builds use no provisioned workspace, runner, execution lease, or dispatch capacity.

A node requesting reconcile, verification or, for an optimization node,
propose is admitted before ticket claims at its level (higher levels first,
§12 "Slot admission order"). The request is durable: a
prepared verification cycle, a restack conflict or an open proposal request,
with no runner yet. Until the node holds its slot, intake reserves one
slot for it, and the dispatcher checks its admission every tick regardless of
idle node polling, so a slot freed in any tick goes to the node, not to a new
claim at its level or below. A node's admission counts every build that holds a slot, as every
admission does. Blocked and paused descendants hold none (§12 "What holds a
slot"), so they never stand between a node and the slot it needs to unblock
them, and no node uses a descendant's slot. Admission is durable and precedes
provisioning; a node's workspace never counts toward occupancy. A conflicted
node that holds its slot with no runner is a continuation: a bounded pass
provisions and launches it ahead of admissions and claims (§8.1), and an
unbounded pass's lease sweep does, whichever visit recorded the conflict;
admission stays with the node cascade. Status and both dashboards report
occupancy against configured capacity. Status, `ab builds` and both dashboards
report each node waiting for a slot ahead of ticket claims at its level,
marking urgent, high and low waiters, the pending start requests of each tier
and the urgent, high and normal ticket claims waiting ahead of lower-level
parked work, and report every other parked
build waiting to run again the same way. Idle collecting nodes remain free.

An empty node has no PR and reports `integration`, `target`, and `empty`.
Once it holds commits its current parent lacks, the dispatcher opens or adopts
its PR. No placeholder commit is created; parent-only advancement is still empty.

Claims targeting an open node freeze its build identity and branch as their base.
Their PR, merge and reconcile all use that frozen base, even after source
metadata changes. Missing, unopened, merged, closed or aborted targets remain
queued with a diagnostic. The newest generation wins; a closed generation never
falls back to an older open one. Blockers remain a separate graph.

A node is complete when exhaustive native enumeration of the tickets targeting
it (the optional `listTargeting`, else `listAll`) finds no unresolved one, no unsettled frozen child claim remains, and a merged
contribution is durably known. Triage, backlog and ready children keep it open;
done and cancelled children do not. Listing diagnostics fail closed. Completeness
is sampled again before verification and publication. Source edits cannot be
transactional with a forge write.

The kernel verifies the exact node head and sampled parent with all configured
verify steps and normal path applicability. A moved head or parent invalidates
eligibility, including a clean restack. Failure blocks the node; file a repair
child targeting it. Repair children remain admissible, and their merged head
supersedes the failed cycle. Reports retain their actual head/base citations.

Merge follows ordered `[[merge]]` rules (§15.7), defaulting to node consent.
Auto mode authorizes complete, verified nodes; consent mode waits for `ab merge`.
Merge refuses incomplete nodes and names open children; `ab hold` remains available.
Node parents and local-git roots receive guarded fast-forwards, preserving one
commit and identity trailer per contributing build; each verified node-owned
hand-pushed commit of the exact verified range lands as pushed, without a trailer.
Landing refuses a range that is non-linear, contains a merge commit, gives a
commit several or repeated identities, or holds a trailer-less commit the node
does not own. A refusal raises operator attention naming the rule and commit
instead of retrying; a bare retry answer attempts the same head once more.
GitHub shared roots use the
PR rebase endpoint guarded on verified head, after a final parent freshness read.
A root node's PR body carries the node's own issue links and its landed
children's, and is refreshed before landing, so merging it closes them (see
Forge issue links).
Authoritative enforced up-to-date protection records fenced merge; uncertainty
records unfenced merge and triggers immutable merged-tree comparison. A mismatch
raises operator attention and never rewrites the shared parent. A verified commit
that is empty (its tree equals its parent's) and whose identity is missing from
an otherwise tree-identical merge is accounted for, since forge rebase merges
drop empty commits; duplicates, non-empty omissions and tree mismatches still
raise attention. That attention, like any escalation raised after completion,
stays on the dashboards and `repository.attention` until it is closed with
`ab answer`, which does not change the build's done status.
The repository build digest carries an additive optional pending-audit signal from
`integration.landed` with an operation until `integration.audited` settles it.
Settled nodes without that signal require no full build reads; completion does
not suppress retries for an outstanding audit. Pending audits
survive completion. Merge gates are never bypassed; unsupported transports defer.

Human forge merges are an explicit escape hatch, even while incomplete, paused
or unverified. The janitor records human provenance and whether the actual merged
head had a successful cycle, then completes the node ticket.
A recorded landing, kernel or human, ends the node's verification: no new cycle
is prepared, and an open one is cancelled. The dispatcher withdraws the running
verifier's execution lease; the runner aborts its active check at its next
heartbeat and ends open sessions as an operator stop does, without recording
results. The janitor completes the node once that execution has ended. A node
whose owned range is empty (its head is its parent's, as when the parent was
fast-forwarded onto it) never prepares a verification cycle either.
Closing without merge or aborting closes admission and returns the ticket to
triage (or ready, when the abort asks for it); an optimization attempt's ticket
goes to the rejected role instead (§13.1.1). Children already claimed retain
their frozen base. Nested nodes work.
A forge plugin needs node branch creation, comparison and
head-read capabilities to admit node tickets.

**Changing a node's parent.** Updating an open node ticket's target moves it to
another open node generation, or to the configured root when cleared. The node
branch replays only its contribution above the last completed boundary onto the
new parent. Former-parent-only history is excluded; owned foreign changes and
source build identities survive. Existing review identity is retained and its PR
base changes after branch publication. Empty and same-head moves need no new
commit or PR. Descendants keep targeting the moved node and follow its head
through independent demand-driven restacks, including source-aware conflict reconciliation.

A supported ticket mutation records `node.parent-requested` before the provider
write under node writer authority. The dispatcher reads back the source and
records `node.parent-accepted` with old/new target, branch, destination build
generation and observed ticket revision. Only acceptance changes the effective
node ancestry; `build.created` and `node.opening` remain historical provenance.
Replay completion, `node.parent-pr-retargeted`, and `node.parent-completed`
acknowledge independent effects. Pending requests and accepted moves fence
verification and merge, and keep both old and new parents incomplete. Leases
alone do not represent outstanding work. Recovery rereads ambiguous writes,
cancels unconfirmed requests, resumes frozen replay, and retries PR retargeting
without replaying unrelated ticket edits. Later edits wait for the reserved
operation to settle. Native auto-merge is cancelled before changing the base.
Accepted node re-parenting revokes prior merge consent through the recorded
`node.parent-accepted` fact. Holds survive. Readiness evaluates merge policy
against the new effective parent before another merge can proceed.

Parent identity changes invalidate eligibility even at identical SHAs; historical
verification evidence remains immutable.

Self/ancestor cycles (including pending effective ancestry), unopened or terminal
destination generations, merging/closing sources and unsupported forge retargeting
are refused with a reason. Busy writer reservations defer external changes and
refuse synchronous mutations. Direct provider edits receive durable, revision-
deduplicated `node.parent-rejected` diagnostics when invalid, preserving effective
ancestry. Restoring the effective target records `node.parent-rejection-cleared`,
removing the current refusal while retaining its historical fact. Rejection deduplication
compares revision, target and reason independently of persistence key order.
Missing source reads withhold parent acceptance; ordinary demand-driven restack and PR handling
continue against durable effective ancestry. Accepted moves finish their reserved
Git and PR effects independently of tracker availability. A PR merged or closed
by a human follows ordinary terminal handling. Changing a claimed work ticket's target is
refused before any combined patch is written: abort and re-dispatch is the
supported path. Unclaimed tickets retain ordinary target editing.

**Demand-driven restacking and node writers.** Nodes observe parent movement durably but restack only on demand: before a
complete nonempty node verifies; before merge if its parent moved; when queued
dependency presence requires an ancestor change; on `ab restack <node>`; or on
accepted re-parenting. There is no eager mode or cadence option. Nested nodes
need their own demand. Existing frozen transactions, including ones reserved
before upgrade, finish first; later demand coalesces onto the latest parent.
Leaves keep verify-entry, wait-resume and awaiting-merge restacks for every target.

Presence demand uses change identities, never ticket resolution alone. It follows
only the path from the nearest proven ancestor source down to the dependent's
actual destination, processing ancestors first. Unrelated siblings stay idle;
changes absent from all ancestors cannot trigger a speculative replay. Tickets
remain queued until presence is observed in their destination.

A presence request whose identities are absent from its immediate parent remains
pending while ancestors restack or reconcile. A durable availability observation
allows unchanged idle ticks, including after restart, to skip repository preparation
and native auto-merge cancellation. Exact node/parent heads, contribution base,
request contents, accepted ancestry, foreign aliases and confirmed landing evidence
invalidate that observation when they change; polling timestamps do not. Confirmed
landing evidence comes from every repository build, including mixed-version deferred
builds whose own decisions stay withheld, so the dispatcher check and the node
transaction assess the same fingerprint. Failed assessments never establish
unavailability. Availability is not proof of destination
coverage. Moving to another destination branch explicitly settles obsolete requests
with `destination-changed`; losing identities on the same branch leaves them waiting.
Native auto-merge is suspended with confirmed, reusable receipts only when replay
is actionable, and is revalidated during recovery before rewrite effects.


`ab restack <node>` (operator tool `builds.restack`, input `{repo, slug}`) records
a durable request, coalescing pending demand. It refuses leaves, terminal nodes,
and unopened nodes. Paused or blocked nodes wait for their normal safety gates.
A request arriving during replay survives until its parent and required identities
are covered. Re-parenting invalidates requests for the old destination.

Both dashboards use `+N` beside the destination for commits it has that the
build lacks, no suffix when current, and `+?` when unknown. Merged and closed
builds omit the suffix. Terminal list rows put `→ destination +N` on the slug
line; work steps follow immediately and integration progress keeps only the
bar and child counts. Detail target/Parent fields use the same suffix. Distance counts commits reachable from the observed
parent but not the last confirmed contribution base; it is not elapsed time or
poll count. Samples are invalidated by replay or re-parenting. A stale node
cannot verify or merge; inventory and child merges continue while it collects.

Node branches have one writer at a time. A distinct mutable node writer lease
(serialized independently of runner execution leases) guards both restacks and
controlled child merges. A revision-checked `node.writer-reserved` fact freezes
the operation, original expected head, parent snapshot, previous contribution
boundary, retained inputs, ordered changes, and merge proofs. Expiry permits
recovery of that reservation, never an incompatible operation. Each change has
prepared, conflicted, or replayed receipts. Resolved objects are retained in the
BuildStore before their receipts. `node.publish-intended`, `node.rewritten`, and
`node.writer-settled` distinguish intent, proven effect, and completion. The forge
is authoritative: exact intended-head readback confirms publication, while local
refs are caches refreshed without CAS. An unconfirmed descendant is contention;
a durable confirmed receipt can preserve a historical write. Exact
expected-head replacement and best-effort retained history (immutable archive
refs, else BuildStore copies, §15.7) preserve displaced history;
contention retains the previous contribution boundary and retries the complete
observed contribution. An untagged commit, including an empty commit, is foreign.
`node.inventory` retains the sampled source boundary without promoting the confirmed
restack base. It reports reachable build identities separately from node-owned
foreign commits above the durable boundary; inherited foreign history is excluded
from the owned count.

Only a conflicted replay item attaches the integration build's runner. When
every conflicted path of the item is declared in `[[generated]]`, that runner
regenerates it as a leaf does, in the node's execution workspace, and records
`node.item-regenerated {id, index, base, files, commands, outcome, head?,
reason?}`. A resolved item is validated and retained before its fact, then
receives an ordinary `node.item-replayed` receipt with no `reconcile.started`
or session; a resolved fact without a receipt is completed from the retained
head on the next attempt. A skipped or failed item reproduces the original
conflict and continues into reconcile. The reconcile runner's context names the integration owner separately from the original source
build and supplies that source's pinned spec, approved plan and implement-notes.
Missing source artifacts or invalid identities escalate. Foreign conflicts supply
commit metadata and a diff, with escalation when intent is unclear. Completion
validates exactly one commit on that item's replay base, retaining its original
identity or foreign status. The agent never publishes the stack; the dispatcher
resumes only after session and execution settlement. Automatic merge policy
remains outside this grammar.

**Foreign merge safety for node replay.** A node contribution is enumerated
oldest first along first-parent history above its durable previous contribution
base (initially the opening SHA). Parent movement never makes inherited foreign
commits into node-owned contributions. The boundary advances only on confirmed
restack completion.

Before replaying any contribution or publishing a replacement, preflight every
merge against the frozen new parent's full reachable build identity set. For
each merge, inspect the union reachable from every non-first parent but not the
first parent, including nested side history. Flattening is allowed only when
the merge itself has no terminal `Autobuild-Build` trailer and every side-history
identity is already reachable through the sampled parent, regardless of commit
SHA. The safe merge becomes one linear foreign change carrying its first-parent
delta, including merge-resolution content and an empty result when necessary;
its side identities remain inherited from the parent.

A merge carrying its own identity is anomalous: the kernel never creates merges,
and legacy reconcile merges were squashed at merge. It is refused regardless
of side-history safety. Never strip, move or reinterpret its identity trailer.
An absent upstream side identity, ambiguous or malformed identity, or an
identity-bearing merge refuses the entire restack before replay or publication.
Leave the public node branch untouched and escalate on the integration build,
naming each offending merge and its missing or own build identities. The kernel
never preserves merge topology or automatically decomposes a foreign merge.
Refusal never promotes the contribution boundary; an authorized later retry
samples the parent anew and repeats the proof.

Use `ab ticket create "Integration" --body spec.md --kind node`, then
`ab ticket update <id> --target <node-id>`. Clear a target with `--no-target`;
reset kind with `--kind work`. Omitted fields preserve existing values.
`ab ticket show <id> [--json]` exposes both fields; `ab ticket tree [--json]`
shows the configured root and every ticket, including completed work and empty
nodes, nested by target with state. Siblings are sorted by id. Invalid external
graphs and listing diagnostics are reported explicitly.

Targets must exist and be nodes in the configured source. Self-targeting,
ancestor cycles and demoting a node with targeting tickets are refused before
any part of the requested update is written, regardless of ticket state.
Clear or reparent its children before demotion. File frontmatter persists the
fields; `ab ticket edit` displays them read-only. Change them through update.
Kind and target participate in content revisions and revision-checked writes.
File writes retain their existing best-effort, unlocked concurrency semantics.

Linear uses the exact `node` issue label for kind and the parent relation for
target, only when the parent carries that label. Ordinary grouping parents do
not impose targets and survive unrelated updates. Explicit target clear clears
the parent relation. Label replacements can demote nodes and receive the same
guards; explicit kind and label instructions must agree about `node`. Label
and parent connections are fully paginated. Linear still refuses guarded writes.

GitHub uses the exact `node` issue label for kind and the sub-issue relation for
target, only when the parent issue carries that label and is in the same
repository. Any other parent is grouping: it imposes no target, never blocks
dispatch and is never removed or replaced. A target write on a sub-issue of a
grouping parent is refused, naming the parent; a target clear leaves grouping
alone; setting a target replaces a node parent. Sub-issue and label changes
made on GitHub read back the same as `ab ticket` writes. Demotion checks the
node's fully paginated sub-issue list. A repository label that differs from
`node` only by case is refused before any write. Integration observation reads
the node issue and its sub-issues conditionally, so its cost follows the
node's children, not the repository. GitHub refuses guarded writes.

Hosted sources support kind and target with project-scoped transactional validation.
Existing tickets default to work with no target. Metadata changes increment the
revision once; equivalent aliases and unchanged values do not. Node demotion
checks all targeting tickets, including completed work. Legacy plugins without
integrationTree support read as work with no target and refuse metadata writes.

#### 13.1.1 Optimization nodes

An optimization node is a node whose spec declares an objective (RFC 0005 §3,
§4). The objective is the only marker: `kind` stays `node`, and ticket sources,
labels and forge capabilities are unchanged. The marker makes a node file and
dispatch its own work, so the rules below admit no false positive and no silent
fallback in either direction. Code is authoritative
(`packages/core/src/objective.ts`); the full schema table, with defaults and
constraints, is the installed `ab-guide` reference
`references/optimization-nodes.md`.

**Marker.** A node becomes an optimization node only when its spec carries
exactly one fenced block whose info string is exactly `autobuild-objective`.
The scan follows CommonMark fences. A fence opens on a line indented at most
three spaces with three or more backticks or tildes, and closes on a line of the
same character, at least as long, carrying no info string. A backtick line whose
info string contains a backtick is inline code, not a fence. Only a fence whose
trimmed info string equals `autobuild-objective`, case-sensitively, counts. None
of these count:

- a fence nested inside another open fence, so a Markdown example that shows
  the block never marks the spec that contains it;
- a fence line that begins with a blockquote or list marker, or is indented
  four or more spaces;
- a fence inside an HTML block, such as an HTML comment, so a commented-out
  example never counts;
- a heading named "Objective";
- a `toml` block, or a fence with any other info string;
- prose describing an objective, and inline code.

A spec with no block is a plain node.

**Objective.** The block's content is TOML with a required `purpose` and
`[metric]`, `[target]` and `[budget]` tables, and optional `[stop]` and
`[proposer]` tables. Every table is strict: an unknown key is refused and named.
A metric is a `command` (command, direction, samples, harness) or a `panel`
(judges, rubric, harness); a panel always maximizes a win rate, so the
command-only fields are refused for it and the panel-only fields for a command.
Harness entries are path selectors, the grammar `[[merge]]` and verify `paths`
use, and a panel's rubric must be a literal path inside the harness. At least
one of `budget.maxAttempts` and `budget.maxHours` is required. `stop.mode`
defaults to `abort` and `proposer.concurrency` to 1. The normalized objective,
defaults applied, is what events store.

**Refusals.** Each refusal names its reason:

| Condition | Reason |
|---|---|
| Two or more blocks | `exactly one autobuild-objective block (found N)` |
| A block never closed | `a valid autobuild-objective block: the fence is never closed` |
| A TOML syntax error | `a valid autobuild-objective block: TOML syntax error at line L: …` |
| A schema failure | `a valid autobuild-objective block: <field>: <message>`, for example `unknown field metric.cmd` or `metric.rubric: must be inside metric.harness` |
| No budget limit | `a budget limit in the autobuild-objective block: set budget.maxAttempts or budget.maxHours` |
| No rejected role | `a rejected role for optimization attempts: set [tickets].rejectedState` |
| A work ticket carrying the block | `no autobuild-objective block in a work ticket: the block marks an optimization node (file it with --kind node)` |

Ticket preparation checks the ticket body before any spec authoring. A refusal
bounces the ticket to Triage with a comment naming every reason, through the
same hand-back as a spec-standard bounce, and creates no build, so a node whose
block is refused never opens as a plain node. The dispatcher never authors a
spec for a body that carries a block, and treats an authored spec that gains
one as nonconforming. Dispatch recovery repeats the
check before importing the spec; a refusal fails the dispatch and the node never
opens.

**Acceptance.** Opening an optimization node records
`optimization.objective-accepted {objective, revision: 1, harnessPin, specRev}`
after the node branch exists and before `node.opened`. `harnessPin` is the
node's opening commit and `specRev` the spec revision the objective was parsed
from. An opened optimization node therefore always has an accepted objective. A
retried opening after a crash between the two facts records no second
acceptance.

Every optimization node then measures its opening head against itself and
records `optimization.baseline-measured {revision, head, harnessPin, samples,
median, spread, report?}`. A command node samples it (see **Measurement**):
the starting value is the median of every sample and the spread is the
distance between the two sides' medians. A panel node runs one judge panel
(see **Judge panels**) of its harness pin against itself and records the
self-comparison win rate as `median`, the judge count as `samples`, no
`report`, and `|winRate − 0.5|` as `spread`; its starting value is 0.5. The
engine decides `measure-baseline` for an opened, unstopped node with no
starting value under its current ruler, ahead of integration work and behind
escalations, pause, abort and a node reconcile.

After each accepted attempt a panel node measures its progress: one panel of
the head the attempt landed as (the `head` of its `attempt.settled`) against
the starting head, recorded as `optimization.progress-measured {revision,
head, start, winRate, judges}`. The engine decides `measure-progress {revision,
head, start, harnessPin}` for the oldest landed head without a recorded
progress, right after `measure-baseline` in precedence and ahead of
integration work. It is not gated on a stop, so a draining node still records
the progress of an attempt that lands. The dispatcher admits either
measurement as it admits a node verification: the node requests a
`verification` slot, is provisioned a workspace, and releases that workspace
once no measurement, integration cycle, restack or reconcile needs it.

**Noise check.** When ε in metric units (absolute, or relative × |median|) is
strictly smaller than the starting spread, the runner first records advisory
`optimization.noise-exceeded {revision, head, harnessPin, median, spread,
epsilon, effectiveEpsilon}`, then the starting value. A panel's spread is the
self-comparison's distance from 0.5 and its ε is absolute. The fact is default
watch attention naming both numbers. The node still opens; raising ε, or
`samples` for a command and `judges` for a panel, is the operator's decision. A relative ε over a zero median is 0, so
any positive spread exceeds it. Writing the attention first means a crash
between the two facts measures and raises again rather than losing it.

**Spec revisions.** `ab answer <node> --revise-spec`, `--revise-spec-from-ticket`
and an escalation answer that revises the spec check the replacement before
recording anything. A revision of an optimization node may change any part of
the objective, but it cannot remove the block: close the node and open a new
one instead. A revision of a plain node or a work build cannot add one. A
replacement block that fails to parse or validate is refused, naming the field.
After an accepted `spec.revised` on an optimization node, the dispatcher records
`optimization.objective-accepted` again with the next revision and the new
`specRev`. It pins the harness again at the current node head when the metric
changed, or the purpose of a panel, whose judges read it; otherwise the pin is
unchanged. Such a change starts a new ruler (§15.5), which clears the starting
value, so the node measures the new pin against itself and runs the noise
check again.

**Quick revisions.** `ab objective <node>` shows the effective objective and
progress. With any of `--threshold n`, `--epsilon n|n%`, `--max-attempts n`,
`--max-hours n`, `--plateau n`, `--stop-mode abort|drain` or `--concurrency n`
it records human `optimization.objective-revised {changes, revision}` first;
`--epsilon 2` is absolute and `--epsilon 3%` is relative 0.03. The operator tool
`optimization.revise` (input `{repo, slug, threshold?, epsilon?, maxAttempts?,
maxHours?, plateau?, stopMode?, concurrency?}`, at least one change) records the
same fact and returns `{slug, revision, changes}`. Both refuse a build that is
not a node, a node with no accepted objective and a terminal node, and both
require the effective objective to remain valid. Running attempts are
unaffected and nothing is replanned; the dispatcher applies a revised stop rule
on its next tick. The metric, harness and purpose change only through a spec
revision.

The effective objective is the kernel's, reduced from events; a quick revision
is never written back to the ticket. `ab ticket show` prints the effective
objective of an open optimization node and marks each field that differs from
the ticket's block `(revised)`. The open build decides this, not the ticket
body: when an edit removes the block or leaves it invalid, every field is
marked. `ab ticket tree` labels such a ticket
`[node, optimization]`, and status labels the build `optimization node`.

**Progress surfaces.** The shared dashboard projection gives an optimization
node an objective row (RFC 0005 §12): the starting and current value against
the threshold, with the baseline's noise; accepted, rejected and running
attempts; the budget used; and the stop cause once stopped. A panel objective
shows win rates. Budget hours are active hours, and they stop growing at the
stop; a stopped node whose clock is not yet settled says `settling`. The terminal dashboard
prints the row under the node's progress bar and in its detail view; `ab
status` prints it on a continuation line and `ab build status <node>` under
the `optimization node` label. `--json` summaries, `builds.list`, `builds.get`
and `ab watch --json` records (`state.objective`, with active hours evaluated
at the record's own timestamp) carry the same fields under `objective`, and
the dashboard row under `objectiveRow`, in the same terms. Each is projected
from the digest in the build state the surface already reads. The web app's
progress view is a separate design decision.

**Attempts.** A build is an attempt of node N exactly when its ticket ref
appears in a recorded `optimization.attempts-proposed` of N; the commands below
recognize it while the attempt is in flight. Both refs are compared through the
recorded ticket-migration identity, so a proposal recorded before a
ticket-source migration matches a child dispatched after it; continuity that
cannot be resolved fails the command closed instead of treating the build as an
ordinary child. Children filed any
other way are not attempts and follow the ordinary child rules above. An
attempt keeps the ordinary work grammar.

In every phase of an attempt, `ab context` writes a derived `objective.md`
and a manifest `attempt` block `{node, proposal, revision, purpose, metric,
harness, current?, path}`: the purpose, the measurement command or panel, the
pinned harness, ε, any threshold and the node's current, best and starting
values. In implement, `ab done` compares the net contribution (`base..head`,
without rename detection) with `metric.harness` and refuses a change to any
matching path before any deposit or publication, naming the paths (§8.5). No
event is written, so code review never sees such a change.

An attempt's implementer may decline with `ab done --no-improvement
"<reason>"`, which records `implement.declined {round, reason, artifact?}`.
Declining needs no commits or clean worktree and publishes nothing. The engine
then waits (`declined`), so no review, verification, finalize or measurement
runs. The dispatcher appends `attempt.settled {outcome: declined, note:
reason}` to N's log if the attempt is still in flight, releases the lease and
workspace, and completes the attempt `closed-unmerged`. The flag is refused
outside implement and in a build that is not an attempt.

**Measurement.** A measurement runs two heads in one execution, so a number
from another machine is never a baseline (RFC 0005 §7.3, §7.4). Code is
authoritative (`packages/core/src/kernel/measurement.ts` for the math,
`packages/core/src/processes/measurement-runner.ts` for the execution).

- *Pairing.* Two detached worktrees, one at the candidate and one at the
  baseline, are created under the workspace's Git common directory (a commit
  missing locally is fetched from `origin`). Each of `samples` rounds runs the
  metric command once per side, baseline first in even rounds and candidate
  first in odd rounds, so monotone drift cancels. A configured
  `[commands].setup` runs once in each worktree first. The worktrees are
  removed afterwards, on failure too.
- *Harness pinning.* Before any run, every file matched by `metric.harness`
  (`compilePathSelectors`) is checked out at `harnessPin` in both worktrees,
  and every matched file the pin lacks is removed, with literal pathspecs.
  Only blob entries count. Harness changes in the candidate, or arriving
  through a node restack, therefore never affect a measurement.
- *Output contract.* Each run runs `sh -c <command>`, must exit 0, and must
  print, trimmed, exactly one JSON object whose `value` is a finite number.
  Every sample run and setup run has a 30-minute timeout.
- *Decision.* A side's value is its median (the mean of the two middle values
  for an even count). The delta is direction-aware (§15.5). ε in metric units
  is `absolute`, or `relative × |baseline median|`. A delta ≥ ε is `improved`;
  anything less is `no-improvement`. Significance tests are not applied. One
  definition of this effective ε serves both the recorded `decision` and the
  landing gate's classification, so the two cannot disagree on the same
  measurement. A panel's delta is `winRate − 0.5` with ties counted as half, and its ε is
  absolute: a win rate ≥ 0.5 + ε is `improved`, compared with a 1e-9 float
  tolerance so that, for example, 3 of 5 judges meets ε 0.1.
- *Attempts.* `attempt.measurement-requested` names the candidate, baseline,
  harness pin, objective revision and, additively, the node's `metric`, a
  command or a panel; a panel request also carries the objective `purpose`,
  which its judges read. The engine decides `run-measurement` for a leaf at `wait
  awaiting-pr` whose latest request is neither sampled nor measured and whose
  baseline is still the node head the child last observed, so restack,
  re-verify and reconcile keep precedence, and the dispatcher admits it as a
  re-verify (§12). A request whose baseline a later `target.moved` superseded
  is skipped: it gets no runner and no slot, and the landing gate records a
  current request once the child is restacked. Samples already running when
  the head moves are still recorded and decided, and the gate rejects the
  result as stale. The attempt's runner holds only its own build, so it
  samples in the attempt's workspace and records kernel `attempt.sampled
  {request, candidate, baseline, harnessPin, revision, samples, medians,
  report}`, which carries no decision. A panel request is sampled by one judge
  panel (**Judge panels**) of the attempt's head against the node head, with
  panel id `attempt-<request>`: a crash resumes that panel, and after an
  answered measurement escalation the id becomes `attempt-<request>-a<seq>`,
  the answer's sequence number, so the answer judges afresh. Its
  `attempt.sampled` carries `winRate` in place of `medians`, `samples` as the
  judge count, and a report holding the judgments. When the lease sweep finds a parked
  leaf whose latest request is sampled and undecided, the dispatcher reads the
  node's reduced state once, revalidates the request's revision against the
  node's ruler and its harness pin against the node's pin, and records
  dispatcher `attempt.measured` with the decision against the node's current ε
  and its starting spread as `spread`. A quick ε revision made while the
  samples ran therefore applies. A panel's `attempt.measured` carries the win
  rate in place of medians; it needs no starting value, and carries `spread`
  only when the node has one. The dispatcher also refuses a panel request whose
  judges, rubric, harness or purpose differ from the node's.
- *Failures.* A command failure, a timeout, output outside the contract, a
  worktree or setup failure, a request with no metric, a failed judge panel (a
  judge that exhausted its attempts, or variants that could not be prepared)
  or a panel request with no purpose records no value or decision. The kernel raises `escalation.raised {phase:
  measurement, source: policy, policyCause: measurement-failed}` naming the
  cause, the sample and the output tail; the build is blocked, and the answer
  makes the request (or due starting value) pending again, so it is measured
  again. A request whose ruler or pin was replaced before its decision is
  refused the same way by the dispatcher, and stays refused after the answer:
  the attempt needs a fresh request. `measurement` is an escalation target, not
  a phase: its answers route no guidance into a phase and reset no phase
  failures.
- *Spread and report.* A command's `attempt.measured` carries the node's
  starting spread beside its delta, and watch prints it. Both measurement facts and
  `attempt.sampled` reference a `measurement-samples` artifact with the raw
  per-sample values, or a panel's judgments, deposited with the fact.

**Landing gate.** Passing verify and finalize is necessary but no longer
sufficient for a child of an optimization node: it lands only with a measurement
(RFC 0005 §6.3, §6.4). Readiness to land is decided as for any node-target
child, independently of measurement. A ready child then needs a result that
applies: the latest `attempt.measured` answering the child's latest
`attempt.measurement-requested`, whose `candidate` is exactly the child's
candidate head, whose `baseline` is exactly the node head it lands on, whose
`harnessPin` is the accepted pin, and whose `revision` is at least the ruler
revision. A restack changes the candidate and a sibling landing moves the node
head, so either makes a result stale by construction and the dispatcher records
a new request on the child's log. An unsampled request whose baseline the
child has already seen superseded is skipped rather than measured. A clean restack keeps verification; it never
keeps a measurement. A request is recorded only once the candidate sits on the
observed node head. The node writer is never held during a measurement, and its
guarded merge is guarded on the measured baseline: under the writer
reservation, the destination snapshot must equal the measured baseline and the
source snapshot the measured candidate, or the landing is refused and retried.
A reservation recovered after an interrupted landing publishes only while its
reserved pair still passes the gate under the current objective; otherwise the
writer abandons the reservation and the next poll measures or settles the
child. A write that already happened is recovered by readback, never undone.

The dispatcher classifies a result from its recorded `delta` and the effective
ε (relative ε is scaled by |baseline median|); the recorded `decision` is
informational. An attempt lands when `delta` ≥ ε. Otherwise it settles
`no-improvement`, its PR closes without merging, and no further implement
round runs. Any other child lands when `delta` ≥ −ε; a regressing child raises
one kernel escalation `landing-regressed-<request>` naming both medians (a
panel's win rate), the delta and ε, and an answer requests a fresh
measurement. A panel result is classified from its win rate with the same
tolerance as its decision: an attempt lands when it reaches 0.5 + ε, any other
child when it reaches 0.5 − ε. Its settlement records baseline 0.5 and the
win rate as the candidate. `ab watch` and `ab build status <child>` print the
recorded measurement: a command's medians or a panel's win rate, the delta and
the decision. Such children never
settle and count toward neither budget nor plateau.

An attempt whose candidate head changes a harness path escalates instead of
being measured: one kernel escalation `landing-harness-<head>` names the matched
paths, and that head is never measured, even after an answer. The check reads
the head's recorded changed paths; a head without them waits, as a deferred
merge decision does.

**Turn.** An attempt whose latest request was overtaken three consecutive
times (three requests whose baseline differed from the previous request's)
holds the node's next turn while it is open, not paused, aborted or closed, and
has no open escalation other than a janitor one. While another child holds the
turn, a candidate neither requests a measurement nor lands. When several
qualify, the first in proposal order holds it.

**Progress first.** While a panel node's digest holds a landed head that owes
a progress panel, a child that would otherwise land waits (`wait-progress`);
its measurement may still be requested and run. The node head therefore never
moves past an unmeasured accepted head under kernel control.

**Settlement.** Every attempt settles exactly once, on the node's log, by the
dispatcher path that ends it: `accepted` when it merges, with the measurement
of the merged head; `no-improvement` at the gate; `aborted` when an operator
aborts it or a human closes its PR without merging. An `accepted` settlement
records the merged SHA as `head`, the node head it landed as. `declined` is recorded when an implementer declines as described above;
`stopped` is recorded by the stopping rules (RFC 0005 §9). The
write is conditional on the node log and the attempt still being in flight.
Each settlement other than `accepted` and `merged-unmeasured` leaves a pending
rejection in the node's digest. Once the attempt has no build or its build is done, the node's janitor
poll moves the ticket to the rejected role, comments the outcome, and records
`attempt.ticket-rejected {proposal, ticket, state}`. Until then the attempt's
own terminal paths skip their triage hand-back, so its ticket never reaches
triage. A merged attempt's ticket moves to done as for any child.

A merge is `accepted` only with a result for exactly the merged head that
answers a request of this node. Anything else, typically a forge-side human
merge, records `attempt.merged-unmeasured {proposal, ticket, build, sha?,
reason, measuredCandidate?}` on the node, once, with one followup observation on
the child. The reason is `absent` (no result), `stale-head` (the result
measured `measuredCandidate`), `unrelated` (the latest request named another
node) or `unresolvable` (the child recorded no merged head, the only case
without `sha`). The attempt stays in flight and keeps its concurrency slot;
`ab objective`, `ab build status <node>` and the objective row name it and say
why the slot is held. On every node tick the dispatcher also reconciles merges
that completed with neither record, such as merges from before the marker
existed. That pass scans the in-flight entries over the tick's build listing,
reads one merged child's reduced facts once, and writes the marker, or
`accepted` when that head was measured. An operator releases a marked attempt
with `ab objective <node> --settle-unmeasured <proposal|build> --policy
release-unmeasured [--note <text>]` or the operator tool
`optimization.settle-unmeasured` (input `{repo, slug, attempt, policy,
note?}`, receipt `{slug, proposal, build, outcome, policy}`). The policy is
required. `release-unmeasured` records `attempt.settled {outcome:
merged-unmeasured, policy, mergedSha?}` with a human actor and no
measurement. It releases the slot exactly once, counts in
`attempts.unmeasured`, and leaves `current`, `best` and `plateau` unchanged.
It adds no pending rejection, because the ticket is already done. The action
works on a stopped node, revalidates the child's merged head, and refuses
settled, unmerged or unmarked attempts, measured heads and terminal nodes.

A `declined` or `no-improvement` attempt whose build published (it completed
an implement round or opened a PR) carries its build branch as
`attempt.branch`. The pending rejection keeps it as a cleanup obligation. Once
the build is done, the sweep checks the guards first: the branch must be that
attempt build's own, the build must target this node, and the branch must be
neither the node's branch nor its base. It then deletes the branch through the
forge and records `attempt.branch-deleted {proposal, build, branch}`. A branch
that is already absent counts as deleted, and a crash before the record repeats
the delete. A refused guard or a failed delete records
`attempt.branch-cleanup-failed {proposal, build?, branch, error}` once per
distinct error. The obligation then stays pending and holds the slot, and the
ticket moves to rejected only after the branch is gone. The settlement itself
never changes. Cleanup runs even without a configured rejected role.
Aborted and stopped attempts keep abort cleanup's own branch deletion.

| Outcome | Ticket role |
|---|---|
| `accepted`, `merged-unmeasured` | done |
| `no-improvement`, `declined`, `stopped`, `aborted` | rejected |


Starting and progress measurements have precedence over new proposer admission.
An open but unstarted proposer request waits while a measurement is owed or running.
A proposer already admitted when a measurement becomes due finishes or resumes
with its granted allowance, and its deposit is filed normally. Measurement runs
next, before another proposer. The node workspace remains held while either a
starting or progress measurement or a
proposal request or session needs it; neither owner releases the other’s workspace.

**Proposing.** An optimization node proposes its own attempts in the
`propose` phase (§5). The dispatcher appends
`optimization.proposal-requested {id, head, room, budgetUsed}` when the
selector `proposerAdmissible` holds (§15.5). Room is the smaller of the free
concurrency slots and the remaining attempts budget, and zero once the
attempts or hours budget is spent. An open request reserves the node's single
outstanding proposal round, so no second request is made while it is open; it
may be waiting for capacity, running, or awaiting filing after deposit. A
running proposer session is identified by its matching started phase and
session, not by an open request alone. A node that is
paused or blocked, has pending commands, has an active or conflicted node
restack, has a landing intent, has a merged or closed PR, or is deferred for
runtime compatibility is not requested; the dispatcher instead records
`optimization.proposal-deferred {reason}` (`paused`, `blocked`, `command`,
`restack`, `integration`, `landing` or `compatibility`), and reconsiders the
node only after a fact that can clear the blocker lands on its log. The
request is the node's `propose` slot request, admitted ahead of ticket claims
at the node's level (§13.1, §12 "Slot admission order"). Before admission the dispatcher re-checks it against current
state: a request whose node has stopped, whose active-hours budget is spent,
whose room fell to zero or below the recorded room, or whose node has no free
concurrency slot, and for which no session has started, records
`optimization.proposal-withdrawn {request, reason: stopped|budget|concurrency}`.
A withdrawal clears the request and never counts as an empty proposal. A
session that already started keeps the room it was granted, and a deposit is
never trimmed.

The dispatcher provisions a workspace at the request head and launches the
node runner, which appends `propose.started {round, request}`, checks out the
head detached and runs the `ab-propose` skill. `ab context` materializes
`objective.json` (the effective objective, revision and revised fields),
`progress.json` (starting, current, best and threshold values, attempt counts,
attempts in flight, plateau, consecutive empty proposals and the request) and
`ledger.json` (settled attempts with near misses flagged, and attempts in
flight), with the spec, answered guidance and assets. `ab propose <file>`
takes `{proposals: [{id, title, strategy, body}], reason?}`: kebab-case ids
unique in the file and never used before by the node, single-line titles and
strategies, spec-standard bodies with no `autobuild-objective` block, at most
the request's room, and a reason when the list is empty (`ab propose --none
<reason>`). It deposits an `attempts` artifact and agent
`propose.completed {round, request, proposals, artifact}` atomically. The
proposer never creates tickets.

The dispatcher reads the deposited artifact once and creates one work ticket
per proposal, targeting the node, in the source's ready role. Each ticket
carries every `readyLabels` entry and, when `[tickets].readyAssignee` is set,
is assigned to that user, adopted tickets included, so intake lists it. Each creation
carries an idempotency key derived from the repository, the node slug and the
proposal id, so a crash between deposit, creation and recording adopts the
existing ticket instead of filing a second one. Until the record lands,
intake withholds ready tickets whose creation key matches a deposited
proposal. When every ticket exists it appends
`optimization.attempts-proposed {request, proposals, reason?}` and releases
the node's workspace. A source without the integration-tree capability, or an
unreadable artifact, raises an escalation on the node in phase `propose`
instead of creating anything. Two consecutive empty `attempts-proposed`
records stop the node: the dispatcher appends
`optimization.stopped {cause: exhausted, mode}` with the objective's stop
mode, and admission requests no further proposals. Recording the stop is
separate from applying it: aborting or draining attempts in flight under that
mode belongs to the stop policy, not to the proposer.

Discovery reads only build digests. Each build digest carries an
`optimization` signal, `false` for a plain node and a bounded summary for an
optimization node (stop, measurement, attempts in flight, concurrency,
attempt room, empty proposals, opening time, hours budget, the active-hours
`clock` view, the open request and its deposit, and the latest wake and
deferral sequences), from which the dispatcher selects nodes to request, file
or stop. Every build digest also carries `executionFacts`, the count of its
`execution.started` and `execution.ended` facts. A service whose digest lacks
the `clock` view skips the hours condition of a proposal request, which the
build read then confirms; one whose digest lacks `executionFacts` fails the
activity pass closed with the same typed capability error. A store service whose digest
lacks the member fails the proposer stage and the creation hold closed with a
typed capability error: nothing is proposed and every ready ticket carrying a
creation key is withheld that pass. There is no per-node fallback read.

**Stopping.** An optimization node is done when its number is good enough,
when it stops getting better, when its budget runs out, or when an operator
takes the progress so far. Every accepted attempt improved the node head, so a
stop at any point lands real, verified progress. The node records
`optimization.stopped {cause, mode}` once; the first one is kept. The causes:

- `threshold`: the node head's value (`current`, §15.5) has reached
  `target.threshold` in the objective's direction;
- `plateau`: `stop.plateau.attempts` consecutive `no-improvement` or `declined`
  settlements;
- `budget`: attempts filed reached `budget.maxAttempts`, or the node's active
  hours reached `budget.maxHours`;
- `exhausted`: recorded by the proposer when it has nothing left to try;
- `operator`: recorded by a human through `ab objective <node> --stop` or the
  operator tool `optimization.stop`.

The dispatcher checks every open, unpaused optimization node on every tick,
independent of janitor backoff and idle polling, from the reduced digest and
the current time. It records the first eligible cause in the order threshold,
plateau, budget, with the objective's `stop.mode`. The effective objective is
the one checked, so a quick revision of the threshold, budget or plateau takes
effect on the next tick with no replanning. `ab objective <node> --stop
[--drain | --abort]` and `optimization.stop` (input `{repo, slug, mode?}`,
receipt `{slug, cause, mode}`) record cause `operator`; without a flag the
objective's stop mode applies, and that defaults to `abort`. Both refuse a
build that is not a node, a node with no objective, a terminal node and a node
that has already stopped. `--stop` does not combine with revision flags. A stop
is final: a later revision is recorded but never resumes proposing.

**Active hours.** `budget.maxHours` counts the time the node's optimization
work actually runs, never wall-clock time since opening. The clock runs while
at least one of the node's attempts is executing, or while the node runs its
proposer or a measurement; overlapping runs count once. Executing means an
execution is open: from its `execution.started` to its `execution.ended`. A
queued attempt has no build, and a runner ends its execution on every wait
(paused, blocked on an escalation, a ticket wait, awaiting merge), so time
spent queued, parked or paused is never charged.

The value is an exact union of execution intervals, kept in the node digest's
`clock` (§15.5):

- The node's own `execution.started` counts when, at that moment, the node has
  an undeposited proposal, has no starting value, or has a panel head waiting
  for its progress panel. Its matching end closes the interval. Other node
  runs, such as a branch reconcile, are not counted.
- Attempt runs reach the node in dispatcher batches,
  `optimization.activity-recorded`. Every build has an `executionIntervals`
  reduced value holding its execution facts no node has acknowledged yet, each
  numbered from 1. On every tick the dispatcher compares each relevant attempt
  build's digest `executionFacts` with the count the node's clock has
  accounted, reads the value only for a build whose count grew, and records
  the new facts. After the node's batch lands it appends the advisory
  `execution.accounted {count}` to the build, whose value then drops those
  facts. An idle tick reads and writes nothing.
- Relevant builds are each in-flight attempt's newest build and the builds the
  clock tracks. The dispatcher's first pass over a node writes a batch with
  `starts: true`, before the node can file an attempt. From then on a build is
  tracked from its first batch, or from its attempt's `attempt.settled`, so an
  attempt that ends and settles between two ticks is still charged to its
  real end. The
  dispatcher releases a tracked build once no in-flight attempt runs on it, it
  has no open execution, and every fact is accounted.
- Closed activity before a batch's watermark is compacted into a running
  total, so the clock stays bounded. Each build's digest is read on its own,
  so a pass can miss a fact on one build that is stamped before a fact it saw
  on another. The watermark is therefore not the batch's latest fact but the
  store time the node recorded its previous batch: that pass wrote it before
  this one read any digest, so every fact stamped before it is visible. Facts
  may follow the watermark. Compaction also never passes the start of an open
  interval, so an end that a pass missed still unions exactly with the spans
  recorded after it.

`optimization.stopped` records the stop time `T` and closes the node's own
open interval there. From then on every surface evaluates active hours at
`min(now, T)`, so the value never grows after a stop. The next dispatcher pass
over a stopped node reads every relevant build's value once and writes a
final batch, `settles: true`, with every unaccounted fact at or before `T`;
an interval still open at `T` ends there. A settlement too large for one event
is chunked: earlier chunks add their pre-stop facts, as any batch after a stop
does, and only the last chunk settles. The clock ignores everything after
that settlement. Until it lands, which is normally the next tick, a surface
shows the value as `settling`: it may change once more, by attempt runs from
before the stop the node had not yet accounted.

A node opened before active hours keeps a defined budget. Its log reduces once
under the revised fold, so its own past proposer and measurement runs count.
Its in-flight attempts' builds enter tracking when the upgraded dispatcher
first sees them, with their whole execution history; attempts that settled
before its clock's starting batch are not charged. A stopped node that has not completed
gets one settlement, which adds its still in-flight attempts' runs up to its
stop. A node that already completed reports its own runs, clipped at its stop.

Every stop, whatever its cause, is enforced the same way on each tick until no
attempt is in flight:

- An attempt with no build, or whose build has not started work, is cancelled in
  both modes. A queued build receives a dispatcher `build.abort-requested`
  naming the stop.
- In `abort` mode a running attempt receives a dispatcher
  `build.abort-requested`, and the ordinary abort saga acknowledges and cleans
  it up.
- In `drain` mode a running attempt finishes and faces the landing gate, which
  settles it.
- An attempt cancelled before it has a build settles `stopped` through the stop
  enforcer. For an aborted build, cleanup is the single settlement writer; the
  landing gate and stop enforcer never settle it.

The first recorded `build.abort-requested` fixes the abort's cause. A node-stop
request records `origin {kind: optimization-stop, node}`; an operator request has
operator origin (no node-stop origin). Abort cleanup alone settles an aborted
build: `stopped` for a node-stop request, `aborted` for an operator request.
An existing request is never replaced: identical repeats are idempotent and
conflicting operator requests are refused. The stop enforcer waits for a pending
abort, so an operator abort before a stop remains `aborted`; an operator abort
during drain is also `aborted`. Settlement is conditional on the attempt still
being in flight, and the existing node sweep alone moves its ticket to rejected.


Dispatch refuses an attempt ticket of a stopped node, whether still in flight or
settled `stopped`, with the diagnostic `target optimization node <id> has
stopped; attempt <ticket> is cancelled`. Children filed any other way are still
admitted. No proposer session is admitted once the node has stopped or any stop
cause is eligible. A proposer session that had already started keeps its granted
allowance and may finish or resume; its deposited proposals are filed and
recorded, and the stopped node's attempt handling cancels and settles those
attempts, so no fresh attempt work runs.

**Completion.** An optimization node is complete when it has stopped, no
attempt is running or waiting to land, and its child enumeration satisfies the
node completion rule above. It then follows the ordinary node grammar through
verify, authorization and merge. Stopping is not consent: `ab merge <node>`
refuses an optimization node that has not stopped, or whose attempts are still
in flight, naming the reason. To land the progress so far, stop the node, then
run `ab merge` once it is ready.

**Judge panels.** A panel objective is measured by agent judges, because
absolute scores drift between sessions and crowd the top of the scale: each
judge says which of two variants is better. `BuildRunner.runPanel` runs one
panel over two heads, a candidate and a baseline, under one harness pin, and
returns the candidate's win rate. The node runner calls it for a panel node's
starting measurement and its progress, with panel ids
`baseline-<ruler>-<pin>-r<g>` and `progress-<ruler>-<head>-r<g>`; attempt
acceptance by win rate is a separate caller that records
`attempt.measured.winRate`. A run records `panel.started` with its
inputs and no order. For each pending judge it draws an order
(`candidate-first` or `baseline-first`) and materializes a fresh judge root in
the system temporary directory holding the two variants as plain trees `A/`
and `B/` in that order, a brief (judge, purpose, rubric path) and the
`ab-judge` skill as regular files. The variants are checked out from scratch
indexes in a private bare Git directory over the workspace's objects, with
every byte-altering attribute unset, so each tree carries the exact committed
blobs; every harness path, the rubric included, carries the harness pin's
bytes, and a harness file the pin lacks is absent. The skill is read from the
harness pin's `.agents/skills/ab-judge/SKILL.md`, or from the distribution
when the pin predates it, so a candidate cannot rewrite its judges'
instructions. That Git material lives outside every judge root and is removed
before any judge session starts.

The protected locations are the workspace, its checkout, its Git common
directory, the main checkout owning that directory, and a local store. Before
any material is written, the runner refuses a temporary directory at or under
one of them, or one from which Git discovery (across filesystem boundaries)
does not report "not a git repository"; any other discovery result fails
closed. After materialization it refuses a root that fails the same checks or
holds a checked-out symlink resolving outside the root, and fails the run with
that cause, which never names the path. Symlinks that stay inside the root are
kept. The judge's `ab` is a self-contained, judge-only bundle written to a
launcher directory beside the roots; the run refuses launcher text naming a
protected location or the distribution, and refuses to launch when `bun` or
the judge runtime's executable resolves only at or under a protected location
through the judge's filtered `PATH`. A runtime adapter that would pass a
protected path in its own launch arguments refuses the judge's start. Every
judge root and the launcher directory are removed when the run ends.

Each judge's order is recorded in the kernel fact `panel.judge-started` before
its session starts, under the `judge` role and the build's profile, with the
judge root as working directory; all pending judges run concurrently. The
judge's environment and Store authority are those of §8.1. The judge
runs `ab judge context` and ends with `ab judge prefer`, which records
`panel.preferred {panel, judge, session, preference, reason}` without the
order, attributed to the judge session; a local judge's outbox is committed by
the runner after the turn with the same atomic check the service applies.
After the turn the runner makes one reduced read and, when the session
preferred, records `panel.judged {panel, judge, session, order, preference,
reason}`, the durable judgment, then `panel.judge-ended` with the outcome and
the transcript. A preference for the candidate scores 1, a tie 0.5 and the
baseline 0; the win rate is the mean over `panel.judged`.

A judge launch follows the `judge` role's provider alternates under the §8.4
eligibility rules; a credential delegation failure, an expired budget and a
shutdown are not eligible. Each target is its own judge session in the same
root and order, with its own `panel.judge-started` (its `substitution` naming
the failed session), credential, stream and transcript. Each alternate's
executable is checked like the primary's before it launches; a refused
alternate is not started, ends the chain, and its reason is appended to the
failed session's error. A fallback happens only after the failed session's
preference is settled and its `panel.judge-ended` is recorded, and never after
any preference, saved outbox or unreadable outbox for that judge; a preference that raced that
end stops the chain and is completed like any saved preference.

Nothing Autobuild gives a judge reveals which variant is the candidate: not its
context, its environment, its labels, the location or names of its variant
worktrees, its store credential, nor any git metadata reachable from its
working directory. Nothing under the judge's root links back to the repository
it was prepared from, and nothing Autobuild supplies (environment, `PATH`,
launcher content, launch arguments, working directory, scratch ancestry) names
a protected location, whether by its real path or by a path that reaches it
through a symlink, including a path embedded after a prefix such as `-I` or on
one line of a multiline value; an inherited path that cannot be resolved is
dropped too.
This guarantee covers the channels Autobuild provides; a
judge process deliberately searching the filesystem outside its root is the
shared trust boundary of unconfined local agent sessions, and no general
sandbox is claimed.

A run with the same panel id resumes from its recorded facts and refuses
different inputs. A judge session started and never ended is closed as
`reclaimed`, after any outbox preference it saved is committed while it is
still open; its stream, if any, is closed after that commit and before the
`reclaimed` end. A judge with a saved `panel.preferred` and no `panel.judged`
is then completed from that preference and its session's recorded order
without a new session. Only judges with no preference run again, each with a fresh
order. A judge outcome of `no-terminal`, `failed` or `expired` counts as a
failure, except a session that a later start's substitution replaced: only a
chain's last failure counts; after two counted failures for one judge the run fails, naming the
judge and its last outcome. `interrupted` (shutdown) and `reclaimed` do not
count. A run that cannot prepare its variants fails with the Git output tail.

A failed node panel records no value and raises the kernel escalation
`node-panel-failed-<panel>` with policy cause `measurement-failed`. The
generation `g` in a node panel's id is the number of answered failure
escalations for its base, derived from reduced state: a restart before the
answer resumes the same run, and an answer starts a new run with no counted
judge failures.





## 14. Operator UI

The UI layer is defined by the seam, not any implementation: **subscribe to
events, render, send commands** — commands being events appended to the
applicable build or repository log (§15.2.7). The event vocabulary *is* the
UI API; forge mutation remains kernel/dispatcher plumbing. Anything a UI
displays is a reduction of the logs, and anything it does is an event — so
every frontend (the terminal dashboard and the web UIs) is the same adapter
pattern against the same store, and a dead runner still receives commands on
resume.

The standalone web UI, `ab web`, is a store-only, read-only frontend. It binds
loopback by default and refuses a request whose `Host` is not the bound
address, `localhost` or `127.0.0.1`; `--host` widens the bind with a warning
that the server has no access control. Every page carries the CSP
`default-src 'self'` with a fresh per-response style nonce, and the page loads
only a client bundle prebuilt from `packages/ui` and committed with the
package, so serving it adds no runtime dependency. One refresh loop, alive
only while at least one browser is subscribed, fans each changed model out
over one server-sent event stream. It appends nothing, takes no lease and
registers no presence.

Every local web server (`ab web`, and checkout-scoped `ab dispatch --web`
including viewers and hot-upgrade successors) is discoverable through a
per-process runtime record, `<localStateRoot>/web/<pid>.json`, carrying `url`,
`host`, `port`, `pid`, `launcherPid`, `kind` (`web`, `dispatch` or `viewer`),
`repo` and `startedAt`. It is written atomically once the server is bound and
before the URL is announced, and a clean stop removes only its own file;
failures warn and never stop serving. `ab web status [--json] [--store <ref>]`
reports the hosted operator URL (`<service>/?repo=<repo>`, when the selected
store is HTTP(S)) and every live local server from Git metadata, config and
those records alone: no BuildStore read and no network request. Dead records
are pruned; the records never reach the event log.

Its frame is the repository header and notice plus the overview. A fresh
process starts the overview from the `buildRoster` and `doneEscalations`
rollups (§7.7) and targeted reads of its live and escalated done builds, then
advances it by the changed-builds feed. Its
recurring reads, made only while a browser is subscribed:

| Occurrence | Reads | Cost |
|---|---|---|
| Every tick | `getRepoChangePosition` | 1 call, 0 event rows |
| Position moved | `repositoryReadFacts` (with `getRepo`), `listBuildsChangedSince` | 3 calls; the feed returns only builds changed since the last poll |
| Per changed build | `getBuild`, `buildReadFacts`, and while the build is visible `listStreams` and its pinned effective-config artifact | 4 calls, that build's new rows |
| A changed build started, finished, aborted or is done | `buildRoster` | 1 call per poll |
| New effective-config ref | `getRepoArtifact` | 1 call per ref |
| Cold start: first read, repository reset | `buildRoster`, `doneEscalations`, the per-build reads for each live build, each aborted entry among the roster's newest finished builds and each done build with an open escalation | O(live builds + escalated done builds), independent of history |

No read grows with history, build count or tab count, and nothing is read
while no browser is connected. The overview never lists builds, analytics
requests read one listing page, and nothing reads events. A
remote store that lacks the roster, `doneEscalations` or the feed, or serves a
different rollup version, fails the read with its typed error and never falls
back to either. Until the dispatcher records an
effective configuration the frame has no `overview` and makes no build read.
The web protocol's overview and rows carry the shared dashboard projection's
terms: status, phase, attention, waits, step timers, finished outcomes, the
dispatcher mode and the attention list. The terminal dashboard renders the
same values. For `ab web` the dispatcher mode is `running`, `stopped` or
`handoff`, never `viewer`.

The UI has three pages. The overview at `/` shows the dispatcher mode,
capacity, the attention list, and the active, queued and recently finished
build rows. The build page at `/builds/<slug>` shows one build's header,
ticket, phase, steps and attention, then its timeline. The analytics page at
`/analytics` shows where build time goes (RFC 0007 §7): a Gantt of builds,
one row per build coloured by phase and wait, and a step-duration table with
each step's mean, P50, P90 and P99 per run, or its total time. A window (24
hours, 7 days by default, 30 days, or all retained history) and filters for
outcome (merged by default, or all) and kind (leaf by default, node or all)
apply to both charts. The overview and build page render the frame's shared
projection values and update from the event stream. The page HTML carries the hub's current frame as
a layout hint, which the page renders masked as its loading skeleton, never as
facts. A page request reads nothing while the hub holds a frame; otherwise it
waits for the hub's one shared read to deliver its first frame, data or a
failure notice, bounded at 10 s. Live changes never move on-screen content:
reserved slots take timer ticks and step changes, and any other change fades
out, relayouts and fades back in from its first changed block.

Analytics and build timelines are explicit reads, never pushed or polled
(RFC 0007 §9.3). Two read-only JSON routes serve them:
`GET /api/analytics?window=&outcome=&kind=&page=` answers both charts for
one query, and `GET /api/builds/<slug>/timeline` answers one build's
`buildTimeline` value. Every frame carries the repository change position it
was read at; the page fetches on load and on every query change, and fetches
again only when a frame's position differs from the one its last answer was
asked at. An unknown value answers 400, an unknown build 404, a server
without an open store 503, and a store failure, including a remote server too
old to filter the listing, 502 with its message; nothing falls back to an
unfiltered listing or to events.

The Gantt's page is 25 builds matching the filters that the store wrote to
during the window (`listBuildsPage` with `activeSince`), most recently active
first. That set includes builds whose only write in the window was not an
event, such as an artifact or a lease release. The window starts where the
step-duration rollup's read does: UTC midnight of the first day the window
overlaps, or the retention cutoff for all retained history. One analytics
source per server process serializes requests and keeps settled timelines in
memory, so its reads are:

| Occurrence | Reads | Cost |
|---|---|---|
| Every request | `getRepoChangePosition` | 1 call, 0 event rows |
| Position moved since the last request | `listBuildsChangedSince` | 1 call; the builds it names leave the timeline cache |
| New query, page or UTC day | the `stepDurations` rollup value, one `listBuildsPage` | 2 calls, at most 26 index entries, 0 event rows |
| Per listed build not in memory | its saved `buildTimeline` value | at most 25 per page, that build's new rows only |
| Timeline request, build not in memory | `getBuild`, its saved `buildTimeline` value | 2 calls |

A repeated request on the same UTC day while nothing changed costs one
`getRepoChangePosition`.

`ab dispatch --web` serves the same server from the dispatcher process, over
the same hub and overview source as `ab web`, reading through the store the
dispatcher opens. Its frames carry the repository header, notice and
overview, and it serves no frame before that store is open. While no browser
is connected it adds no store reads to dispatch; while one is, open tabs share
exactly the bounded reads tabulated above for `ab web`. Analytics and timeline
requests are explicit reads once its store is open, and answer 503 before.
A TTY keeps the terminal dashboard, which
shows the URL right-aligned on its first line in every generation;
under `--plain` or without a TTY the web UI is the only presentation. The
server binds before the repository lease, so a taken port fails dispatch
before it claims anything. For `--web` without a fixed port, the launcher
reserves a free port once and pins `--port` into every generation's argv. A
generation closes its server before it appends `dispatcher.terminal-released`,
and its successor, which already holds the lease, rebinds the same port, so
the URL survives automatic runtime upgrades. Only a first generation announces
the URL on stdout; a TTY dashboard shows it on its first line in every
generation.

Within the immutable generation, interactive `ab dispatch` owns the terminal in a frontend process and supervises
one private child containing the dispatcher, build runners, Harvest, config and
plugin loading, and every ticket/forge/workspace/runtime adapter. The frontend
has no handle on those adapters: it reads build and repository streams plus
referenced artifacts, writes operator commands, and keeps only presentation
state (selection, scroll, composer text, confirmation) in memory. The child
publishes a run-correlated effective-config artifact before its first tick and
records tick/queue diagnostics, reload outcomes, runner coordination, and
normal/abnormal lifecycle as repository facts. Thus a rejected on-disk reload
cannot change the displayed effective capacity, and a frontend restart can
reconstruct every operational notice from the Store. Observation pressure is a
separate display-only reduction: the interactive frontend scans the shared
BuildStore directly, pairs the current unclaimed count with the effective
config's `policy.harvestThreshold`, and retains the last successful count while
showing a refresh diagnostic after a failed read. It appends no event and does
not use `dispatcher.tick-completed` to transport the sample; the headless child
therefore runs ticks without a dashboard, terminal, or frontend connection.
Before the first successful sample the frontend renders only the diagnostic,
never a fabricated zero. Non-interactive dispatch performs no frontend-only
sampling. Repository polling advances from the last observed sequence rather
than replaying the growing journal on every frame. SIGINT, SIGHUP, SIGQUIT, and
SIGTERM restore terminal modes immediately and ask the child to stop; repeated
signals remain graceful while a dispatcher tick is crossing the ticket-claim
boundary. The frontend reaps the child before finishing, and for SIGHUP or
SIGTERM it only then restores the default disposition by re-signalling itself.
A drained SIGQUIT stop instead exits with status 131 (128 + 3), because
SIGQUIT's default action dumps core. A launcher-supervised generation reports
that stop through its stopped exit and leaves the 131 to the launcher. A child also stops when its terminal-owning parent dies. A timed-out
child is terminated unless such a tick is open, in which case that tick first
reaches a recoverable durable boundary. The run-stopped fact and frontend result
distinguish a graceful drain, an actual forced termination requested by the
operator, and an unsolicited abnormal exit, retaining available exit-code,
signal, and error evidence. Resident `--plain` and non-TTY generations run
the line-oriented kernel directly. `--once` bypasses the launcher, performs
one tick and drains its in-flight work. The launcher forwards stop signals and
waits for the generation to drain before returning.

Interactive watch presentation enables xterm focus reporting (mode 1004) only
while it owns terminal input. Local-store reads keep the same cadence regardless
of focus. Network stores (remote HTTP and Postgres) use 5-second polling while
unfocused, including session feeds and automatic session recovery. Focus-in
refreshes immediately. Terminals that send no reports remain focused. Every operator key requests an immediate refresh
unless one is already running and holds the 500 ms cadence for at least 30
seconds while focused (or on a local store). Otherwise retained nonterminal
builds (including abort cleanup) use 500 ms polling and an empty dashboard uses 5 seconds. Cached elapsed counters
may repaint without reads. Focus never pauses the dispatcher kernel. Job-control
suspension restores owned terminal modes and raw input before stopping; resume
reenables them, assumes focus, and refreshes immediately. Teardown disables focus
reporting even when no frame painted, with synchronous process restoration for
catchable faults. Plain, non-TTY, and once runs never enable focus reporting.

Interactive frames first read `BuildStore.getRepoChangePosition(repo)`, a canonical
unsigned decimal string. Unknown repositories return
`"0"` without creating state. Each repository's durable position advances in the
same transaction as build creation, build/repository event insertion (including
artifact-backed and tick writes), or a stored dispatcher lease holder transition.
Other repositories, failed writes, denied claims, same-holder renewals, heartbeats,
and passive expiry do not advance it. It is separate from journal sequence cursors.
Positions are ordered: a later advancing write yields a strictly greater value,
compared numerically. Build creation and every build event also record the new
position as that build's latest change position, in the same transaction, which
the changed-builds feed (§7.2) reads.
Unchanged positions reuse the complete presentation snapshot; an ordinary refresh, focused or unfocused,
then makes exactly one store request. Discovery never lists builds: a cold
start (initial hydration or a feed reset) samples the change position, then
reads `listOpenBuilds(repo)` and the `doneEscalations` rollup (§7.7); every
later refresh reads only `listBuildsChangedSince` from that watermark and
re-reads the builds it reports. Position or configuration changes, and at most
ten seconds between full reads, refresh the snapshot, including the visible
builds' stream and artifact enrichment. A remote store on a different
`doneEscalations` version, or without the open-builds or feed routes, fails the
refresh with its typed error and never falls back to a listing. Failed or
cancelled reads do not acknowledge the sampled position. Open session feeds poll
independently; kernel ticks and watch/wait retain their existing reads.

SQLite installs an additive counter table and transactional triggers on open.
PostgreSQL installs the corresponding additive table/functions/triggers through
explicit migration before deploying the new service; the core schema version
and checksum stay unchanged. Existing counters start at zero, with no replay,
and migration reruns preserve counters. The per-build positions live in a
separate additive table. When it is first created, in the same transaction,
each repository with builds advances by one and every existing build is
recorded at that new head, so the feed reports pre-existing builds once and
never misses one. The paged listing's per-build facts live in another
additive, trigger-maintained table, backfilled once from each build's latest
relevant events when it is first created. Later opens and migrations cost one
catalog lookup. Hosted reads use one GET `/repos/:repo/change-position`
returning only `{ position: string }`; `/repos/:repo/builds` returns scoped
build records; `/repos/:repo/changed-builds?since=` and
`/repos/:repo/build-page?limit=&cursor=&kind=&outcome=&activeSince=` serve the
feed and the paged listing, and `/repos/:repo/merged-build-page?limit=&cursor=&since=&until=`
the merged listing. `/repos/:repo/changed-builds?since=&wake=1` serves the wake
feed and echoes `wake: true`, `/repos/:repo/wake-head` the wake head and
`/repos/:repo/work-builds?dueBy=|prNumber=|headSha=|targetBranch=|branch=|ticketSource=&ticketId=|publishedSha=|execution=1|ticketWait=1|node=1|openPr=1|slotCandidates=`
the work-build index, echoing the applied `query` kind (a client requires the
echo for the duty filters and slot candidates, which an older server would
answer as every work build), `/repos/:repo/related-builds?childrenOf=|ticketId=`
the related builds, POST `/repos/:repo/landings` the landing index (echoing
the applied `query` kind, which a client requires), `/repos/:repo/readiness`
the readiness head and ever-node fact, `/repos/:repo/landing-revision`
the landing revision, and POST `/repos/:repo/slot-idle` records an idle slot
verdict. All of these routes authorize the repository before reading and
support repositories with builds but no journal; a server without a route
answers 404, which a client reports as a typed capability error and never
answers by listing builds or reading events.

Durable operator settings (intake, repository pause, harvest gate) and pending
single-ticket start requests survive restarts through the repository journal. Per-merge hold and merge commands
live in the build log. Merge policy is declarative dispatcher configuration
(§15.7); there is no writable repository auto-merge default.

The **operator sandbox** is the third execution kind beside build and harvest
executions: a persistent, credential-free, per-session-owner-per-repository
environment behind registry tools (`sandbox.*`, AUT-340), provisioned like a
build workspace and exposed to operator agents only through those tools. The
typed tools are the only route to state from inside it — the environment
receives no store, forge, ticket-provider, or model credential, and
`[orchestrator].sandbox.environmentVariables` may never name one. Its lifecycle
is repository-journal fact: provisioning/provisioned/resumed/provision-failed/
activity/refreshed/stopped/closed/released facts bracket one deterministic
environment per session owner × repository, the dispatcher tick's idle
settlement stops an environment whose evidence is stale (settling an orphan
exactly as harvest executions are settled), and `ab repository status` reports
each session owner's sandbox. `sandbox.open` returns at once and starts
provisioning or resuming in the background of the serving process, journaling
`provisioning` and then the attempt's outcome; every other tool refuses typed
`sandbox-not-ready`, naming the state, until the environment is live, and
never provisions. `sandbox.status` is a bounded poll: one reduced repository
read plus one provider probe. Its only write records a finished background
attempt's outcome the journal still lacks, exactly once across processes,
through the repository compare-and-append; a `provisioning` journal whose
provider reports no environment, with no attempt in the serving process, is
failed once its grace period passes. Failure evidence in the provider is
destroyed only after the journal records the failure: `sandbox.open` probes
first and records a reported failure before the provider may replace the
environment, refusing with nothing discarded when it cannot.

On `vercel-sandbox` the provisioning state lives in the guest, so any
process can read it with one probe. `sandbox.open` returns after a lookup, at
most one probe and one update. The short host-driven phase (create, checkout,
credential scrub, Bun, system provisioning, distribution) runs in the serving
process's background seam (`waitUntil`, Next's `after()` on a hosted
deployment); the slow tail (dependency install, runtimes, setup, marker) runs
as one detached guest command, bounded by the session timer rather than the
function limit. The sandbox is created and resumed with a provider timeout of
`[orchestrator.sandbox].idleMinutes`, and every tool call extends it, so the
provider's own timer stops an idle sandbox with no dispatcher tick; the
dispatcher's idle settlement remains a second stop. A timer-stopped sandbox
refuses tools as `stopped` until `sandbox.open` resumes it with its committed
and uncommitted state intact; `sandbox.status` never resumes one. A failed
environment is kept, stopped by its timer or by `sandbox.close`, until the
next `sandbox.open` records the failure and replaces it, or until
`sandbox.reset` or release.

`sandbox.close` stops
the environment and keeps its checkout (`closed`); `sandbox.refresh`
fast-forwards a clean checkout to the current base head (`refreshed`, which
moves the publication base) and refuses a dirty or diverged one unchanged. A session owner's work
leaves the sandbox only through `sandbox.publish`, which takes the checkout's
head (or an explicit commit) to a deterministic operator branch and a pull
request against the base branch and records published/publish-failed journal
facts. On a hosted deployment only the `vercel-sandbox` provider can host the
environment, so a project with any other workspace provider gets it from the
deployment's Vercel Sandbox provider, cloned in the guest with the deployment's
forge token placed only in the host-side upload-pack egress transform; without
those deployment credentials the tools refuse `sandbox-credentials-missing`.

Successful dispatcher ticks with no effects, counters, diagnostics, queue change,
sampled triage-count change, or attention transition append no tick boundary
events. Only a dispatcher feeding an interactive dashboard samples the triage
count, at most once per 60 s, outside dispatcher ticks, from the ticket
source's state counts; each tick publishes the last good sample. A viewer
(`ab dispatch --viewer`, or the default viewer placement for hosted dispatch)
reads the configured triage state's count itself, at most once per 60 s while
its dashboard runs, through the ticket source's bounded state-count answer
(`countStates`, the hosted `state-counts` operation). It never lists tickets
or reads events for it, and its header shows only its own last successful
count, never published status; a headless tick still makes no triage read. The first queue baseline,
failed ticks, meaningful ticks, diagnostic clearing, failure recovery, and the
first retry after a source cooldown remain recorded. Recorded starts may arrive
with completion; optional `startedAt` preserves the actual start time, falling
back to envelope time for historical journals.

Watch mode keeps running when both a tick and its failure publication fail,
warning locally with both errors. Failed iterations wait at least the configured
interval or one second, whichever is longer. One bounded in-memory episode
retains the original error, count and observation window; recovery appends a
standalone `dispatcher.tick-failed` diagnostic before the next operational tick.
An unacknowledged diagnostic remains pending and may be duplicated after a lost
response. Reporting never closes a later tick boundary or gates committed
handoff acceptance. Explicit shutdown, supersession and fatal forge publication
still stop the loop. Once mode ends its run after its single tick: a failed tick
whose `dispatcher.tick-failed` is durable records a normal `dispatcher.run-stopped`
with exit code 1 and the error, then rethrows the original error; an unreported
failure, a fatal forge publication or a fatal ticket preparation stops abnormally.
Stopping before recovery leaves only local warnings for unreported failures.

A dispatcher with a hosted ticket source publishes its ticket policy and settles
targeted listing at its first tick boundary, as ticket preparation, not while it
is constructed. A transient preparation failure is a tick failure retried on the
next tick; a permanent one (authentication, a service predating the policy, a
validation error) is fatal. A tick-failure episode spans runs, so consecutive
one-tick runs accumulate one: any completed tick ends it, as does a clean,
abnormal or forced stop of the run that last failed, but a new run or a one-tick
run's normal stop after its failed tick does not.

Repository tick telemetry is bounded mutable operational metadata, like leases.
`beginRepoTick` persists the open boundary before unsafe work; `finishRepoTick`
atomically replaces it with actual completion time and outcome and appends any
validated tick boundaries. Both are fenced by the unexpired repository lease,
and neither renews it. Unchanged standing ticket counts and diagnostics do not publish
tick pairs. Changes to those counts or diagnostics, per-tick activity, recovery from a
failed tick, and due attention retries still publish. The last published diagnostics
remain visible while lease-fenced completion telemetry advances independently of the
journal cursor. Quiet completions advance telemetry without advancing the
journal. Readers refresh telemetry independently of event cursors, correlate it
by run, and merge with historical completions by actual time; heartbeat never
stands in for tick completion. Telemetry survives lease release. Safe shutdown
uses the matching run's open observation, historical journal boundaries when
absent, and refuses forced termination when the observation cannot be read.

The repository dispatch lease lasts `policy.dispatchLeaseTimeoutSeconds`
without renewal (60 by default) and is renewed every
`policy.dispatchLeaseRenewalSeconds` (20 by default; it must be less than the
timeout). A claim stores the timeout with the lease, so a reloaded pair is
adopted at the next tick through a same-holder claim. Claims and adoption are
serialized, and a renewal answered under an earlier pair is discarded, so the
holder's local deadline never outlasts the stored expiry. A holder whose own
lease lapsed — a host stall longer than the timeout, or renewals lost to a store
outage — starts no ticket claim, launch, execution start, provisioning, forge
write, `git push` or status publication, including from a continuation that
resumes mid-operation; those effects are fenced where they are called. It then
reads the repository record: when the record still names it, expired or not, it
claims the lease again and carries on; when the record names another run, or
there is no record (only a holder's release clears it), it stops as
`superseded`. An expired lease of its own is never treated as a takeover, and it
never records a `tick-yielded` naming itself. A store error is retried at the
next renewal or tick. An effect already in flight when the stall began
completes; cancelling it could tear external state.

Both dashboards show each accepted unfinished generation handoff, naming its source
and target runtimes (version and abbreviated commit), mode and drain deadline
(`unknown` for missing historical facts). A drain-mode outstanding execution
adds `(draining)` to its build without replacing lifecycle status. Matching
settlement clears the marker; accepted completion clears the banner. Takeover,
an expired deadline and an empty outstanding set do not clear the banner.

The operator's job across many concurrent builds: see status at a glance,
act on a selected build, find blocked builds, answer escalations, and inspect
any build's trail. Each dashboard build row spends its header on identity and
lifecycle status, with the pipeline and its per-step elapsed values below it;
controls and diagnostic lines expose actions, pending dispatch, abort cleanup,
setup failures, and blockers. Dashboard rows derive from build and repository events and
effective configuration only, so heartbeat or lease renewal without an event
does not alter them. Every nonterminal build, including `queued`, has a
dashboard row; a pre-run row names its pending dispatch boundary or latest
durable failure. A `done` build with an open escalation, such as a
post-landing integration audit raised after it completed or an escalation
raised during abort cleanup, also has a row, `BLOCKED` with the note
`done` and its question, until an operator acknowledges it with `ab answer`;
it holds no slot and offers no other control. A human may discard only such a queued build. Discard is
dispatcher cleanup, returns the ticket to its
configured Ready state, and completes with
`discarded`; it is deliberately distinct from abort, which returns work to
Triage for human judgment by default, or to Ready when the operator asks. Any selected nonterminal build can be aborted from
the list or detail view with `a`; Enter confirms and Escape cancels, so the first
keypress never writes destructive intent. CLI and dashboard both append the same
`build.abort-requested` fact through the shared control service. The concrete
presentation (layout, key bindings, exact colors) is owned by the dashboard
implementation and its tests. The status words and their tones are not: they
are fixed below.

**Status words.** Every nonterminal build row shows one status word from a
closed vocabulary. Both dashboards, `ab builds` and build status render the
same words from the shared dashboard projection. A word's tone is its color
(`DESIGN.md`, "The Color Is State Rule"), and tones nest inside the slot model
(§12 "What holds a slot"): each tone falls wholly on one side of it. Every
green word holds a slot. Every other word holds none. Words refine their
tone's category and never cross it, so the color tells whether a build is
using a slot and the word tells why.

| Tone | Slot | Word | Shown when |
|---|---|---|---|
| green (`ok`) | held | `RUNNING` | a runner is working |
| | held | `STARTING` | no runner is working yet: provisioning, a relaunch, spec publication, a publication retry, a pending ticket-wait decision, an upgrade drain, a suspended session |
| | held | `PAUSING` | a pause was requested and the runner is still stopping |
| | held | `ABORTING` | an abort was requested and the runner is still stopping |
| teal (`live`) | requested | `QUEUED` | parked work waiting for admission; the note names the request (`resume`, `reconcile`, `verification`, `reopen`, `propose`) and marks urgent, high and low waiters |
| amber (`held`) | none | `WAITING` | a finished pipeline waiting for a merge decision or on hold, an entered ticket wait, or a `revise-spec` answer waiting for its revision; the note says which (`merge decision`, `on hold`, `on <tickets>`, `spec revision`) |
| | none | `MERGING` | a finished pipeline with merge consent, waiting for merge gates or for the forge to merge, or a merged PR whose completion is pending (note `merged`) |
| | none | `PAUSED` | an acknowledged pause |
| | none | `COLLECTING` | an integration build collecting child work |
| red (`alert`) | none | `BLOCKED` | an open escalation, other than a ticket wait's own, or a failed node verification waiting for a repair child; the note `done` marks a completed build whose escalation awaits acknowledgement |
| dim (`pending`) | none | `CLEANING` | abort cleanup |

A build's slot state picks its tone first, then the word within that tone.
`BLOCKED` outranks `PAUSED` for a paused build with an open question.
`PAUSING` and `ABORTING` describe a runner winding down, so only a build
holding a slot shows them. A build without a slot keeps its word until the
acknowledgement, which is not gated. A resumed pause is `QUEUED` until it is
admitted again; there is no separate resuming word. The reducer's `queued` and
`running` statuses are lifecycle facts, not display words: a newly claimed
build shows `STARTING`, a settled build shows `WAITING` or `MERGING`, and a
merged build not yet completed shows `MERGING` whatever its consent.

A harvest run is never a build and never holds a slot. Its row shows
`HARVESTING` (teal) while it works, `PAUSED` or `SUSPENDED` (amber) while it is
stopped, and `ESCALATED` or `FAILED` (red) when it needs a human. Finished rows
show their outcome (`MERGED`, `CLOSED`, `ABORTED`) in their own section, and
step marks keep their own tones. The capacity line reads
`<occupied>/<capacity>`, where occupied equals the number of green build rows,
followed by the parked work and start requests waiting for a slot, in
admission order.

## 15. Event vocabulary

Drafted by walking one build's happy path end to end, then three unhappy
paths (verify failure, review stall, sandbox death). Four decisions this
exercise forced are marked **[D1]–[D4]**; all four are **confirmed**, with
[D1] extended to cover merge standardization and conflict resolution (§15.7).

The complete vocabulary is frozen in code: build payloads in
`packages/core/src/events/payloads.ts`, repository workflow and control payloads in
`packages/core/src/events/repository.ts`. Every adapter validates before append. The
sections below define the envelope, the conventions that govern every event,
and the walkthroughs that motivated the design — not a field-by-field
catalog.

### 15.1 Envelope

Every event shares:

```jsonc
{
  "build": "auth-rate-limit",     // build slug
  "seq": 42,                      // per-build, monotonic, assigned by the store on append
  "ts": "2026-07-15T14:03:22Z",   // assigned by the store
  "actor": { "kind": "agent", "role": "code-review", "session": "s_9f2" },
  "compatibility": { "writerVersion": "1.0.0-beta.1", "classification": "decisive" },
  "type": "code-review.verdict",
  "payload": { /* per-type, frozen in packages/core/src/events/ */ }
}
```

`actor.kind ∈ kernel | agent | human | dispatcher | ingester`. Agents carry
`role` and `session`; humans carry `user`. The store assigns `seq` and `ts`
so producers can't fake ordering. Repository-journal events use the same
shape with `repo` in place of `build` and their own per-repository sequence,
validated by the separate repository catalog so build reducers cannot
accidentally interpret repository state.

A human actor may carry an optional `via` marker for delegated writes —
`{kind: "session", id}` (the human account's operator-agent session) or
`{kind: "mcp", client}` (an MCP client) — so a team's audit trail can
distinguish "the human did this" from "the human’s delegated session
did this" or "an MCP client did this" forever. `via` is valid only on human
actors and only on build and repository events (session events are the
delegate's own log); validation rejects it anywhere else. The hosted service
stamps `via` from the authorizing token and rejects a write claiming a `via`
the token does not carry; events without it replay unchanged. Over a
transport with token authority (the hosted HTTP store) that rejection is an
authority failure — 403 `auth` (`AuthError` on the remote client), applied
after token verification and before catalog validation, so "not your
delegate" (403) stays distinguishable from "malformed event" (422
`validation`). A token without a `via` claim may not write delegated events
at all: any human write claiming a `via`, valid or malformed, rejects the
same way. Local adapters and the open (no-secret) remote server have no
token authority; there the backing catalog is the only `via` gate and every
rejection is `EventValidationError`.

### 15.2 Conventions

1. **Closed vocabularies live in type names; open ones live in payloads.**
   Phases are a closed set → `plan.completed`. Verify and finalize steps are
   config-defined (open) → `verify.completed {step: "acceptance"}`.
2. **Events carry facts, never derived state.** Build status is a reduction
   (§15.5); no event ever says "status is now X".
3. **Blobs live in artifacts; events carry refs** `{kind, rev}`.
4. **[D3] Code travels through the Forge, never the store.**
   `implement.completed` pushes the branch; events carry commit SHAs only.
   This is what makes cross-sandbox resume work (§15.6-C) and keeps the
   store lean. SHAs are momentary evidence, not change identity: a forge
   or future history rewrite can mint a new object id for the same change.
   The immutable build slug in the merged commit's terminal Git trailer
   `Autobuild-Build: <slug>` identifies the build's change across such rewrites
   (RFC 0001 §5). Branch presence is determined by exact parsed trailer values
   in reachable history, not recorded SHA ancestry. Kernel-owned single-change
   replay, durable rewrite facts and best-effort retained history (immutable
   forge archive refs, else BuildStore copies) preserve historical SHAs
   (§15.7); the original no-rebase rationale does not prohibit this retained
   replay standard.
5. **Append-only; corrections are new events.**
6. **Liveness is not history.** Heartbeats and runner leases are mutable
   columns on the `builds` table, never events — they would drown the log.
7. **[D2] Operator commands are events in the same log.** Operators (agents or humans) append
   `*-requested`/`*-cancelled` events (including queued-only discard), `escalation.answered`, and dispatcher
   setting facts; kernel or dispatcher plumbing acknowledges effects that
   require a boundary. The store is the *only* coordination surface — no side
   channel — and polling covers commands exactly the way it covers
   `subscribe`. A runner that is dead still receives pause/resume/abort
   commands and escalation answers on resume. Abort is the exception: the
   dispatcher acknowledges it itself for any node, and for a queued, paused
   or blocked leaf with no live execution lease. It never provisions a
   workspace or starts a runner to do so. While a turn is live, the runner
   subscribes from its session boundary and forwards pause or abort as caller-owned
   cancellation to the AgentRunner; it closes the session transcript without
   recording `phase.failed`, records suspension for pause, and acknowledges the
   current control. The supervising execution
   retains the lease until the build's complete process tree has been reaped.

### 15.3 Catalog

Authoritative in code (`packages/core/src/events/payloads.ts`,
`packages/core/src/events/repository.ts`, and the session catalog in
`packages/core/src/events/sessions.ts` — the third catalog, validated
separately like the repository journal's). The build and repository families,
with illustrative members:

| Family | Examples |
|---|---|
| Build lifecycle | `build.created` (carrying `assets`, the claim-time pin, §6.3), `workspace.provisioned`, `workspace.cleanup-required`, `workspace.fenced`, `workspace.commits-preserved`, decisive `workspace.commits-retained` (the same receipt when some head is a BuildStore copy, §15.7), `workspace.commits-lost`, `workspace.released`, `execution.started`, `execution.ended`, `infrastructure.failed`, `infrastructure.cleanup-attempted`, `dispatch.comment-posted`, `dispatch.failed`, `runner.attached`, `runner.runtime-recorded`, `runner.setup-failed`, `abort.remote-branch-deleted`, `abort.local-branch-deleted`, `abort.ticket-returned`, `build.ticket-returned`, advisory `slot.admitted {request?, need?}` (§12), `build.completed` |
| Operator commands [D2] | `build.abort-requested {reason?, to?, origin?: {kind: optimization-stop, node}}` → `build.aborted` (a human, or the dispatcher for an attempt of a stopped optimization node, §13.1.1); `build.pause-requested` → `build.paused`; `build.discard-requested`; `build.hold-requested {reason?}`; `build.priority-set {priority, level?}` (advisory slot-admission level, §12); `build.land-requested` → `landing.command-acknowledged`; decisive human `build.reopened {feedback?, spec?: {artifact, assets?}}` (§15.7); `escalation.answered` (optionally carrying a validated `reviewRoundCeiling`, or the `assets` sampled with a revise-from-ticket authorization) |
| Merge policy | `landing.decided` (candidate, matched rule/default, labels, target, mode, matched `paths?` summary); advisory `landing.deferred` (candidate, reason, rule, policy); kernel `landing.consent-revoked {commandSeq, source, rule, previousHead, head, consentedHead?, paths}`; `landing.native-enable-started`; `landing.native-applied`; advisory dispatcher `landing.polling-selected {candidate, decisionSeq, commandSeq?, detail}` and `landing.human-merge-required {candidate, decisionSeq, commandSeq?, cause: merge-queue-rule \| merge-queue-activity \| merge-refused, detail}` |
| Spec | `spec.imported`, `spec.authored`, `spec.revised` (either positive `escalation` sequence or exclusive `operator: {user, via?}` provenance for an idle node or a settled leaf's reopen, §15.7; optionally carrying `assets`, a re-pin of the ticket's assets, §6.3) |
| Sessions | `session.started` (including optional write-ahead continuation intent, budget ceiling, and the effective first `prompt` the bracket sent: the start prompt, the live continuation message, or the interruption notice); `session.suspended` with partial transcript and active duration (and, when the dispatcher settled it after its execution ended, that `execution {instance, outcome}`); `session.resumed` acceptance (stale reports are inert); reasoned `session.resume-fallback`; kernel-only `session.native-handle-recorded` with bracket and native execution identity; `session.ended` with transcript ref and usage (ordinary completion — the analysis corpus), or `session.ended {outcome: reclaimed, reclaimedBy: {instance, resumedFromSeq}}` (explicit transcriptless takeover) |
| Plan/code loops | `plan.started` … `plan-review.verdict`; `implement.started` … `code-review.verdict`; agent `implement.declined {round, reason, artifact?}` (decisive), an optimization attempt's alternative implement terminal: the build completes `closed-unmerged` and the dispatcher writes `attempt.settled {outcome: declined, note}` on the node (§13.1.1) |
| Verify/finalize | `verify.started {step, attempt, feedback?, baseSha?, headSha?, restackId?}`, `verify.completed {step, outcome, skipCause?: post-reconcile-policy \| clean-restack-policy, baseSha?, headSha?, restackId?}`, `verify.cancelled {step, attempt, cause: {step}, baseSha?, headSha?, restackId?}`, `verify.stage-failed {attempt, cycle, stage, failed, cancelled, baseSha?, headSha?, restackId?}`, `verify.reconcile-policy-captured {reconcileSeq, steps}`, `finalize.completed {pr}`, `finalize.step-started {step}`, `finalize.step-completed {step, ok, headSha?}` |
| Integration attention | Kernel/dispatcher `integration.verification-failed {id, head, parent, steps, guidance}`: one durable failed-cycle notification, recovered from exact verification receipts |
| PR summary | Kernel-authored `pr-summary.requested {occurrence, boundary}`, `pr-summary.attempted {occurrence, boundary, pr}`, `pr-summary.result {attempt, outcome, eligibleAfter?}`, `pr-summary.settled {request, disposition}`; sequence identities correlate durable starts, completed boundaries, attempts, and handoffs (§7.5) |
| PR attachments | `pr-attachment.designated`, `pr-attachment.hosted`, `pr-attachment.reclaimed`, `pr-attachment.reclaim-failed` |
| Leaf restacking | `target.moved {branch, sha, lineage?}`, `target.rewritten {branch, previousSha, sha}`, `target.rewrite-cleared {branch, sha, lineage?}`, kernel `target.rewrite-reprovision-prepared {branch, previousSha, base, from, sha}` and `target.rewrite-recovered {branch, previousSha, sha, base, recovery: reprovisioned \| accepted, escalation?, pendingLocal?}`, advisory `target.distance {branch, sha, head, count}`, `restack.prepared`, `restack.replayed`, `restack.publish-intended`, `restack.rewritten`, `restack.contended`, `restack.completed` (trigger `verify-entry`, `wait-resume` or `awaiting-landing`; an awaiting-landing intent, rewrite and completion may carry a frozen `cleanRestackPolicy {steps}`), `restack.advanced {trigger: wait-resume, cycle, observation, branch, from, to}`, kernel `restack.regenerated {id, files, commands, outcome, head?, reason?}`, kernel or dispatcher decisive `history.retained {operation: restack \| reconcile, id, base, store, target, unretained}` (leaf restacks and reconciles, §15.7) |
| Head path facts | advisory `head.paths-recorded {source, head, destination, mergeBase, total, preview, resolution?, artifact}` |
| Propose (§5, §13.1.1) | Kernel `propose.started {round, request}`; agent `propose.completed {round, request, proposals, artifact}` (the deposited proposal ids and the `attempts` artifact) |
| Post-PR [D1] | `pr.merged`, `pr.conflicted`, advisory dispatcher `pr.checks-failed {pr, head, buildHead, checks, total, digest}` and `pr.checks-cleared {pr, head, cause}` (forge CI on finished leaves, §15.7), `reconcile.progress-checked`, `reconcile.started`, `reconcile.prepared`, `reconcile.replayed`, `reconcile.publish-intended`, `reconcile.rewritten`, `reconcile.contended`, `reconcile.completed`, kernel `reconcile.superseded {attempt, cycle, cause: wait-resume \| dirty-worktree, restackId?}` (§11 "Ticket waits", "Dirty tracked worktree") |
| Forge signals (§8.10) | Advisory ingester `forge.signaled {forge, deliveryId, event, action?, subject}`: a verified webhook delivery named this build; `subject` is a `pull-request`, `commit`, `branch`, `merge-group` or `ticket` |
| Cross-cutting | `observation.recorded`, `escalation.raised`, `phase.failed`, `session.build-read-failed`, `session.build-read-recovered`, `phase.deferred`, `phase.deferral-escalated` |
| Ticket waits (§11) | Agent `wait.requested {id, phase, round, tickets, reason, publication?: {branch, base, sha, settlement: published \| requested}}`; dispatcher `wait.published {id, sha}`, `wait.refused {id, cause: unknown-ticket \| own-ticket \| completed \| no-source-ticket \| publication-lost, tickets, message}` and `wait.entered {id, escalation, tickets, reason, question}`; dispatcher, kernel or human `wait.ended {id, cause: operator \| automatic, message}`; dispatcher policy `escalation.raised {policyCause: wait-unresolvable}` ends an open wait whose ticket was rejected or deleted |
| Optimization (§13.1.1) | Dispatcher `optimization.objective-accepted {objective, revision, harnessPin, specRev}`; human `optimization.objective-revised {changes, revision}` (revision ≥ 2; `changes` a nonempty subset of threshold, epsilon, maxAttempts, maxHours, plateau, stopMode, concurrency); `optimization.baseline-measured {revision, head, harnessPin, samples, median, spread, report?}` (a panel records its self-comparison win rate and that rate's distance from 0.5); advisory `optimization.noise-exceeded {revision, head, harnessPin, median, spread, epsilon, effectiveEpsilon}`; dispatcher `optimization.proposal-requested {id, head, room, budgetUsed: {attempts, hours}}` (`hours` is active hours); dispatcher `optimization.proposal-deferred {reason: paused \| blocked \| command \| restack \| integration \| landing \| compatibility}`; dispatcher `optimization.proposal-withdrawn {request, reason: stopped \| budget \| concurrency}`, which clears an undeposited request and never counts as an empty proposal; dispatcher `optimization.attempts-proposed {request, proposals: [{id, ticket, title, strategy}], reason?}`, written after ticket creation, with `reason` required when `proposals` is empty; `attempt.measurement-requested {id, node, candidate, baseline, harnessPin, revision, metric?, purpose?}` (`metric` the node's command or panel metric; `purpose` the objective purpose, required with a panel metric); kernel `attempt.sampled {request, candidate, baseline, harnessPin, revision, samples, medians?: {candidate, baseline}, winRate?, report}` with exactly one of `medians` and `winRate` (`samples` is a panel's judge count); `attempt.measured {request, candidate, baseline, harnessPin, revision, samples, medians?: {candidate, baseline}, winRate?, delta, decision: improved \| no-improvement \| non-regressing \| regressed, spread?, report?}` with exactly one of `medians` and `winRate`; `optimization.progress-measured {revision, head, start, winRate, judges}`; `attempt.settled {attempt: {proposal, ticket, build?, branch?}, outcome: accepted \| no-improvement \| declined \| stopped \| aborted \| merged-unmeasured, measurement?: {revision, baseline, candidate, delta}, policy?: release-unmeasured, mergedSha?, note?, head?}`, with `measurement` required for `accepted` and `no-improvement`, `policy` required and `measurement` forbidden for `merged-unmeasured` (human actor), `policy` and `mergedSha` allowed only with it, `head` (the landed node head) only for `accepted`, and `attempt.branch` only for `declined` and `no-improvement`; `attempt.merged-unmeasured {proposal, ticket, build, sha?, reason: absent \| stale-head \| unrelated \| unresolvable, measuredCandidate?}`, with `sha` absent exactly for `unresolvable`; dispatcher `attempt.ticket-rejected {proposal, ticket, state}`, recording a settled attempt ticket move to rejected; dispatcher `attempt.branch-deleted {proposal, build, branch}` and `attempt.branch-cleanup-failed {proposal, build?, branch, error}` for a settled attempt's branch cleanup obligation; `optimization.stopped {cause: threshold \| plateau \| budget \| exhausted \| operator, mode: abort \| drain}`; dispatcher `optimization.activity-recorded {facts: [{build, n, instance, kind: started \| ended, at}], accounted, released?, watermark, starts?, settles?}`, at most 200 facts sorted by `at`, with `watermark` the bound through which the clock compacts, which records attempt execution facts into the active-hours clock; dispatcher `execution.accounted {count}`, advisory, acknowledging that a node accounted a build's first `count` execution facts. `execution.accounted`, `attempt.measurement-requested`, `attempt.sampled` and `attempt.measured` are on the attempt's log; every other member, including `attempt.settled`, is on the node's log. The dispatcher records `exhausted` after two consecutive empty proposals. All are decisive except advisory `optimization.noise-exceeded` and `execution.accounted`. A measurement failure is a kernel or dispatcher `escalation.raised {phase: measurement, source: policy, policyCause: measurement-failed}`. |
| Judge panels (§13.1.1) | Kernel `panel.started {panel, candidate, baseline, harnessPin, purpose, rubric, harness, judges}` (judges 1–20); kernel `panel.judge-started {panel, judge, session, order: candidate-first \| baseline-first, runner, model?, account?, stream?, substitution?}`; agent (judge) `panel.preferred {panel, judge, session, preference: A \| B \| tie, reason}` (nonblank reason, no order); kernel `panel.judged {panel, judge, session, order, preference, reason}`; kernel `panel.judge-ended {panel, judge, session, outcome: completed \| no-terminal \| failed \| expired \| interrupted \| reclaimed, error?, transcript?}`. All live on the log of the build that runs the panel, and all are decisive. |
| Repository journal | dispatcher setting facts; run lifecycle, effective config, tick/queue diagnostics, reload and runner outcomes; the `harvest.*` workflow, recovery, and ledger facts; `ticket-preparation.*` claim boundaries; `ticket.handed-back` and `ticket.handback-settled`; `ticket.start-requested`, `ticket.start-cancelled`, `ticket.start-settled` and the advisory `ticket.identity-recorded`; configured hook health `hook.failing`, `hook.recovered` and `hook.skipped` (advisory attention, §16.1); quiet advisory ingester `forge.webhook-received {forge, event, deliveryId}` per verified webhook delivery or ping (§8.10); quiet advisory webhook delivery health `forge.webhook-unannounced`, `forge.webhook-degraded` (repository attention) and `forge.webhook-recovered` (§12); the quiet, advisory, latest-only `dispatcher.webhook-ping-reserved {forge}` claiming the day's webhook ping (§8.10) |

Abort cleanup is a dispatcher-owned ordered saga. A runner acknowledges abort
for a running leaf; for a queued, paused or blocked leaf with no live execution
lease, and for a node, the dispatcher appends `build.aborted` itself and runs
the saga, never provisioning a workspace or starting a runner first. The first
`build.aborted` accepts the abort and closes, unanswered, every escalation open
at that moment. It also ends any janitor failure episode, so a cleanup failure
after it starts a new episode and escalates under a new id. A repeated
`build.aborted` closes nothing. While an
execution lease is live, the janitor defers the saga so it cannot race
process-tree teardown. Once that supervisor releases the lease, or an abruptly
orphaned lease expires, cleanup closes an open unmerged PR without overriding a
racing merge, releases the workspace,
deletes the exact published remote branch and exact local branch, unions the
`autobuild:aborted` label into the current ticket labels, moves the ticket once
to its destination and posts an abort notice, reports the hand-back, and only
then completes as `abandoned`. The destination is configured Triage unless the
request carried `to: ready`; then the ticket moves straight to configured Ready
with its blockers untouched, or falls back to Triage, listing the missing parts,
when its body no longer conforms to the spec standard. External effects are
idempotent and the three `abort.*` facts checkpoint projections across crashes;
`abort.ticket-returned` records the destination, the requested role, the reason
and the missing parts, so a retry reports exactly what the committed move did
and never writes the ticket again. Missing Forge capabilities or outages leave
the remainder due on the next tick. An optimization attempt is the exception:
its cleanup settles it `aborted` on the node's log and skips the label, the
move, the `abort.ticket-returned` checkpoint and the hand-back report, because
its node's sweep moves the ticket to the rejected role (§13.1.1). A closed
attempt PR likewise records no `build.ticket-returned`.

Abort's workspace release attempts commit preservation once. When preservation
fails, including when the forge defers or cools down the archive, it records
`workspace.commits-lost` (reason `abort: commit preservation failed — …`) and
releases anyway: abort discards the build's work, and the receipt is its paper
trail. Only lost repository authority, a mixed-version deferral or a live
execution lease stop the release. An uncompleted publication request is
recorded `publication.lost` without a settlement attempt. A failed provider
teardown records `infrastructure.cleanup-attempted` with pending cleanup and
stays due on the next tick, so no orphan environment is left behind.

Every dispatcher hand-back of a claimed or ready ticket other than completion —
abort, spec-standard bounce, preparation recovery returning a confirmed claim,
closed-unmerged PR and discard — appends one repository `ticket.handed-back`
only after its move is committed, and it is default watch attention. A build
hand-back's identity is its slug: closed-PR and discard moves checkpoint as
`build.ticket-returned`, and the dispatcher refreshes its repository view and
skips the report when the reduced set of reported, unsettled identities already
holds the slug, so an append whose acknowledgement was lost is never repeated.
`ticket.handback-settled` follows `build.completed` and prunes the identity; a
failed settlement is retried by a later tick, which keeps the reduced value
bounded by in-flight hand-backs. A preparation hand-back's identity is its
attempt, marked reported in the preparation reduction and pruned by its
resolution.

One deliberate subtlety worth recording: `pr.conflicted.baseSha` is
detection-time evidence, while `reconcile.progress-checked.baseSha` is the
kernel's authoritative observation for deciding whether a completed attempt
made progress and `reconcile.started.baseSha` is the separately refreshed replay
target for the next attempt. Agent context uses only the started fact, so a
reconcile never runs against a persisted or known-stale observation.

### 15.4 Finding schema and stall mechanics [D4]

```jsonc
Finding {
  "id": "f_3a91",                 // kernel-assigned at deposit, stable for the build
  "severity": "blocking" | "important" | "minor",
  "file": "packages/core/src/auth.ts",          // optional
  "lines": [40, 62],              // optional
  "summary": "…",
  "detail": "…",                  // optional
  "persists": ["f_1c22"]          // reviewer-marked: earlier findings this one continues
}
```

Stall detection splits along the constitution's line: deciding whether a new
finding is *the same disagreement* as an earlier one is fuzzy → **judgment**
→ the reviewer (fresh each round) receives the prior rounds' findings and
marks `persists`. Applying the threshold is mechanical → **determinism** →
the kernel raises `escalation.raised {source: "stall"}` when any persistence
chain survives `policy.stallRounds` rounds.

### 15.5 Derived state (the reducer)

The reducer retains every outstanding verifier keyed by step and attempt,
independent of the compatibility `currentPhase`/`currentStep` projection. Each
completion or cancellation clears only its member. Occurrence ownership comes
from the raising agent's session and its durable phase start, never a phase name
alone. Cancellation tombstones supersede delayed escalation raises and answers;
only effective escalations contribute to blocked status or engine routing.
Grouped stage failures use the decisive `verify.stage-failed` receipt. Existing
`Feedback.verify` stays a single `{step, report}` object on every known event.
The additive `implement.started.verifyStageFailure` sequence references the
complete receipt, retained across crashed implement reruns and guidance rounds.
Both new event types are decisive under version-tolerant reads, fencing older
engines while their known event payloads remain valid after projection.

**Reopen.** The reduced `reopen {seq, ts, user, via?, feedback?, spec?,
specPublishedSeq?}` holds the latest `build.reopened` (§15.7); `spec` mirrors the
event, keeping `assets` only when the reopen re-pinned them, and
`specPublishedSeq` is the seq of the operator `spec.revised` that published that
artifact. The reopen is a verify cycle boundary and clears the code loop's human
round cap (with a spec, the plan's too); it changes `pinnedAssets` only through
that publication. The log index exposes `codeRestartSeq`, the later of the spec
restart and the latest reopen, as the code half's boundary. The reopen governs
the current spec while it is feedback-only and later than the spec restart, or
while its publication is that restart. Until the leaf settles again after it,
the leaf asks for a `reopen` slot and landing readiness declines it.


**Mixed-version reads.** Within the supported client window, readers that
implement this contract preserve raw unknown facts and skip them in functional
reducers. Known payloads project away added fields recursively while retaining
validation of all known fields, required fields, enums and refinements. Writes
remain strict. Every build and repository catalog type has an explicit
`advisory` or `decisive` classification. Producers stamp their own release and
classification in envelope `compatibility` metadata before transport; backing
stores check supplied classifications against their catalog. Legacy known types
use the local catalog; legacy unknown types are conservatively decisive with
an unavailable-writer-version diagnostic. Added fields on existing types must
be advisory; new semantics requiring old kernels to stop use a new decisive type.

Build reductions retain reader-relative unknown and decisive counts, unsupported
types and producer versions. Unknown facts advance raw cursors, including when
they trail the last known fact. Unknown decisive facts defer claims, phase
routing, integration and merge/publication decisions for that build only;
read-only status/context/dashboard reads retain the lifecycle status. The
kernel or dispatcher records advisory `build.compatibility-deferred` with the
decisive boundary, types, versions and diagnostic, deduplicated per boundary.
Default `ab watch` attention includes it. An unsettled dispatcher-written
`execution.drain-authorized` in the build's own log suppresses that attention
only for the matching execution instance and predecessor runtime during an
accepted draining handoff. The decisive-fact fence and exit-for-relaunch remain.
`execution.ended` or matching `execution.drain-settled` settles authorization;
a later unrelated execution never inherits it. Diagnostics request a build that
understands the unsupported types and name the writer releases, even when
writer and reader share a release string. Upgrading clears deferral through
local replay without answering an escalation. Repository unknown counts do
not invent per-build blockers.

Reducer versions are derived from a frozen base, append-only revisions, and the
versions of a reducer's constituents, so independent revisions sum and versions
only increase. Event-derived caches require both the exact reducer version and a deterministic
read-catalog identity, including build/repository type classifications and a
read-decoder revision. Named and generic checkpoints use catalog-specific keys;
legacy/foreign-catalog snapshots are misses and are preserved. Unrecognized
reducer versions replay without repairing their cache. No lower-version write
replaces a higher-version row, even at a later cursor. Corrupt caches of the
reader's own version may be conditionally repaired. Hosted named answers are canonical: the client accepts any finished value its own shape
can represent, regardless of reducer version or catalog identity. A reducer
version is the server's cache identity, not a compatibility gate. The client
drops object properties its shape does not know, so additive server changes
reach older readers. Invalid envelopes and values the client cannot represent
(a missing field, an unknown variant) fail with a typed incompatibility error
naming the reducer, client/server versions and upgrade advice. The error is
terminal for every reader: `ab watch` and `ab wait` exit 1 at once instead of
retrying, and never reconstruct the value from history. Clients send
`x-autobuild-reducer-value-projection: 1`. The service retains frozen contracts for
every supported published client, including clients with projection capability.
It adapts canonical answers to the released finished shape and reducer version.
An optional `lastEvent` the release cannot represent is omitted, also in nested
build state, when its type is unknown to the release or when it is a well-formed
event under the server's catalog whose payload carries values the release
predates; a malformed display event leaves the answer unchanged. Cursor,
progress, and compatibility facts remain canonical. The required `seenTypes` set
retains the event types known to that released reader. A declared
released-value policy rewrites a widened literal to an older equivalent, or omits
it when the field is optional, only where released readers then behave the same.
A value that drives released decisions, such as an escalation's policy cause, and
other unrepresentable required values remain typed incompatibilities. Every divergence from a supported contract is declared in that
policy, and populated values covering every union variant are tested against
every supported contract. A request may
identify its generated finished-value catalog in `x-autobuild-catalog-identity`;
a recorded published identity selects its frozen contract. An unrecognized catalog
identity with projection capability retains the canonical answer, including source
catalogs whose package version still names an older release. Release preparation
records the header identity sent by each published client. Remote clients never
reconstruct named answers from event logs. Catalog identity travels in response
header `x-autobuild-catalog-identity`; strict JSON bodies remain exactly
`{version, cursor, value}`. Missing/malformed headers do not reject an answer.
Repository digest batches and open-build listings are also canonical, with no
client discovery or per-build fallback.
A service omits identity for a backend without one. This guarantee excludes
readers predating this contract and does not widen the supported client window.


A nonterminal integration with `node.opened` derives `collecting` (below paused
and blocked in precedence); it requires no attached runner. Empty/holding changes
comes from `node.compared`, independently of admission openness. Integration
identity and target are immutable claim-time facts in `build.created`;
historical absence means work/root. The resolved `baseBranch` stays frozen.

`node.opening {branch, parent, sha}` is the dispatcher's durable mutation intent.
`node.opened {sha}` acknowledges creation or adoption without resetting advanced
history. `node.compared {parentSha, headSha, ahead}` retains a changed observation;
only positive ahead counts permit creating a PR. `pr.opened {pr}` records its
identity without a fabricated finalize completion. All four facts are
dispatcher-authored. Existing merged/closed PR, abort and completion facts close admission.

Node transaction state reduces `node.writer-reserved`, `node.item-prepared`,
`node.item-conflicted`, `node.item-regenerated`, `node.item-replayed`, `node.publish-intended`,
`node.rewritten`, `node.writer-settled`, and `node.inventory` (§13.1 integration
restacking). The decisive kernel or dispatcher `node.history-retained {operation:
restack | landing | integration-landing | verify, id, base, store, target,
unretained}` records node write history kept outside forge archive refs (§15.7).
Durable `node.restack-requested` facts retain operator/presence demand,
including destination, sampled parent, dependent ticket and required identities.
Reservations freeze covered request ids; confirmed settlement acknowledges only
that coverage, and `node.restack-satisfied` records coverage or destination change.
`node.restack-availability-observed` retains a versioned semantic fingerprint, sampled
branches/heads/base and available request IDs; it is an optimization fact, never
positive presence proof.
`target.distance` records advisory leaf distance with immutable destination and
build tips; null count means unknown (a known count requires a head).
`node.parent-distance` records immutable base/parent/branch and count (null when unknown).
It retains the previous contribution boundary, latest parent
observation, complete replay prefix, active source item and merge proofs.
`integration.observed` optionally carries display-only `children` entries
(source/id, optional title and contribution build identity). Open-child and
contribution arrays remain the membership authorities; resolved tickets without
contributions do not become merged children. Dashboards list open children first
with current live phase or `queued`, then contributions as `merged`. They show
expected verification steps with exact current-cycle/head/parent outcomes and
merge mode/rule/consent instructions. Optional `files` on `node.item-conflicted`
and conflicted `restack.replayed` records unmerged paths at replay. Legacy events
remain readable with explicit unavailable-title/file fallbacks; display metadata
never authorizes collection or merge.
A rewrite receipt alone never promotes the boundary; only completed settlement
does. CLI status exposes pending/active work, reachable build identities and
node-owned foreign changes. A node's lifecycle status stays `collecting` while
its narrow reconcile runner is attached, and its row shows `RUNNING` (§14
"Status words"); it does not acquire a leaf pipeline.

**Declined attempts.** `implement.declined` completes the implement phase
and sets `declined {round, reason, seq}`. The engine decides
`wait/declined` immediately after its aborted and done checks, ahead of
pending operator commands, so nothing past implement is ever decided. The
dispatcher's settlement completes the build, and `done` then wins.

**Optimization digest.** Build state embeds `optimization`, a bounded digest of
an optimization node's own log, absent until the first
`optimization.objective-accepted` (§13.1.1). It holds:

- the latest acceptance with its time; `openedAt`, the first acceptance's
  time; `clock`, the active-hours clock (§13.1.1 "Active hours"): `activeMs`,
  the union of activity before its `watermark`; `recordedAt`, when the node
  recorded its latest batch; `spans`, the closed active spans since, sorted
  and disjoint; `open`, the running executions, the node's
  own under `''` and each attempt's under its build slug; `builds`, the tracked
  attempt builds with the execution facts accounted of each; and, once
  stopped, `stoppedAt` and `settled`; the effective `objective`, which is the
  latest accepted objective with every later quick revision applied in order;
  `revision`; `revisedFields`, the fields quick-revised since the latest
  acceptance; and `rulerRevision`;
- `starting {value, spread, head}` from `optimization.baseline-measured` under
  the current ruler. A panel's starting value is 0.5 by definition and its
  spread comes from the baseline fact;
- `current`: for a command, the candidate value of the latest `accepted`
  settlement under the current ruler, else the starting value; for a panel, the
  latest `optimization.progress-measured` win rate under the current ruler and
  against the current starting head,
  else 0.5. `best` is the best value in the objective's direction under the
  current ruler;
- `progressQueue`, a panel node's landed heads (`attempt.settled.head` of
  `accepted` settlements) without a `progress-measured` under the current
  ruler, oldest first, absent when empty. A new ruler clears it. It is
  bounded: the landing gate holds the node's next child while it is non-empty,
  so it holds at most one head under kernel control;
- `attempts {filed, accepted, rejected, unmeasured}`, where `filed` counts
  proposed tickets, `rejected` counts `no-improvement`, `declined`, `stopped`
  and `aborted` settlements, and `unmeasured` counts `merged-unmeasured` ones;
  `inFlight`, the proposed attempts not yet settled as `{proposal, ticket,
  unmeasuredMerge?}`, whose length is the running count, with
  `unmeasuredMerge {build, sha?, reason, measuredCandidate?, at}` folded from
  `attempt.merged-unmeasured`; `plateau`, the
  consecutive `no-improvement` or `declined` settlements since the last
  `accepted` (`stopped` and `aborted` leave it unchanged); `emptyProposals`,
  consecutive proposals with no attempts; `rejections`, the settled attempts
  other than `accepted` and `merged-unmeasured` whose ticket has not moved to
  the rejected role, as `{proposal, ticket, build?, outcome, branch?,
  branchCleanupError?}`, added only for an attempt that was in flight and
  removed by `attempt.ticket-rejected` (`branch` is the settlement's cleanup
  obligation, cleared by `attempt.branch-deleted`, and `branchCleanupError` the
  latest `attempt.branch-cleanup-failed`); `stopped {cause, mode, at}` from the
  first `optimization.stopped`; and `stoppedTickets`, the tickets of
  attempts settled `stopped`, which the dispatch claim gate refuses. Only
  attempts in flight at the stop settle `stopped`, so it is bounded by the
  concurrency.
- `requests`, the count of `optimization.proposal-requested` facts and the
  `propose` phase's round counter, and `proposal {id, head, room, requestedAt,
  round, deposited?: {artifact, ids, at}}`, the open request. A request opens
  it, `propose.completed` for that request sets `deposited`, and the matching
  `optimization.attempts-proposed` closes it; `optimization.proposal-withdrawn`
  closes it only while it is undeposited. At most one request is open.

Pure selectors over the digest take the current time. Active hours at `now`
are `activeMs` plus the length of the union of `spans` and the open intervals,
each running to `now`, everything clipped at `stoppedAt`. Stop eligibility is computed per cause: threshold when `current` has
reached `target.threshold` in the objective's direction (a panel compares its
recorded progress, the head's win rate against the starting head, which it
maximizes); plateau when `plateau` ≥ `stop.plateau.attempts`;
budget when `filed` ≥ `maxAttempts` or active hours ≥ `maxHours`. Admission
reports whether the node stopped, the attempts the budget still allows (none
without `maxAttempts`), and the concurrency slots held neither by an in-flight
attempt nor by a pending rejection. A tracker that keeps refusing the move
therefore stalls proposals rather than accumulating pending rejections, and
`inFlight` plus `rejections` never exceeds the concurrency through new
proposals.
The stop cause is the first eligible of threshold, plateau and budget, and none
once stopped. A proposer is admissible only when the node has not stopped, no
cause is eligible, the budget allows another attempt and a slot is free. An
optimization node's completion blocker is `not stopped`, or the attempts still
in flight; node completeness requires it to be clear.
Attempt identity (§13.1.1) is a lookup in `inFlight` by normalized ticket ref;
settled attempts are in the ledger.

**Attempt measurement.** A leaf's build state embeds `attemptMeasurement`,
bounded to the latest `attempt.measurement-requested` (`request`), the latest
`attempt.sampled` (`sampled`), the latest `attempt.measured` (`measured
{request}`), `refused`, the request whose samples a `measurement-failed`
raise refused after sampling, and `observedHead`, the sha of the latest
`target.moved` after the latest request (a new request clears it). Pure
selectors read it alone: `pendingMeasurementRequest` is the latest request
that is neither sampled nor measured on a nonterminal leaf and whose baseline
is still `observedHead` when one is recorded, the runner's work; `sampledMeasurement` is the
latest request's samples when neither measured nor refused, the dispatcher's
work. `baselineMeasurementDue` reads the node digest: opened, no `starting`,
not stopped, not terminal, paused or blocked, and no pending command.
`progressMeasurementDue` is the first `progressQueue` head of an opened panel
node with a `starting` value, under the same conditions except that a stop
does not withhold it. `nodeMeasurementDue` is either; slot requests, capacity,
cascade admission, workspace release and the runner read it. Engine, capacity
and the dispatcher's decision read only these reduced values, so an idle tick reads no event rows; deciding one sampled
request costs one reduced read of its node, once.
The proposer selectors also read the digest. `proposerRoom` is the smaller of
the free concurrency slots and the attempts the budget still allows, and 0
once the attempts or hours budget is spent. `proposerAdmissible` holds for an
opened, nonterminal optimization node that has not stopped, has a starting
measurement, has no open request, has fewer than two consecutive empty
proposals and has positive room, and that no non-optimization blocker holds
(paused, blocked, pending commands, compatibility deferral, active or
conflicted node restack, landing intent, merged or closed PR).
`proposalEligible` re-checks an open request against current state: not
stopped, active-hours budget not spent, attempt room and a free concurrency slot
remaining, and the request's room no larger than the current room.
`proposalWithdrawalDue` names the reason (`stopped`, `budget` or
`concurrency`) an undeposited request fails it. `exhaustedStopDue` holds when
`emptyProposals` ≥ 2 and the node has not stopped.

**Judge panel.** A build that runs a judge panel embeds `panel`, bounded to its
latest run: the `panel.started` payload and, per judge, every started session
with its order, runtime, optional stream and substitution link, every ending
outcome, the first `panel.preferred` and the
`panel.judged`. Events for any other panel id are ignored, so the value is
bounded by 20 judges. Pure selectors over it give the pending judges (no
preference), the sessions awaiting reclaim, the saved preferences to complete
and each judge's counted failures (excluding sessions named by a later
start's substitution). Dashboard facts retain judge session attribution and
evidence without the blinded order, and expose it through session rows. The `buildDelegation` service value
(version 2) folds `panel.judge-started` and `panel.judge-ended` into its
session lifecycle beside `session.started` and `session.ended`, and records
which judge sessions preferred, so a judge preference write is decided with
one reduced read per conditional-append attempt, at the same cost at any log
length.

**Deltas, revisions and the ruler.** A positive `delta` is an improvement in
the objective's direction: `baseline − candidate` when minimizing,
`candidate − baseline` when maximizing, and `winRate − 0.5` for a panel.
`revision` is one monotonic objective revision across
`optimization.objective-accepted` and `optimization.objective-revised`: the
first acceptance is 1 and each later accepted or revised fact increments it.
Measurement facts carry the revision they ran under. The first acceptance
starts a ruler, and so does any later acceptance whose `metric` differs from the
previous accepted objective, or whose `purpose` differs when the metric is a
panel. Quick revisions never change the ruler. A measurement or settlement
whose revision is below `rulerRevision` is history: it stays in the log and the
ledger but never feeds `starting`, `current` or `best`.

**Attempt ledger.** A separate registered build-scoped value folds the node's
log into one entry per `attempt.settled`: `{seq, proposal, ticket, build?,
title, strategy, outcome, mergedSha?, policy?, delta?, baseline?, candidate?,
note?, nearMiss?}`; a `merged-unmeasured` entry carries no measurement.
`optimization.attempts-proposed` supplies the pending title and strategy by
proposal, dropped once the attempt settles, and the objective facts supply the
ε in effect. A near miss is a `no-improvement` settlement with
0 < `delta` < ε; a relative ε is ε × |baseline|.

**Landing measurement.** Build state embeds `landingMeasurement` for a child
of an optimization node, absent until its first request: the latest
`attempt.measurement-requested`, the `attempt.measured` answering it (a result
for an older request is history), and `overtakes`, the requests whose baseline
differed from the previous request's.

**Pending rejections in the build digest.** The repository build digest folds
`attempt.settled` and `attempt.ticket-rejected` into `rejectionsPending`, set
while a node has a pending rejection (`accepted` and `merged-unmeasured`
settlements add none). Like a pending attachment reclaim, it is a
post-terminal duty: a completed node with pending rejections stays in the
janitor's work set until the moves commit, and a settlement recorded on an
already completed node re-arms it through the node's incrementally advanced
digest, with no repository scan.

**Pending merged release in the build digest.** The digest also folds
`workspace.provisioned`, `workspace.cleanup-required` and `workspace.released`
into `releasePending`, set while a completed build whose PR merged still has
an open workspace. Like a pending attachment reclaim, it is a post-terminal
duty: the build stays in the janitor's work set until its release lands
(§15.7), and the flag clears through the build's incrementally advanced
digest, with no repository scan.

**Optimization read cost.** The digest's size does not grow with settled
attempts: admission caps `inFlight` plus `rejections` at the objective's concurrency, and
settled attempts leave only counters. The dispatcher, the dashboards, status
and watch read it from the build state they already reduce, so the stop and
admission inputs and the objective row cost the same at 10 and 10,000
attempts and read zero event rows while nothing changes. The ledger grows with settled attempts, which `maxAttempts` bounds,
and is read only on an explicit history request; it advances from new node rows
only. Neither value ever reads an attempt's log, because `attempt.settled`
carries the measured delta. The read-budget harness in
`packages/core/src/testing/` proves both bounds.

`status ∈ queued | running | collecting | paused | blocked | done | aborted`, plus
`{phase, round, openEscalations[], reviewRoundCeilings?, pr?, autoMerge,
lastEvent}`. `blocked` ≡ an open escalation: an `escalation.raised` (or the
escalation a `phase.deferral-escalated` or `wait.entered` opens) without a
matching `escalation.answered`, matched by id; a ticket wait's escalation also
closes on `wait.ended` and on a `wait-unresolvable` raise. The first
`build.aborted` closes every escalation open then, without an
`escalation.answered` and without entering `answeredEscalations`; one raised
after it stays open. `waitRequest` and
`wait` project the latest ticket-wait request and entered wait (§11 "Ticket
waits"); `wait.ended?: {cause: operator | automatic | unresolvable, seq,
message}` is the wait's first end. `reviewRoundCeilings` projects valid
review-limit answers independently for the plan and code loops after the latest
`spec.revised`; status and dashboard surfaces expose any projected values.
`paused` ≡ a `build.paused` without a later `build.resumed`, and takes
reducer precedence over blocked. Auto-merge state tracks the latest human
*desired* value separately from the latest *applied* fact, settled only when
both match — a stale acknowledgement can never erase newer intent.

Queued state additionally retains ordered `dispatch.failed` diagnostics and an
outstanding `build.discard-requested` fact. `build.completed {outcome:
"discarded"}` settles that intent without changing the status vocabulary.
Runner state retains ordered `runner.setup-failed {command,attempt,exitStatus,
output}` facts and projects the latest one until a later `runner.attached`
proves successful setup recovery. A legacy `session.started` with no ending
continues to project as open. On takeover, the recovering runner explicitly
retains the eligible current native session and reclaims unrelated open
brackets at its captured resume boundary before `runner.attached`. Without a
usable native candidate, only a subsequently started fresh session can be open.

Every projection — operator UI, CLI status, dispatcher decisions — is a
reduction of the logs. `ab builds` and `ab build status` additionally present
the reduced last event as durable progress beside mutable heartbeat and lease
health. On those diagnostic CLI surfaces, a nonterminal build with a live lease
whose heartbeat is at least one hour newer than its last event is
presentation-marked `diverged`; terminal, no-lease, and expired-lease builds
are never marked. Progress age and that marker never feed a reducer or engine
decision. Caches serving those liveness-aware consumers may key a reduction by
last event sequence, but record-only heartbeat renewal must still refresh their
presentation inputs. No decision ever consults a snapshot in place of the
append-only log. Separate reducers
derive dispatcher settings and harvest state from the repository journal; each
ignores the other's facts.

#### Build timeline: segments and steps

`buildTimeline` is a registered build-scope value: the build's **segments** of
phase and wait time, for Gantt rows and the `stepDurations` rollup (§7.7).
Phase segments pair the same start and terminal events the dashboard's phase
intervals pair.

| Category | Opens | Closes |
|---|---|---|
| `plan`, `plan-review`, `implement`, `code-review` | `*.started` | `plan.completed`, `*.verdict`, `implement.completed` |
| `verify:<step>` | `verify.started` | `verify.completed`, `verify.cancelled` |
| `finalize`, `reconcile` | `*.started` | `*.completed` |
| `queued` | `build.created` | first `execution.started`; never reopens |
| `escalated` | first `escalation.raised` while none is open | the `escalation.answered` that leaves no raised escalation unanswered |
| `paused` | `build.paused` | `build.resumed` |
| `ticket-wait` | `wait.entered` | `wait.ended`, or `escalation.answered` for the wait's escalation |
| `awaiting-merge` | `pr.opened` or `finalize.completed`, whichever first | `pr.merged`, `pr.closed`, `build.completed`, `build.aborted` |

- A phase start while that category is open replaces the open start; the
  replaced attempt leaves no segment. A wait opening while its category is open
  is ignored, so waits never lose time.
- Each segment carries `category`, `start`, `end` (absent while open),
  `durationMs`, the `opened` and `closed` events (`{type, seq}`), `round` or
  `attempt` from the opening payload, `state` (`open`, `closed` or
  `abandoned`) and, when merged, `merged`.
- At `build.completed` or `build.aborted`, every other open segment closes as
  `abandoned` at the terminal event: the row stops growing, and abandoned
  segments contribute nothing to step durations.
- The value also carries the build's `kind` (`work` or `node`), its `outcome`
  (the latest `build.completed` outcome, cleared by `build.reopened`) and
  `createdAt`. Segments are ordered by opening seq.
- **Cap.** At most 200 closed segments. Past it, the earliest segment that has
  a later segment of the same category and state absorbs that segment: it keeps
  its own start, takes the later end and close, adds the durations and counts
  the merged occurrences. The list is bounded by max(200, distinct
  category-state pairs), so a retry loop cannot grow it without limit.

A **step** is a category; durations are per step. Waits are steps too and may
overlap phases: an escalation raised during implement counts in both.
Uncovered time between segments is idle and is not a segment.

#### Build roster entry

`buildRosterEntry` is a registered build-scope value for the `buildRoster`
rollup (§7.7): the build's `kind` (from `build.created`, default `work`), its
`createdAt` (the first event's timestamp) and, once terminal, `finished:
{outcome, completedAt}`. It applies the build reducer's terminal rule, so
`finished` is present exactly when the build's status is `done` or `aborted`.

#### Done escalation entry

`doneEscalationEntry` is a registered build-scope value for the
`doneEscalations` rollup (§7.7): the build's `kind`, its latest terminal fact
(`done` or `aborted`) and its open escalation ids in raise order. It applies the build reducer's open-escalation
rules exactly: raises, deferrals, janitor escalations and entered ticket waits
open; answers, wait ends, janitor recovery, `wait-unresolvable`, verify
supersession and the first abort close. Its ids always equal the build reducer's
`openEscalations`.

### 15.6 Walkthroughs

**Happy path** (elided: `session.started/ended` brackets around every agent
run):

```
build.created → workspace.provisioned{base:{source:remote,sha}} → spec.imported → dispatch.comment-posted → runner.attached
plan.started{r1} → plan.completed{plan@1, verifySteps}
plan-review.started{r1} → plan-review.verdict{approve}
implement.started{r1} → implement.completed{commits, notes@1}
code-review.started{r1} → code-review.verdict{approve}
verify.started{types} → verify.completed{outcome:pass} → …unit
verify.started{acceptance} → pr-attachment.designated{artifact,filename,mediaType} → verify.completed{outcome:pass}
finalize.started → pr-attachment.hosted{designationSeq,asset} → finalize.completed{pr} → finalize.step-completed{release-notes}
(later, janitor:) pr.merged → build.completed{merged} → pr-attachment.reclaimed{hostedSeq} → workspace.released
```

**Interrupted dispatch:** if the log stops after `build.created`, a later
ordinary dispatcher tick provisions the workspace, atomically imports the spec,
posts the ticket notice once, and launches the runner. New claims do not
materialize auto-merge-default attribution as a human request. Merge policy
is recorded at readiness; consent is an explicit merge command. A failed boundary appends `dispatch.failed
{stage,attempt,error}` and stays queued for another tick until its budget is
exhausted. Dispatch failures share a `[policy].maxDispatchAttempts` budget
(default 3) across
create, workspace, spec, comment, and launch stages. Exhaustion raises one
`dispatch-failure-limit` policy escalation naming the latest stage and error,
and parks dispatch until answered. Both bare `ab answer <slug>` retries and
text guidance grant a fresh budget; abort does not. Confirmed runner attachment
clears the streak. Recovery-provider workspace failures belong exclusively to
the infrastructure budget. Exhaustion is repaired from durable facts on restart
before further dispatch work.

A discard request is honored only while the build remains queued; one that races with runner
attachment is inert and cannot tear down live work. A human discard waits out
any unexpired execution lease, then releases a partial workspace and stale
lease, returns the ticket to Ready, and appends `build.completed {outcome:
discarded}` last. No runner is required. A queued build has no open escalation,
so a discard closes none; an escalation its cleanup raises stays open until it
is answered or the janitor recovers.

**A — grouped verification:** a failing member waits at its stage barrier for
all siblings unless a fail-fast member fails. After cancellation and confirmed
whole-execution teardown, a replacement execution records/reuses one complete
`verify.stage-failed` receipt and routes to implement. The receipt orders failed
reports by configuration and lists cancelled members as not run. An answered
verifier escalation reruns only its owner while other members continue; a
cancelled owner's escalation has no remaining blocked or routing effect.

**A — verify failure:** `verify.completed {step: acceptance, outcome: fail,
report}` → kernel routes back into the code loop: `implement.started
{round: 2, feedback: {verify: {step, report}}}` → fix → `code-review` round
2 → approve → verify re-runs **from the first step** (implement changed the
code; cheap checks first), `attempt: 2`. `policy.maxVerifyAttempts` counts distinct failed logical verify cycles since
the latest spec revision; duplicate failure evidence for one attempt counts once.
Passed or skipped target-movement, restack and reconcile cycles consume zero.
Cycle identifiers remain monotonic independently of this budget. The history
pass, pass, pass, fail uses one failure even when the failing cycle is attempt 4.
The third distinct failed cycle at the default limit escalates. Budget
exhausted → `escalation.raised {source: "policy"}`. The budget is build-wide, so
its question lists each counted failed attempt with that attempt's failed steps.
It says a step failed in every counted cycle only when it did; otherwise it names
the latest failed cycle and its steps. The escalation still targets the last failed
`verify:<step>`. Guidance answering that
policy escalation routes to `implement` and outranks the pending report. By
contrast, when the agent verifier itself uses `ab escalate`, guidance answering
it reruns that same step with `verify.started {feedback: {guidance}}`; `ab context`
writes `$AB_CONTEXT_DIR/guidance.json`. The start citation remains pending through repeated
pre-launch recovery. A later `session.started` for that same verifier and
attempt consumes the answer once, so a later failure routes its report to
`implement` without stale guidance. Producer starts use the same exact-phase,
round-matched rule. A bare retry reruns the verifier with no feedback.

**B — review stall:** round 1 `code-review.verdict {revise, [f1]}` → round 2
verdict's finding marks `persists: [f1]` → round 3 again → kernel:
`escalation.raised {source: "stall", refs: [chain]}`; status → `blocked`.
`escalation.answered` uses the resolution vocabulary `guidance`,
`dismiss-finding`, `revise-spec`, `abort`, `retry`, or `accept-target`. Operators produce
`dismiss-finding`, `revise-spec` and `accept-target` through `ab answer`; a `revise-spec` answer
names the exact replacement artifact it authorizes. `accept-target` answers only
a leaf's `policy/target-rewritten` escalation (§7.4): it waives the rejected base
and restacks the build's own commits onto the current target; other answer forms
skip that escalation. Answering a `done` build only acknowledges its open
escalations: guidance or a bare retry records `escalation.answered`, requests no
resume and leaves the build done, and every other answer form is refused.
`guidance` feeds the answer
into the next producer round as authoritative feedback; `dismiss-finding`
marks the chain human-resolved and the next reviewer round is told so. Engine-routed
guidance is latest-only per destination (`plan`, `code`, or one exact agent
verifier): a newer answer durably supersedes every older answer for that
destination before delivery. A guidance-bearing producer or verifier start is
the durable carrier, and only its later matching `session.started` launch
consumes the winner; until then the winner remains eligible across recovery.
After that delivery, no shadowed answer can surface on a later round, while an
answer appended after delivery is a new eligible winner. Destinations remain
independent, and the kernel derives both the winner and its delivery from the
event history so replay and restart preserve the result.

Automatic upgrade repository facts are run- and launcher-lineage-correlated.
`dispatcher.upgrade-detected` is advisory; preparation, yield, acceptance,
terminal release, takeover, drain settlement/deadline, completion and upgrade
failure, `dispatcher.runtime-rolled-back` and `dispatcher.rollback-hold-cleared`
are decisive. Rollback is immediate repository attention naming failed and restored
runtimes. A run-start fact may carry its launcher lineage for effective-hold
projection; historical rollback remains visible after a hold clears or lineage changes.
Start and completion retain runtime/target provenance;
retirement completion is distinct from takeover. Failure is immediate repository
attention. A launcher consumes only its exact lineage/run's pending target and
never an operator-stopped run. See §3.3 for the draining protocol.

Every dispatcher run start is immediately followed by an advisory
`dispatcher.runtime-recorded {run, startedSeq, runtime}` fact. Every successful
runner attach is immediately followed by advisory
`runner.runtime-recorded {instance, attachedSeq, runtime}` before dispatch work
or phases begin. Persistence failure prevents that work. Existing lifecycle
facts remain decisive; older readers skip the advisory companions without
compatibility deferral. Interrupted pairs and historical logs remain readable
with runtime null in JSON and `runtime unrecorded` in human detail.

The runtime is captured once per executing process from its own distribution,
never the consuming repository or dispatcher on behalf of a runner. Capture
happens on first need, no later than the process's first runtime-recorded
companion (the runner's construction or the dispatcher's run start); importing
modules performs no capture. It includes
`version`, `commit` (a Git object id or explicit `unknown`), and
`source: {kind: source | package, location}` with an absolute distribution root
(realpath when available). A source distribution owns its Git top level,
including worktrees; nested package installs cannot inherit a consumer's HEAD.
Packages use valid manifest `gitHead` when available. Missing diagnostic metadata
never prevents startup. Capture survives later checkout movement.

Repository status reports the authoritative lease holder's runtime independently
of the newest invocation. Build detail reports chronological runner attaches;
each phase is attributable to the preceding attach boundary. Companions correlate
by exact start/attach sequence and run/instance, never by proximity or instance
alone. Writer-version stamping and runtime selection are unchanged.

**C — setup failure:** the first attach retains the normal `runner.attached`
fact, then a failed setup appends `runner.setup-failed
{command,attempt,exitStatus,output}` and starts no phase or session. A retry runs
setup under the claimed lease before announcing another attachment. Another
failure appends only a new failure fact; success appends `runner.attached
{resumedFromSeq}` and clears the current error projection. After
`policy.maxSetupAttempts`, the kernel raises one policy escalation targeted at
`setup`; lease sweeps and fresh dispatcher startup leave it parked until an answer
from the operator agent or a human re-arms the setup budget. Its exhaustion guard considers only setup-targeted
policy raises, independently of phase-policy exhaustion. After claiming the lease,
however, a runner honors an engine-selected pause or abort acknowledgement before
setup-failure gating, even while that escalation is open. This control-only path
executes no setup, appends no `runner.attached`, and starts no phase or session.
Resume and all decisions that use the workspace still require successful setup.
Setup is keyed to the base the runner prepared: when a restack, wait-resume
advance or completed reconcile moves the build's verify diff base (a node's
integration cycle parent) inside one runner process, the runner reruns setup
before the next workspace-using decision (a non-reconcile phase, check, verify
stage, finalize step or measurement). Every base move counts as a dependency
change, because the kernel cannot see which files setup reads; agent commits do
not move the base, and a reconcile replay in progress is not prepared. A
post-restack failure follows the same path as an attach failure: it appends
`runner.setup-failed` with the next attempt, counts toward
`policy.maxSetupAttempts`, ends the runner unattached, and only a later
successful setup's `runner.attached {resumedFromSeq}` clears it.
A successful setup is followed by a tracked-dirt check: tracked paths setup
newly modified outside `[[generated]]` raise `policy/dirty-worktree` (§11)
before any phase runs. Dirt present before setup is never blamed on it,
declared generated outputs are left for the phase, and the check is skipped
for a reconcile and while an answered dirty-worktree recovery is pending.
The setup target belongs only to escalation metadata and is not a pipeline `Phase`.

**D — runner loss and sandbox death:** local git-worktrees first attempt the
native continuation described in §9. The following remote-sandbox recovery
retains its fresh-session fallback.

Before releasing or replacing a build workspace, other than completing a merged
build (§15.7), the dispatcher confirms a non-destructive execution fence for the exact workspace and execution generation.
It preserves unpublished branch commits and distinct detached producer candidates
under immutable `refs/autobuild/archive/<build>/<sha>` refs, verifies their exact
readback, and records `workspace.commits-preserved` before cleanup. Where the
forge refuses an archive ref, the head is kept as a BuildStore copy instead
(§15.7) and the receipt is the decisive `workspace.commits-retained`, whose heads
each name either `remoteRef` or `storeBase`; a head kept by neither refuses the
release. Replacement provisioning restores those exact commits before starting
an agent, reading archive refs from the local repository with the local-git forge
and fetching each exact ref from the remote otherwise, and restoring store copies
through a dispatcher-side callback on any host, so a remote guest never holds
store credentials. A runtime from before store-kept heads defers on the decisive
receipt instead of misreading it; one that releases before seeing it preserves
strictly, as it always did, and at worst refuses the release. A preserved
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
down. A workspace
flagged by `workspace.cleanup-required` is never launched into: the dispatcher
releases it and provisions the next generation. Provisioning cut off by a
recorded dispatcher teardown is the exception: the next invocation asks the
provider to verify and finish the same generation (the Vercel provider resumes
after its last completed stage, at the commit it cloned), and if it cannot,
the replacement consumes no infrastructure attempt. A preservation or release
failure is recorded against its build, as an infrastructure failure or janitor
attention, and never stops the dispatcher from advancing other builds.
Fencing is revalidated after restart; a saved receipt alone never authorizes
cleanup of a newer execution. Current recovery notes are linked by the session
manifest's `workspaceRecovery` field. Recovery notes apply to the next session
and repeat hydration within it; empty checkpoints produce no note. Checkpoints survive
repeated replacement until a published reconcile or restack rewrite retires them,
so an old preserved branch cannot overwrite that rewrite. Before the first
branch publication, preservation compares against the recorded workspace base.
A confirmed `snapshot_not_found` response means the sandbox filesystem is gone;
cleanup records loss and deletes its stale name before replacement.

**Remote sandbox death:** log ends at `session.started {session: old}` after
`implement.started {round: 2}`; heartbeat goes stale → dispatcher expires the
lease, records the old execution identity, fences and preserves its committed
work before deleting the exact deterministic sandbox name, and confirms absence
before recording `workspace.released` → it
provisions the next generation from the published build head (or the original
recorded branch-cut SHA), then restores preserved branch and producer refs → `workspace.provisioned
{base: {source: existing, sha}}` → the workspace execution capability starts a
fresh process and records the replacement sandbox/session identity. The
supervising kernel first claims the lease for that execution
instance; the process reads its workspace location from the durable event,
renews the same-holder lease, captures the current resume boundary, and appends
`session.ended {session: old, outcome: reclaimed, reclaimedBy: {instance,
resumedFromSeq}}` before `runner.attached {resumedFromSeq}`. The reducer now
shows no pre-boundary session as open and says implement r2
started-not-completed, so the process re-runs the phase from its start and opens
one fresh session. For a `publication.requested` fact issued before the old
`workspace.released`, the supervisor first compares its exact SHA with the
durable remote branch: a match repairs the missing completion fact before the
replacement starts, covering a lost post-push acknowledgement. Otherwise exact
private refs and replay objects distinguish preserved continuation from genuine
loss. Missing rewrite candidates restart their producing replay under retained
intent; an implementation rerun issues a new publication request. A crash while closing several sessions
merges no attachment;
the next recovery closes only those still open, so repeated takeover converges.
Historical orphan-only logs remain valid and require no repair.

The re-run retains another `implement.started {round: 2}` as evidence of the
execution attempt. Duplicate starts for one logical round or attempt are not
policy units: review budget follows verdict rounds, phase retry budget follows
`phase.failed`, verify budget follows distinct failed cycle identifiers after the spec revision while a crashed step
reuses its attempt, and reconcile no-progress budget follows distinct completed
attempts. Recovery alone therefore consumes none of those budgets. The provider
restores the already-created branch at round 1's pushed head [D3]; the Git
adapter never re-cuts it from a newer base (§7.4). `ab context` rehydrates
scratch from the store into a fresh session. Uncommitted round-2 work is lost by
design (§7.3 — phase boundaries are the resume points).

The dispatcher also applies a fixed, non-configurable limit of three consecutive
executions that complete normally with exit code zero and no durable build
progress. Execution start/end, runner attachment and workspace lifecycle
bookkeeping do not count as progress. Pipeline, session, spec, publication/PR,
observation and acknowledged operator facts reset the streak; infrastructure,
budget and provider failures do not consume the allowance and retain their own
retry limits. Before a fourth actionable launch, the dispatcher raises one
setup-targeted `execution-no-progress` policy escalation naming the count and
the next action it expected the runner to take. Waiting, paused and terminal
builds are left parked, and pending operator commands remain executable.
Answering that escalation with guidance or a bare `ab answer <slug>` retry grants
three fresh executions. The guard is derived from durable facts, including on
supervisor restart, and uses the ordinary watch, dashboard and operator API
attention paths.

Two liveness rules complete the picture. Within one dispatcher process,
build-runner launches are single-flighted by slug through supervised process
liveness — execution completion means the complete environment has been reaped,
but remains only a liveness signal, never a pipeline outcome. Build progress,
config, diagnostics, and outcomes cross the process boundary only through
build-owned Store state. The kernel claims each execution's durable lease before
launch and releases that exact holder only after completion; the child renews it.
Recovered remote execution settlement requires confirmed whole-environment
teardown too: a guest command exit alone is insufficient. A failed or ambiguous
sandbox stop records no `execution.ended`, releases no lease, and permits no
publication or replacement execution; observation retries on a later tick.
The lease remains the cross-process recovery and workspace-teardown gate (the
in-memory guard is deliberately not durable: a dead process's memory disappears
with it). Ordinary dispatcher shutdown gracefully signals each local runner leader and
waits for it to finish suspension and exit. It then reaps remaining descendants
with bounded TERM-then-KILL process-group cleanup. The frontend waits for kernel
teardown without a wall-clock force-kill deadline.
Before every build-child terminal path exits — natural success or failure,
SIGINT/SIGTERM, or immutable-parent watchdog death — it launches one detached
group reaper while the leader still pins the group's identity. That owner
applies the same bounded TERM-then-KILL policy and survives abrupt dispatcher
death. The live local supervisor independently awaits full-group teardown before
publishing execution completion and releasing the lease; lease expiry remains
the durable recovery fallback when the dispatcher dies. A new `ab dispatch`
process attempts
every actionable build on its first tick rather than waiting for the sweep;
lease claiming stays the exclusivity gate, so a genuinely live old runner
wins harmlessly.

Sessions open only inside executions, so an execution that ends never leaves
its sessions open. When a build has a recorded execution, none is open, no
live lease is held and sessions remain open, the dispatcher settles every one
of them in place at its next sweep or janitor visit, without launching a
runner. A pause, an open escalation, a pending abort or a terminal status does
not defer this. A done or aborted build, or one with an abort pending, resumes
nothing, so every session it left open is ended `reclaimed`; the janitor does
this before abort cleanup, and the dispatcher that records a terminal build's
`execution.ended` first ends the sessions that execution left open, so a
crash between the two leaves the execution open and the build visited. On any
other build, an unfinished occurrence that carries a native handle — the one the
engine runs next, or, while a hold keeps the engine waiting, one with no
durable terminal (an outcome, its own escalation or wait, a failure, or a
completed phase) — is `session.suspended` with cause `shutdown`, a placeholder
transcript and the ended `execution {instance, outcome}`; the next runner
resumes it natively as a runner loss, or records the ordinary fallback where
native resume is unavailable. Every other open session — a step that already
has its outcome, a superseded round or attempt, a session with no handle — is
ended `reclaimed`.
Each write is conditional on the build's cursor, so a runner that attached
meanwhile wins and the next visit decides again. The janitor settles before it
reads landing readiness, so a finished leaf reaches its landing decision in the
same visit. Once settlement closes a remote guest's last session, the host's
publication settlement requests and publishes any summary boundary the guest
never requested.

A running, unblocked, unpaused build with an orphaned open session and no
recorded execution, or whose settlement lost a race, still has pending kernel
cleanup even when the phase engine waits on its PR. With no live lease or
execution, the next admitted sweep attaches a runner through ordinary session
reclamation before summary and landing readiness can proceed. A provider-proved
end reuses the healthy workspace; a proved loss uses fenced replacement. An
unobserved open execution is not proof of death. Intentionally suspended sessions
and idle collecting nodes do not trigger this cleanup. A proved-ended execution
with actionable work or eligible cleanup bypasses absent-lease first-claim grace;
never-attached builds retain grace. Detection and settlement use canonical
reduced facts, with no history replay or new poll. Existing infrastructure
failure attention and retry budgets govern failed recovery.

Verification's current result boundary also advances on `verify.config-captured`
and `verify.config-superseded` (§16.1). These facts do not change reconcile
identity or its policy snapshot; replay gates still refer to the code/reconcile
boundary. Superseded receipts remain historical evidence.

`pipeline.settled { cycle }` is advisory capacity evidence. The dispatcher
appends it once per settlement key (the later of the current verify cycle start
and the latest `finalize.completed`) when the engine decides `wait awaiting-pr`;
no pipeline decision reads it (§12). A leaf counts as finished when its latest
settlement follows the spec restart, or when that restart published its reopen's
spec (§15.5).

`slot.admitted { request?, need? }` is advisory capacity evidence: the
dispatcher appends it when its slot gate admits a build that holds no slot
(§12), with `need` naming a node's admitted runner need; no pipeline decision
reads it. A node whose runner was started before node admissions were recorded
(its log has none naming a need) keeps counting as holding its slot; the
dispatcher records that runner's admission once, so new intake never
overcommits it.

### 15.7 Post-PR lifecycle [D1 — confirmed]

Walking the happy path exposed a gap in the grammar: `finalize` creates the
PR, but *something* must watch it to merge/close, release the workspace, and
emit `build.completed`. Autobuild makes it a deterministic **janitor duty of the
dispatcher** (which already polls on cron): it checks open PRs for its
builds, emits `pr.merged`/`pr.closed`/`pr.conflicted`, releases workspaces,
and completes builds. Destructive discard, abort, and terminal-PR cleanup defer
while an unexpired execution lease exists, so no workspace is released under a
live process tree. After any terminal outcome it also reclaims every
pending hosted PR-attachment copy. Reclamation success and failure are durable
correlated facts; a failed delete remains pending and retries on later ticks,
including after the build is already done. A fixup request for a merged or
closed PR is a *new ticket*, never a reopened build.

**Merged completion.** When the janitor sees a build's PR merged and no
execution is live, it records `pr.merged`, moves the ticket to done and records
`build.completed {outcome: merged}` **before** touching the workspace. The
merged commit is on the target, so it never fences, preserves or resumes a
merged build's workspace. Release then runs the pre-release publication guard
without a guest resume where it can: a pending `publication.requested` whose
commit equals the merged PR's head or landing, or that a host-side forge
ancestry proof places below either, is recorded `publication.lost` without
settlement; any other pending request is settled as every release settles it.
Provider cleanup (reap or release) follows, then `workspace.released {reason:
completion}`. A cleanup the pass cannot finish leaves the build completed with
`releasePending` in its digest (§15.5): later janitor visits retry it, a
deadline deferral charges nothing, and a failure is a janitor episode with its
usual backoff and escalation. Completion never waits on cleanup. Until it is
recorded, a merged leaf runs nothing: the engine decides `wait awaiting-pr`
for it after operator commands, whatever phase work its log still shows, and
the dispatcher never admits it to a slot or launches a runner for it.
Closed-unmerged completion and every other release (abort, pause, blocked,
replacement, discard) keep their preservation.

**Reopening a settled leaf.** An operator who wants changes to a leaf that
finished its pipeline and waits for its merge decision sends it back with
`ab reopen <slug> --feedback <text>`, optionally with `--revise-spec <file>` or
`--revise-spec-from-ticket` (the `builds.reopen` tool carries the same request).
The control appends one human-attributed, decisive `build.reopened
{feedback?, spec?: {artifact, assets?}}` by compare-and-append on a freshly
reduced tail, and refuses, writing nothing, for an integration node, an
optimization attempt, a queued or terminal build, a merged or closed PR, a leaf
that has not settled (still running, conflicted or restacking), a blocked leaf
(answer it with `ab answer`), and a pending abort or discard. A paused leaf may
be reopened; the engine parks the reopen until resume. Feedback is 1–20000
characters after trimming.

Feedback alone re-enters `implement`. The reopen's seq is the code half's
restart boundary (`codeRestartSeq`, the later of it and the spec restart): code
loop rounds and verdicts, `implement.completed`, verify and reconcile records,
configuration captures, wait-resume restacks, `finalize.completed` and finalize
post-steps at or before it no longer count, while the plan stays approved. The
engine therefore runs `implement` at the next round, then code review, the
verify-entry restack, every verify step, finalize and its post-steps, exactly as
a first pass; the review-round count, stall chains and the verify-failure budget
restart, and round and attempt numbers continue monotonically. A spec reopen
deposits a conforming body first (a from-ticket body re-pins its assets, a file
leaves the pins), then the kernel publishes the recorded artifact and assets as
the next `spec.revised` in its `operator` form, which restarts from `plan`
(§6.3). Every publication attempt re-reads, refuses on a pending abort or
discard, an ended PR or a terminal build, and appends only on that tail; until
it lands the engine waits on `awaiting-spec`, and a repeated `ab reopen`
completes the recorded publication without opening its new arguments.

The reopen revokes merge consent and its acknowledgement and clears the landing
decision, deferral and fallback; a hold stays in force. The leaf keeps its open
PR and branch. Its armed native auto-merge stays as applied-state evidence: the
janitor finds the leaf no longer ready and cancels it on its next poll, recording
`landing.native-applied {enabled: false}`; a forge merge that lands first
completes the build as merged and later reopens are refused. The reopened leaf
stays a finished leaf for capacity and asks for a `reopen` slot, admitted ahead
of new ticket claims like other parked work. Re-finalize adopts the open PR by
head, keeping its title and prose, and the new `finalize.completed` is a new
landing candidate that settles and needs fresh consent as usual. `ab context`
writes `$AB_CONTEXT_DIR/reopen.json` (`{seq, user, via?, at, feedback?,
specRev?}`, also the manifest's `reopen` block) for every phase while the
reopen governs the current spec; a later reopen replaces it and a later
escalation spec revision supersedes it. The epilogue grammar is unchanged: a
reopen re-enters the mainline at `implement` or `plan`, and the leaf reaches
merge only through `finalize` again.

**Forge CI on finished leaves.** A clean restack or a change on the base can
leave a finished leaf's own CI red on the forge without the local verify steps
re-running (a clean-restack policy, §16.2, re-runs only opted-in steps). On the same janitor poll of a finished, open leaf PR (no phase or
session running), the dispatcher reads the check runs and commit statuses at the
PR's live head through the optional Forge `inspectHeadChecks` capability
(GitHub: two ETag-conditional REST reads, so an unchanged head costs two 304s).
A failing latest check run (`failure`, `timed_out`) or commit status (`failure`,
`error`) records advisory `pr.checks-failed {pr, head, buildHead, checks, total,
digest}`: `head` is the live PR head, `buildHead` the build's recorded head,
`checks` a 20-entry preview and `digest` the identity of the complete failing
set. It is recorded once per `(head, buildHead, digest)` and is default watch
attention. Advisory `pr.checks-cleared {pr, head, cause}` records that the head
now has no failing checks (`passing`, `pending`) or that the PR moved to another
head (`head-changed`); a head change clears the old record on the proof of the
PR read alone. CI that cannot be read — a missing capability, an authorization,
rate-limit or network failure, a guarded-forge cooldown, or a truncated listing
with no visible failure — is unknown: it records nothing, never claims green,
never raises red, and never becomes a janitor failure. Status surfaces report a
recorded failure only while it still describes the open PR at the build's
recorded head, so a reconcile, restack, merge or close hides it at once.
Autobuild never re-runs forge CI and never re-enters `implement` on red CI; the
operator inspects the PR, re-runs CI on the forge, or reopens the build.

**Merge standard: one change per build, replay at reconcile.**

- **Root-target leaf PR → configured root: squash merge.** One commit per
  leaf build keeps the root linear. Node-target children and nodes merge into
  local-git roots use guarded fast-forwards; GitHub root nodes use guarded PR
  rebase merge with fencing/audit provenance (§13.1), preserving contributions.
- **Conflicted build → refreshed base: restack.** The kernel collapses the
  contribution relative to its effective diff base into one commit with the
  original head's exact tree, then replays that change onto the freshly captured
  `reconcile.started.baseSha`. The result has exactly one parent equal to that
  frozen SHA and one `Autobuild-Build: <slug>` identity trailer, including when
  the resolved change is empty. No reconcile creates a merge commit.

This reverses the original rebase ban [D1, D3]. Replaying many WIP commits caused
repeated conflict loops; replaying one net change resolves the conflict once.
Rewrites used to sever event-recorded SHAs; retained history and durable
rewrite facts keep them. Ordinary per-WIP-commit rebase remains inappropriate.
Existing historical merge reconciliations retain their original replay/display
semantics and supply the promoted contribution base for a later restack. Resumed
builds use current engine routing at newly reached replay and merge boundaries;
there is no claim-version guarantee that in-flight builds finish under the old
merge standard. Execution configuration remains pinned, while merge policy
is live dispatcher configuration. Operators requiring old execution behavior
should drain work before upgrading rather than run mixed-version writers.

Before a leaf branch replacement (automatic restack, reconcile, or remote
publication settlement) the kernel retains every displaced Git tip named by
retained history and rewrite facts, plus both heads and the temporary change.
Leaf retention is best effort, per commit, in this order:

1. **Forge archive ref.** An immutable non-branch ref
   `refs/autobuild/archive/<slug>/<sha>`, fetchable by exact ref and confirmed by
   exact readback. A forge-archived commit writes no store copy.
2. **BuildStore copy.** Where the forge refuses the ref, artifact
   `history-objects-<sha>` holds a thin pack of only the objects `<sha>` reaches
   that the transaction's frozen target base does not, chunked like
   `replay-objects-<sha>`. A commit already an ancestor of that base needs no
   copy and is classified `target`.
3. **Nothing.** Where the copy also fails, the rewrite proceeds. The build
   records one build-scoped `observation.recorded` followup with fixed id
   `history-unretained` naming the unretained commits; later attempts in the
   same build never repeat it.

The decisive `history.retained {operation: restack | reconcile, id, base, store,
target, unretained}` records commits kept as store copies over exclusion base
`base`, kept by the target, or kept nowhere; forge-archived commits stay on the
rewrite fact's `archives`. Older runtimes treat it as an unknown decisive fact
and defer. Retention is never a branch or tag. An immutable ref that already
names a different commit is an `ArchiveConflictError`: never retried, never a
fallback. Classified transient forge failures still retry rather than fall back.

Node writes retain the same way. Node restack retains the frozen expected head,
previous boundary and parent; node landing retains the destination head and the
leaf candidate; integration landing and the node verify head retain the node
head. Each store copy excludes the published head the write builds on, and the
decisive `node.history-retained {operation: restack | landing |
integration-landing | verify, id, base, store, target, unretained}` records the
non-forge outcomes; the `history-unretained` warning is shared with leaf
retention. A node write whose inputs are kept nowhere still proceeds: they stay
reachable from published branches until its guarded update lands. Node recovery
(restack recovery, landing recovery, closed-node settlement and node-conflict
reconcile) restores its reserved inputs before any Git read of them, from the
archive ref, a store copy, or the published branches. An input kept nowhere
before the guarded update landed abandons the reservation
(`node.writer-settled {outcome: abandoned}`), and the next node transaction
reserves again from the published branches.

Workspace commit preservation (§12 D) is the strict exception: its unpublished
commits may exist nowhere else. It tries the forge archive ref, then a
`history-objects-<sha>` store copy excluding the preservation base, and never
classifies a commit as `target` or proceeds unretained. When both fail, release
is refused and cleanup stays pending. Abort cleanup is one exception: it
records `workspace.commits-lost` and releases. Merged completion is the other:
the merged commit is on the target, so it releases without preserving (§15.7). A history copy is identified by its head:
a later retention of the same commit reuses the existing copy and its saved
base. Preservation records that base and, when it is no longer an ancestor of
the current preservation base, retains the base itself the same way, to a
bounded depth; restoration follows that chain.

Readers (restack and reconcile preparation, regenerated-restack adoption,
candidate recovery) restore a missing commit in the same order: the local
repository; the forge archive ref (exact `ls-remote` and exact fetch, where
transient transport failures throw and retry); store copies
(`reconcile-change-<sha>`, `replay-objects-<sha>`, `history-objects-<sha>`);
then a fetch of the published build and target branches. A commit retained
nowhere redoes the work: an unpublished transaction is re-prepared from a fresh
snapshot of the published branch under id `<id>-redo`, and a candidate that
already has a publication request is retired through
`publication.candidate-retired` and replays under its replacement identity.

Remote
archives also publish commits present only on the remote: GitHub uses create-only
Git-reference REST creation when the workspace lacks the commit, retaining guarded Git
pushes for local objects. When an environment refuses a non-branch Git push of an
archive ref (a refusal, not a transient failure), GitHub creates the identical archive
ref through the same create-only REST call and holds it to the same exact readback; this
is a transport for the same ref, never a branch or tag, never overwrites an archive, and
cannot publish a commit that exists only locally, which fails naming both refusals
(a refusal that leaf retention absorbs into its BuildStore copy).
Vercel Sandbox workspaces push archives through the guest Git transport for candidate
recovery, preservation and rewrites; after a refusal the dispatcher makes the same REST
call with host-held credentials, and the guest's exact readback still decides. Exact remote readback confirms publication, then a non-shallow
fetch of only that exact archive ref (without tags, configured refmap expansion or a
depth limit) restores missing commits and their missing ancestry, writes no shallow
boundary, leaves an already-shallow repository's existing boundaries unchanged, and
verifies the commits locally before returning.
Publication requests and loss records alone are not retained Git history: their
unpublished objects may have died with a released sandbox. A separately published
or reviewed tip remains a retention requirement even when an earlier request named
that same SHA.
Restack and reconcile publication reject tracked modifications with the existing
clean-worktree error. Nonignored untracked files do not block publication and
remain unpublished and untouched; each publication that encounters them records
a path-bearing `observation.recorded` followup, deduplicated by operation,
transaction, candidate SHA and exact path list on recovery. The phase-terminal
D5 clean-worktree rule for `ab done` remains unchanged.

The branch replacement uses an explicit expected-old-head guard. A lost lease
fetches the observed contribution and prepares another correlated transaction on
the same occurrence's frozen base, preserving external work; deleted, divergent,
or ambiguous history requires operator resolution. It never changes the target
because upstream advances during contention. Only a later conflict occurrence
captures a new base. Replay occurs detached, leaving the named branch untouched
until publication. Confirmed publication reattaches the matching workspace HEAD
to the build branch so a later verify → implement cycle can publish normally.
Missing third-party forge capabilities refuse actionably.

Every candidate head a build produces records the paths it changes, once per
head, before the write that establishes it: finalize and finalize post-step
pushes, automatic restacks, leaf reconciles, node rewrites and node
integration cycles, on local and remote execution. `head.paths-recorded`
names the producing `source`, the `head`, the `destination` it would land on
and their `mergeBase`. Its paths are every path that differs between the
merge base and the head with rename detection off, so a rename counts its old
and new path and a deletion counts its path. A reconcile-produced head also
carries `resolution`: the paths where the resolved head differs from the
purely mechanical three-way replay of the build's change onto the
destination, conflict markers included. Conflicted files the resolver
settled and any extra edits count; changes that arrived cleanly from the
destination do not. The complete sets live in an atomically deposited
`head-paths` artifact; the event and build state carry only the exact
`total` and a sorted `preview` of at most 100 paths, and build state keeps
the newest four summaries, first per head. A head is "not recorded" until
such a fact names it, which is distinct from "recorded and empty"; heads a
build did not produce and heads that predate the fact read as not recorded.
The dispatcher never derives the fact on a poll; merge-rule path predicates
read it, and a reconcile's `resolution` decides protected consent revocation
(§15.7).

Automatic leaf transactions use `restack.*`, independently of reconcile attempt
numbers. Preparation freezes the trigger, verify-cycle boundary, absorbed target
observation, old base/head, target base, single-change commit, workspace/local
branch tips and canonical message. Publication intent precedes guarded replacement;
`restack.rewritten` retains confirmed forge archive refs (its `archives`; store and
target retention is on `history.retained`) and proven writes even if readback observes a
later writer. Completion requires confirmed publication. Clean transactions start
no agent and do not fabricate `reconcile.completed`. A conflicted replay is adopted
by `reconcile.started {restackId}` without another collapse or target selection,
unless it is regenerated.

**Generated-file regeneration.** `[[generated]]` declares repository paths
(path selectors; the first matching entry owns a file) and the shell command
that rebuilds them. When every conflicted path of an automatic leaf replay is
declared, the runner, before any reconcile attempt, re-establishes the recorded
conflict, takes the target's side of each conflicted file, runs each owning
command once in the build workspace, stages exactly the regenerated paths, and
commits with the change's message and author; cleanly applied edits are
committed unchanged. The command may write only declared paths, and no staged
content may keep conflict markers. Exactly one `restack.regenerated {id, files,
commands, outcome: resolved | failed | skipped, head?, reason?}` records the
decision: `head` only when resolved (retained before the fact), `reason`
otherwise. The engine routes a conflicted replay to `restack` while its fact is
`resolved`, or while declarations exist, no fact is recorded and no reconcile
attempt started; otherwise to `reconcile`. The engine never matches paths. A
resolved replay publishes like a clean one and records head paths with its
resolution; a replacement workspace restores the retained head instead of
regenerating. `failed` and `skipped` commit nothing, leave no command output,
and restore the recorded conflict for reconcile, whose context names the
conflicted generated files with their commands (`generated`) and a failure's
`regeneration.reason`, both read from the recorded fact's `commands`, never
from the checkout's `autobuild.toml`. Repositories that declare nothing are unaffected.
Before a replay, every clean-tree gate classifies uncommitted tracked changes:
when every dirty path is declared, the runner restores them to `HEAD` and
records one deduplicated `followup` observation. The same classification runs
before a completed automatic replay or a frozen intended candidate publishes,
whatever recovery path reached it; when any path is undeclared,
preparation refuses without touching anything and raises
`policy/dirty-worktree` naming those paths (§11). A fresh automatic restack
and a fresh epilogue reconcile check before `restack.prepared` or
`reconcile.started`, so that refusal freezes nothing.
Resolver completion links back to the automatic transaction. Retained commit bytes
and replay object packs recover disposable-workspace objects before publication.
Replay retention (`replay-objects-<sha>`) and leaf history retention (`history-objects-<sha>`) store thin Git packs in bounded binary chunks, with a fixed-size completion manifest written only after every chunk is acknowledged. Digest-keyed chunks make interrupted writes retryable; incomplete uploads are never restored. Recovery validates all chunk sizes and the pack digest before installation, and requires the base objects (restoring node prefixes in order). Existing single-artifact base64 packs remain readable. Retained replay and history artifacts are read only when the requested commit is missing locally, never by idle polling.


`reconcile.prepared` records transaction identity, attempt, branch, old head,
effective old base, target base and temporary single-change SHA before checkout.
Before that fact is appended, the exact temporary commit bytes are deposited as a
SHA-keyed BuildStore artifact. A replacement sandbox restores and verifies the
same object from those bytes, retaining the original transaction and frozen base
without requiring prepare-time remote write credentials. Retained trees and
parents supply the rest of its object graph; trusted publication still retains
the temporary commit, best effort, before replacing the branch.
`reconcile.replayed` records whether replay conflicted. Notes and the resolved
head are deposited with `reconcile.publish-intended` before publication.
`ab done` records a publication request; local kernels wait for the resolver
session to end and remote kernels wait for guest teardown before replacement;
`reconcile.rewritten` records old/new heads, old/new change SHAs, frozen base,
conflict outcome and confirmed forge archive refs (store and target retention is on
`history.retained`) after confirmed publication. A successful CAS
that is overtaken before readback still records its receipt, with `observedHead`
naming the later head (or null for deletion). That observed head informs recovery;
it does not complete reconcile or promote the verification base. Recovery may
consume a durable confirmed write receipt; candidate ancestry alone never proves
an unconfirmed write. New completion is
`{headSha, rewriteId, artifact}`; historical `{mergeCommit, artifact}` remains
valid. Remote requests carry identical transaction inputs and use the provider's
trusted rewrite/archive capability only after execution teardown; the provider
hands each archive to the kernel's `retain` callback over its trusted Git
transport, and the callback owns the fallback. Contention is
recorded durably and uses the existing runner-failure bound, without spending
unchanged-base no-progress budget before completion. Classified transient publication
failures instead use the independent durable publication retry budget described
in Forge failure recovery; publication intent and frozen target remain unchanged.

**Stable merged identity.** A root-target leaf kernel merge remains one squash commit and
preserves the forge's existing message except for normalizing terminal build
identity trailers to exactly one final `Autobuild-Build: <immutable slug>` and,
for a build with issue links on a `closesIssues` forge, the issue keyword
composition described under Forge issue links.
Implementation commits and deposited PR descriptions are unchanged. The janitor
records `pr.merged { sha, buildTrailerPresent? }` from the actual merged message,
including human merges. True and false are successful observations; historical
logs, unsupported inspection, and transient read failures leave evidence absent.
A failed inspection records an actionable observation and never blocks merge
completion. This evidence does not change reduction or display semantics.

A node-target child merge instead fast-forwards its already canonical
single-change commit, preserving exactly one terminal source-build identity.
A child of an optimization node first passes the measurement landing gate
(§13.1.1), and its guarded fast-forward is guarded on the measured baseline.
The guarded destination write is authoritative once confirmed: the durable
merge receipt, carrying the candidate SHA and identity, is recorded only after
exact authoritative readback of the destination shows that candidate, or from
the durable receipt of an accepted write overtaken before readback,
independently of forge PR state. A different observed head is contention and
records no merge; a failed readback records nothing and is retried; recovery of
an interrupted merge uses the same exact readback. PR acknowledgement is
best-effort: observe a provider-reported merge, or comment with the merged SHA
and close a still-open review. Acknowledgement failure never retries or fails
the merge.

GitHub derives the squash headline and body from the PR and the repository's
squash title and message settings, read over REST, and lands with an expected
head guard. Native auto-merge messages are checked against that derivation on
eligible polls even after consent acknowledgement, and repaired through
consent-guarded disable/enable. Landing reads use REST only; GraphQL carries
just the native enable and disable mutations, preceded by one read-only
availability probe per forge instance. A GraphQL refusal that says GraphQL is
unavailable (HTTP 403 from an environment such as Claude Code on the web's
GitHub proxy) is its own condition, distinct from rate limits, transient
failures and permission errors; it suppresses further GraphQL from that
process for 30 minutes and never drives forge cooldown. Repeated polling covers later
head or metadata changes; it cannot make a future push atomic with an already
armed native merge. Merge queues ignore message overrides, so identity-aware
kernel merge defers with `unproven-gate-state` rather than bypassing the queue;
native enable, repair and direct merge check for a queue, quiet polls do not. Human merges remain
observable regardless of trailer evidence.

Ordered `[[merge]]` rules in `autobuild.toml` decide authorization. Each rule
requires `mode = "auto" | "consent"` and may match `into = "root" | "node" |
<node-ticket-id>`, `from = "leaf" | "node"`, an exact, case-sensitive
`label`, and the paths the candidate head changes: `paths` matches when at
least one changed path matches a selector, `within` when every changed path
matches and at least one path changed. Path selectors share the
`[verify.<step>].paths` grammar and case sensitivity, and an invalid selector
is rejected at load naming its rule index. Predicates are ANDed; the first
matching rule wins. Omitted predicates match anything. With no match, leaves
use auto and nodes require consent.
The target is the immutable destination frozen at claim, not a ticket's current
parent. Labels are sampled from a successful source-ticket read at readiness;
unavailable ticket data defers the decision instead of supplying empty labels.

Path predicates read only the candidate head's recorded head path fact: the
reduced summary, plus one read of the complete `head-paths` artifact at
decision time when a reached path rule needs paths beyond the preview. When
evaluation reaches a path rule whose head has no recorded fact, the
dispatcher appends one advisory `landing.deferred {candidate, reason, rule,
policy}` and decides nothing; it never evaluates the head as an empty change.
The deferral holds without further reads or evaluation until the candidate or
the `[[merge]]` rules' identity changes, and `ab build status` explains it. A
recorded empty change matches neither predicate. Protective path rules belong
first, because first match still wins.

A leaf becomes ready after verification and finalize on a current base; a node
must be complete and verified at its exact head and parent. A pending pause or
abort defers readiness; a resume that only cancelled a never-acknowledged pause
does not. `landing.decided`
records that candidate, the sampled labels, resulting mode, and the full matched
rule and index (or explicit default). When the matched rule has a path
predicate it also records the changed paths its selectors matched: the exact
total and the first 20, sorted. Editing configuration cannot change this
recorded decision. A replacement candidate gets a new decision once ready,
evaluated on its own changed paths, and that decision governs: native
auto-merge armed under the old decision is cancelled before a replacement head
is published.
Policy is live dispatcher configuration, outside the pinned execution pipeline.

`ab hold <slug>` durably suppresses merge and revokes previous consent, even
before readiness. `ab hold <slug> --reason <text>` also records why on
`build.hold-requested` (1–2000 characters after trimming; a blank reason is
refused and nothing is written). The reduced hold carries the reason, and
status, merges, builds and both dashboards show it while that hold stands; a
later hold replaces it and merge consent clears it. `ab merge <slug>` requires
readiness, clears hold, and consents to this build/node merge into its frozen
destination. Consent survives head
replacement, clean restacking, verification and re-finalization until another
hold or completion. It is consent to the merge, not approval of an immutable diff.
Consent given under a rule with `paths` or `within` predicates is the exception:
the consent records that rule, and when a reconcile's own edits (its recorded
`resolution`) touch a file those predicates match, the kernel appends
decisive `landing.consent-revoked` naming the consent, rule, matched paths
(sorted, first 20 plus total), and the previous and new heads. It is written
where the leaf reconcile completion or node rewrite records the new head, before
its publication intent, from recorded facts only; no poll derives it. The fact
removes that consent only, so the build returns to the consent queue for its new
head and needs fresh consent. Clean restacks record no resolution and keep
consent, as do reconciles that edit no matched file and consent under rules
without path predicates. Accepted node reparenting and reopening a settled leaf
(above) also revoke consent.
The optional `ab merge <slug> --head <sha>` (operator `head`) refuses with
`head-mismatch`, recording nothing, unless `<sha>` (full or at least seven
characters) is the current candidate head. The consented head is the head of
the recorded decision the consent named; `--head` does not change survival.
Commands and acknowledgements are sequence-correlated; hold acknowledgement
requires confirmed native cancellation, while merge acknowledgement accepts
consent without claiming that merge gates passed. The same actions are available
through the MCP/operator build-control tools. The terminal uses `l` for merge and
`o` for hold on the selected merge. The web offers **Merge** and **Hold** on a merge awaiting consent.

The repository auto-merge default and its fan-out are retired. Historical events
still replay; explicit old per-build commands map to consent/hold until a new
merge command supersedes them, while old default seeds confer no consent.
`ab upgrade` samples the target repository's configured journal and writes leaf
auto for old ON, leaf consent for old OFF (including no fact), and node consent
in either case. Explicit merge arrays remain byte-for-byte unchanged; explicit deprecated landing arrays are renamed to merge without changing policy values or order. Both spellings together are rejected. Missing
configuration or unavailable journals fail with recovery guidance. Fresh init
uses the no-rules fallback.

A classified transient native-enable failure records a candidate-specific
application failure even before the provider's mutation guard. An uncertain
enable after that guard requires confirmed cancellation before publication.
During forge cooldown it stays pending; cancellation makes no further provider
request until recovery. A confirmed cancellation's disabled receipt can retain
retry timing. Retries back off from 30 seconds exponentially to a five-minute
maximum interval, surviving dispatcher restarts, and honor any later repository
reset. A new candidate or merge command resets the application delay; hold wakes
janitor backoff but provider cancellation still honors repository cooldown.
Quiet polls append no attempt facts. Native application receipts and janitor
bookkeeping are not pipeline execution progress.

Native auto-merge is reconciled on every janitor poll against durable desired
merge state using the native state in the existing PR read; an armed, authorized
request on an eligible poll additionally gets the forge's landing-identity
readback. A native write is issued only when observed and desired state,
including that identity, disagree. It is disabled while held, unauthorized, unready, or replacement
publication is pending or just completed; enabling binds to the current head
through the forge's expected-head guard. Every replacement publication confirms
cancellation first, and its first following poll re-reads and reconciles native
state before other build actions. Native receipts bind to exact candidates;
consent does not. A stale enable completing after cancellation is repaired by
poll reconciliation. This is an explicitly bounded failure model: native merge
is used only behind a merge-blocking gate, and checks on a replacement head must
take far longer than one poll interval, allowing cancellation before they pass.
There is no durable native-effect reservation protocol. An undesired forge
merge is classified from the kernel's last durable native application state, without changing provider contracts. A confirmed disabled
state with no enable in flight or indeterminate means a deliberate human forge
merge, which supplies consent. Record whether it overrode a hold: an unheld
human merge needs no operator attention; overriding a hold is informational.
If native auto-merge was armed, or an enable was in flight or indeterminate,
record a possible stale-enable merge as contrary to policy and raise operator
attention. Autobuild never rewrites the target to undo either outcome. Merge
gates and the serialized node-writer publication rules remain authoritative.

**Merge gates are never bypassed.** Merge authorization comes from recorded
policy or explicit consent. For root-target leaves, whenever the base branch has
any real merge-blocking gate, authorization is applied as GitHub-native auto-merge, so the
forge's own checks decide when the PR merges. When GitHub GraphQL is unavailable,
native auto-merge cannot be armed and the root leaf lands by polling instead
(`landing.polling-selected`, once per candidate, decision and command). On a
tick where GitHub reports the PR clear to merge (`clean`, `unstable` or
`has_hooks`, with `mergeable` true) at the verified candidate head, the
dispatcher rechecks consent and calls a guarded squash that re-reads that state
fresh at the exact head, rechecks consent immediately before the merge request,
and sends the head guard. Every other state, including `blocked`, `behind`,
`dirty`, `unknown`, `draft` and any unrecognized value, never merges, so the
gate is never bypassed even by a credential that could; Autobuild never relies
on the forge refusing a premature merge. A quiet polling tick costs one
conditional PR read, no GraphQL, queue or consent read, and appends nothing.
The landing settles once as awaiting a human merge
(`landing.human-merge-required`) when GitHub exposes a merge queue for the base
over REST (a ruleset `merge_queue` rule, or `merge_queue_merge` activity GitHub
reports for the base branch, checked on the candidate's first evaluation and
before every merge) or refuses the guarded squash of a PR it had just reported
clear; the refusal message is recorded and shown. A settled landing makes no
further landing call for that candidate; a human merge on the forge is recorded
like any other. A classic-protection merge queue that GitHub does not expose
over REST and that has no recorded activity cannot be detected: a PR GitHub
keeps reporting blocked there stays polling and never merges. Polling lands
only while a dispatcher runs, so native auto-merge stays primary wherever
GraphQL works. Only when the forge
authoritatively reports no gate may the janitor perform a normal,
head-guarded squash itself — never admin, force, or rebase — and only after
all verification and finalize work is complete. GitHub's exact documented
account-plan refusal for the branch-rulesets endpoint proves that no ruleset
can exist only when the independent classic-protection probe also
successfully reports no protection. Every near miss, generic authorization
failure, malformed or unknown response, and tooling failure remains unknown
and fails closed. Gate presence is decided by the mechanism actually in
effect: a ruleset probe that proves merge-blocking rules settles presence even
when the classic protection response is incomplete, while an incomplete classic
response with no proven ruleset gate still fails closed with a reason naming
the missing subsection.

Serialized node-target merge has a stricter path: native auto-merge is
cancelled and cancellation confirmed, never enabled. Under the destination
writer reservation, refresh the PR's actual base and head and inspect gates on
that exact frozen destination immediately before mutation. Only proved-ungated
branches permit the guarded fast-forward, regardless of token bypass privileges.
Gated branches defer with `gated-node-destination`; unknown or unreadable policy
defers with `unproven-gate-state`. Both leave the PR open with actionable human
guidance, and every later attempt obtains fresh proof. No native fallback can
participate in node serialization. Human node merge remains observable.

Inability to prove or apply auto-merge is nonfatal pipeline plumbing, not a PR
creation failure: finalize still records the open PR and completes, and consent
stays pending for later janitor polls, which re-examine it. Deferrals divide by
who resolves them. Merge conflicts and not-yet-computed mergeability are
pipeline-owned: a conflict re-enters the pipeline through `pr.conflicted` and
reconcile (below), and uncomputed mergeability resolves on a later poll —
neither records anything, and the reconcile step on the build row is the only
indication. A kernel-authored follow-up is recorded only for a deferral a
person must fix: the first such refusal for that PR and consent command records
one follow-up while the PR is open, and a later `reconcile.completed` or
`finalize.completed` supersedes it — the projection shows nothing until the
gate re-examines consent and records a fresh one. A repository
with native auto-merge disabled is left open for a human; Autobuild never
changes the setting. For root-target leaves, the local-git forge has no external
gate or native setting: authorization produces the same inspected-head guarded
squash candidate,
mergeability is recomputed against the current local base, and the exact
`pr-description` becomes the single-parent squash commit message. Its author and
committer are Git's ordinary resolved repository identity, exactly as for a plain
local commit; commit signing remains disabled. Before offering the candidate,
the adapter resolves both identities through Git. If either is unavailable,
consent remains pending and one reason-bearing follow-up names the missing
`user.name` / `user.email` configuration; later polls retry after the user
configures it. When the base branch is checked out, Git's two-tree
`read-tree -m -u` transition preflights and merges the old-to-squash tree:
tracked/index changes on untouched paths and
untracked non-colliding files survive, while a tracked or untracked overwrite
leaves consent pending and records one path-bearing follow-up instead of failing
the dispatcher. Its durable pending-merge record is written before moving the
base ref. A poll after a crash retries that same old-to-merged transition without
rolling back the ref or overwriting local work in the checkout; the PR remains
open and retryable until checkout repair succeeds. No merge is ever assumed: a build
reaches `merged` only when a later poll observes the merge and any required
checkout synchronization. Without authorization, the local branch and PR record
remain open for inspection with ordinary Git.

**Conflicts re-enter the pipeline via `reconcile`.** When the janitor's
mergeability check fails it emits `pr.conflicted` and re-attaches a
build-runner (the dispatcher itself never runs agents). Immediately before
each attempt, the runner asks the Forge for its current authoritative base
snapshot when supported, otherwise fetching the build's frozen base branch
fresh from `origin`, and records the resolved SHA on `reconcile.started` — known-stale input is never
used (§15.3). The kernel prepares one replay on that frozen base. The agent
resolves it guided by the spec, plan, and implement-notes, with the explicit
charge to regress against neither side; the result is one commit, and because reconciliation
changed code, **`verify:*` starts a fresh cycle**, subject to the captured
post-reconcile policy (default: re-run all applicable steps). A resolution the agent judges
risky — semantic conflicts, spec-relevant choices — escalates rather than
guesses. Reconcile skips `code-review` by default (escalation covers the
judgment cases; policy can force it).

If a leaf spec revision arrives during an unfinished reconcile, the same reconcile attempt resumes under the revised spec on its retained frozen target. Its replay and committed contribution remain owned by reconcile. Confirmed publication must settle before the fresh plan loop opens; prior approvals and verification remain invalidated.

On each repeat conflict, the runner records a fresh authoritative base snapshot
on `reconcile.progress-checked`, tied to that conflict and the most recently
completed attempt. The kernel compares it with that attempt's matching latest
`reconcile.started.baseSha`. A different SHA proves that the reconcile lost a
race against a moving base, so another monotonic attempt runs regardless of the
configured limit. An equal SHA consumes `policy.maxReconcileAttempts`; reaching
the limit escalates because reconciliation made no progress against an unchanged
base. This no-progress escalation is conflict-scoped, roundless, and identified
by `policyCause = "reconcile-no-progress"`. By contrast, a runner retry
exhaustion or non-retryable failure while obtaining the progress check or
refreshing the base is scoped to the concrete next reconcile round and carries
its own cause. Answering that runner condition re-arms its phase-round failure
budget so the authoritative decision can complete, but it does not acknowledge
no-progress: if the unchanged-base budget is already exhausted, the separate
no-progress escalation is raised before another reconcile session starts.
Answering the matching no-progress escalation continues to authorize one
subsequent reconcile for the same conflict without resetting runner failures
already counted for any reconcile round. An explicitly different cause cannot
acknowledge that guard even when roundless. Cause-less historical roundless
`policy`/`reconcile` raises retain the former no-progress and phase-level
failure-reset interpretations on replay without migration. Routing uses cause
for class identity and reset semantics, `round` for occurrence scope, and never
`question` text.

The classification is reduced from the durable log, with the next attempt's
authoritative `reconcile.started` serving as the observation for historical logs
that predate the progress-check event. A started but incomplete attempt re-runs
at the same number and consumes nothing. Every completed reconcile still starts
a fresh, fully bounded `verify:*` cycle.

The grammar's tail is thus an epilogue loop, outside the mainline:

```
finalize → ( pr.conflicted → reconcile → verify:* )* → merged | closed
```

## 16. Per-repo configuration and installation

Decisions here continue the series: **[D9]** declarative repo config and
**[D11]** vendored editable skills.

### 16.1 `autobuild.toml` [D9]

`[verify].steps` accepts strings and nonempty arrays of strings. Names are unique
within and across stages and retain the configured flat order for selection and
role validation. Each verify table accepts optional boolean `failFast` (absent
means false); finalize remains a serial string list without that option.


One declarative file at the repo root. A running dispatcher owns an accepted
snapshot read from the **main checkout** and refreshes it before each dispatch
tick. Before launch and after each accepted revision, the dispatcher deposits
one composed snapshot into each affected build's artifact namespace: its
build-owned sections come from the build's own branch, and its deployment- and
dispatcher-owned sections from the live snapshot (the three ownership classes
are defined below). The child samples that durable artifact at setup and
pipeline-step boundaries, so a valid change to a deployment-owned section may
affect the next action of an in-flight build but never interrupts an agent turn
or deterministic command already running, and a change to a build-owned section
never retargets an in-flight build at all. Scoped phase CLI processes separately
read the build worktree's branch-owned file. Because the file is repo-versioned,
changes still flow through the pipeline itself: once a build's own branch
carries them, the system can adopt a retuned configuration without restarting
the dispatcher.

A missing or unreadable file and a malformed or routing-invalid candidate are
rejected atomically: the last valid snapshot, resolver, and revision remain in
force, and no action starts under missing, partial, or defaulted configuration.
The dispatcher emits an actionable operator notice without repeating it for the
same failure. Restoring a valid `autobuild.toml` clears the rejection and
ordinary boundary reload resumes.

**Local overrides.** A checkout may carry an uncommitted `.autobuild/local.toml`
beside `autobuild.toml`. Every process that reads configuration from that
checkout, including a checkout-mode dispatcher's startup and every reload,
layers it over the committed file: the raw TOML tables merge key by key (scalars
and arrays replace whole) before schema validation, so defaults and
cross-validation run on the merged input and an invalid local value gets the
committed file's message naming the local file. Every root key carries an
exhaustive local-override classification. Only `capacity`,
`ticketScanIntervalSeconds`, `[upgrade]`, `[hooks]`, `[roles]`, `[accounts]` and
`[operator]` are local; every other key, including the build-owned sections, is
committed-only, and a local file that sets one is a rejected candidate under the
rules above. The dispatcher reads both files as one candidate with the same
hot/restart treatment per field. It records the dotted settings it took from the
local file as `localOverrides` in the metadata of its effective-config artifact,
which `ab repository status` reports. Build-owned sections still come from the
build's own branch, and origin-mode and hosted dispatchers never read a local
file.

**Local dispatcher ownership preference.**

`[operator] dispatcher = "human" | "agent"` is optional with no default and is
local-only: committed input rejects even an empty `[operator]` with advice to use
`.autobuild/local.toml`. Effective configuration and artifacts accept it. Changes
are hot and do not command a dispatcher. `ab operator dispatcher [human|agent]
[--json]` reads or saves only that preference, without a store or event write;
phase authority cannot save it. Saving validates existing and candidate config,
preserves other settings semantically and atomically replaces the local file.

Operator agents check fresh `dispatcherRunning` and never start while it is true
or unknown. With none running they honor repository instructions and the saved
preference, or ask and offer to save it. Human ownership means instructions and
waiting; agent ownership uses `ab dispatch --web --plain --json` under managed
background lifetime and shares the URL. Only a dispatcher this session started
may be stopped, on request, with a clean drain. Another session's process cannot
be adopted, restarted or killed. `ab web` is always permitted as a read-only
surface, including while dispatch runs.

Merge policy is an ordered `[[merge]]` array. Each rule requires
`mode = "auto" | "consent"` and may match `into = "root" | "node" | <node-ticket-id>`,
`from = "leaf" | "node"`, an exact, case-sensitive `label`, and changed-path
predicates `paths` (any changed path matches) and `within` (every changed path
matches, at least one changed) over the candidate head's recorded paths, with
the `[verify.<step>].paths` selector grammar. Predicates
within a rule are ANDed; omitted predicates are wildcards; first match wins.
A reached path rule without recorded paths defers the decision (§15.7).
The destination is the frozen target identity, and labels are sampled when
readiness is recorded. No matching rule, including no rules, means leaf auto /
node consent. Policy is hot dispatcher-owned configuration, not pinned build
execution settings; each ready candidate retains its immutable `landing.decided`
rule snapshot and mode after config edits. Historical `build.auto-merge-requested`
and default-attribution fields remain replay-compatible but are not new controls.

`[hooks.<name>]` declares an observe-only hook with exactly one target, a
`command` or a `url`, plus optional `events` globs with `ab watch --event`
grammar and catalog validation (absent means `ab watch`'s default attention
filter) and `timeoutSeconds` (default 30). A `url` must be `https`, or `http`
only to a loopback host, without credentials or a fragment; it requires
`secretEnv`, the name of a dispatcher environment variable holding the signing
secret, which must be set and nonblank. Bad names, duplicates, missing or doubled
targets, bad URLs, a missing `secretEnv`, an unset or blank secret variable and
globs matching no catalog event are rejected naming the hook, at startup and on
reload; errors name the variable, never its value. The hosted dispatcher rejects
command hooks as a config error and delivers url hooks. The lease-holding
dispatcher feeds each hook an in-process watch feed from durable per-hook
progress (a retention-managed `hook-progress.<name>` repository artifact) and
delivers each record, the exact `ab watch --json` line with its stable `id`.
A command runs once per record with the line on stdin; exit 0 within the timeout
is success. A url receives one `POST` per record whose `application/json` body
is that line without its newline, with headers `Autobuild-Hook` (the hook name),
`Autobuild-Delivery` (the record `id`), `Autobuild-Timestamp` (Unix seconds, per
attempt) and `Autobuild-Signature: v1=<hex HMAC-SHA256 of
"<timestamp>.<body>" keyed by the secret>`; a 2xx response within the timeout is
success, and any other status, a redirect (never followed), a timeout or a
connection error is a failure. The secret never appears in events, status, logs
or errors. Delivery is at-least-once, ordered per hook, one invocation at a
time, outside the dispatch tick; no decision path reads a hook's outcome. A
one-pass dispatch delivers until its first failure and stops in-flight
deliveries at its deadline for redelivery next pass. A new hook name starts when
first loaded; progress survives restarts, hot upgrades and reloads. Failures
retry with increasing delay; five minutes of continuous failure records
`hook.failing` once per episode, the next success `hook.recovered`, and
unretrievable history `hook.skipped` with the skipped ranges. Feeds discover
builds from the `ticket-preparation` announcements in the repository journal and
never list the build population on a pass; idle passes read no event rows. `ab
repository status` lists each hook's last success, backlog and failure; its JSON
also carries the hook's `command` or `url`.


```toml
baseBranch = "main"
capacity = 3                    # slots; a build waiting on a human, another ticket or a merge holds none
ticketScanIntervalSeconds = 60  # positive integer; ready scans, with tick spacing as floor
forge = "github"                # builtin: github | local-git; or a plugin name
plugins = ["./plugins/local.ts", "@acme/autobuild-plugin"]

[upgrade]
automatic = true                # immediate/60-second target checks; false requires manual restart

#[hooks.notify]                 # optional observe-only hook; exactly one of command or url
#command = "./tools/notify.sh"  # one ab watch --json record on stdin per invocation; local dispatchers only
#url = "https://hooks.example.com/autobuild"  # or: one signed JSON POST per record
#secretEnv = "NOTIFY_HOOK_SECRET"             # required with url; names the signing-secret variable
#events = ["escalation.*"]      # optional; default is the watch attention set

#[workspace]                     # optional; default provider = "git-worktree"
#provider = "vercel-sandbox"    # shipped remote provider, or plugin name
#[workspace.config]
#image = "vercel/sandbox/universal:latest"
#vcpus = 4
#timeoutSeconds = 2700
#operationTimeoutMs = 30000       # provider calls, not VM/session lifetime
#recoveryTimeoutMs = 120000      # ceiling: one stopped-sandbox resume plus guest git
#environmentVariables = ["ANTHROPIC_API_KEY"]

#[pr.imageHost]                 # optional public inline rendering for attached images
#provider = "github-release"
#repository = "owner/public-review-assets"
#releaseId = 123456

[commands]                      # deterministic verbs the kernel may run
setup = "bun install"           # at attach, and after a restack moves the base (§15.6-C)
typecheck = "bun run type-check"
test = "bun run test"
publish = "bun run publish"

[[generated]]                   # optional: files a command rebuilds; restack
paths = ["src/schema.json"]     # conflicts only in these are regenerated
command = "bun run gen:schema"  # sh -c from the workspace root

[verify]
steps = ["types", "unit", "acceptance"]
[verify.types]
kind = "check"                  # deterministic: command + pass/fail
command = "typecheck"           # ref into [commands]
[verify.unit]
kind = "check"
command = "test"
[verify.acceptance]
kind = "agent"                  # agent-verify: skill + pass|fail|skip verdict
skill = "verify-acceptance"       # repository-authored agent verifier
paths = ["web/**"]              # optional changed-path applicability

[finalize]
steps = ["publish", "release-notes"] # ordered, failure-tolerant (§5)
[finalize.publish]
kind = "check"
command = "publish"
[finalize.release-notes]
kind = "agent"
skill = "ab-release-notes"

[roles.default]                 # reserved inheritance base, never a phase (§9)
runtime = "claude"

[roles.code-review]             # fields override default independently
runtime = "pi"
model = "moonshotai/kimi-k3"
sessionBudgetSeconds = 7200       # optional role override

[profiles.deep]                 # selected by a ticket labelled "deep" (§9)
label = "deep"
[profiles.deep.roles.implement] # overrides only the fields it names
args = ["--effort", "high"]

[policy]
upgradeDrainSeconds = 900         # local generation drain deadline, hot-reloaded
dispatchLeaseTimeoutSeconds = 60  # repository dispatch lease lifetime without renewal
dispatchLeaseRenewalSeconds = 20  # renewal interval; less than the timeout
sessionBudgetSeconds = 3600       # non-infinite default for build agent sessions
stallRounds = 3
maxVerifyAttempts = 3
maxDispatchAttempts = 3
maxSetupAttempts = 3
maxInfrastructureAttempts = 3
maxReconcileAttempts = 3
maxReviewRounds = 6
harvestThreshold = 5            # observation-count pressure in dispatch
harvestMaxDrift = 3             # merged builds since oldest observation; 0 disables
# maxOpenPrs = 12               # open root PRs that pause normal claims; unset disables
# resumeOpenPrs = 9             # resume at or below; default maxOpenPrs - 1
# excludeHeldOpenPrs = false    # leave held PRs out of the count

[tickets]
source = "file"
readyState = "ready"            # required: the one state a ticket must sit in to dispatch
```

The root scalars must appear before the first table header (TOML otherwise
nests them in that table). `forge` defaults to `"github"` and `plugins` defaults
to `[]`, preserving repositories with no plugin configuration. Every nonblank
`plugins` specifier must be unique by exact string; a repeated entry fails
config validation with the duplicate position, first position, and
remove/deduplicate guidance. `[workspace]` defaults to
`provider = "git-worktree"` and empty config; the strict selector
envelope permits plugin-owned values under `[workspace.config]`; selecting the
Vercel builtin applies its closed image/vCPU/timeout/region/environment-name
schema. Unknown providers fail with the complete available-name list. A
workspace records provider `ref`, absolute execution-environment `path`, and an
optional dispatcher-reachable `localPath`. Vercel runs setup, all agent/check
phases, review/reconciliation, and finalize post-steps in its guest checkout.
Its child uses environment-owned supervision rather than a host-PID watchdog.
Remote publication is a durable request settled by the local supervisor only
after command exit, VM stop, and lease release; credentials are transformed by
the firewall only for an exact fixed push, and Forge/PR calls remain local.
Declarative (TOML), not executable config: the
kernel, dispatcher, CLI, and any future tooling parse it without evaluating
anything; commands are plain shell strings. Parsing is strict — an unknown table or key is an error, so a
typo cannot silently disable a verifier. The full config surface, field
semantics, and validation rules live with the config code and
`docs/configuration.md`. The removed `[dashboardFrames]`, `[project]`,
`[dispatcher]`, `[harvest]`, and `[outer]` tables have no aliases or migration
shims. `[tickets].source` is a nonblank builtin or plugin registration name.
The builtin `linear` and `file` branches retain their exact field restrictions
and defaults; any other name is resolved after plugin loading, receives the
existing ticket table as factory config, and fails with the complete available
name set when unregistered. Plugin-declared `requiredEnv` values are never TOML
fields: secrets stay in the process environment or local `.env`.

`autobuild.toml` sections belong to one of three ownership classes, which
decide where a build's effective configuration is composed from:

| Class | Sections | Source at deposit |
|---|---|---|
| Build-owned (pinned) | `[verify]` and `[verify.<step>]`, `[finalize]` and `[finalize.<step>]`, `[commands]`, `[workspace]` (provider and config, including `provisioning` and `runtimeProvisioning`) | The execution checkout at each verification cycle; launch deposits use the branch head or recorded workspace base until a cycle capture exists. The exact commit is recorded once per deposit in the effective-config artifact metadata — except in checkout mode when the worktree read cannot be attributed to the branch-head commit: because the worktree file has uncommitted edits, because the clean/dirty comparison could not be performed (non-git workspace or a transient git error), or because the branch head never carried the file. The deposit then records the source `worktree-dirty` and no commit, because no commit claims the worktree bytes (the build still runs them). |
| Deployment-owned (live) | `[roles]` (runtime, model, args, alternates, per-role `sessionBudgetSeconds`), `[profiles]` (label-selected role overlays), `[policy]` (budgets, retry bounds, stall and harvest knobs) and `[[generated]]` (restack regeneration declarations) | The dispatcher's live snapshot; an accepted reload delivers these to active builds. |
| Dispatcher-owned | `baseBranch`, `capacity`, `ticketScanIntervalSeconds`, `forge`, `plugins`, `pr`, `tickets`, `orchestrator`, `merge`, `upgrade` | The dispatcher's live snapshot; the build runner never interprets them. |

Dispatcher lease sweeps may reuse parsed effective-config pins in a disposable
128-entry LRU, validated on each lookup by the latest artifact metadata revision.
Artifact-only deposits invalidate reuse independently of build events. Each
sweep recomputes decisions from current reduced facts, live deployment settings,
and the applicable cycle capture. Missing pins retain the existing live-config
fallback; unreadable or invalid pins invalidate reuse and withhold decisions
until a successful read or repair. Launch, resume and merge action boundaries
continue reading fresh full artifacts. Restart and eviction change read volume
only. Adapters without the optional latest-metadata capability retain full
artifact reads; metadata lookup never lists revision history or loads blobs.

A build's pipeline definition is therefore composed from the build's own
branch: in origin mode the dispatcher reads `autobuild.toml` at the build's
recorded base commit (or its branch head once the build has published commits)
through the forging adapter; in checkout mode it reads the workspace's file. The
effective-config artifact records the commit the build-owned sections were
taken from — except in checkout mode when the worktree read cannot be
attributed to the branch-head commit: because the worktree file has uncommitted
edits, because the clean/dirty comparison could not be performed (non-git
workspace or a transient git error), or because the branch head never carried
the file. The artifact then records the source `worktree-dirty` and no commit,
because attributing worktree bytes to a commit that has not been shown to carry
them would be false provenance. A base-branch change to `[verify]`, `[finalize]`, `[commands]`, or
the workspace provisioning after a build's base was cut does not change that
build's verify universe, finalize steps, commands, or provisioning; a build
that receives such a change in its execution checkout picks it up at the next settled verify boundary.
A live reload delivers only deployment-owned sections to active builds, so the
artifact deposited on reload changes only those sections. In-flight
environments are never re-provisioned; a fresh build from the new base is the
path for a changed provisioning definition.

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
restack whose frozen `afterCleanRestack` policy enables any step re-verifies on
the restacked base and head, and a clean wait-resume restack after a verify or
finalize ticket wait re-verifies on the resumed base. Changed config still supersedes while waiting; a
future verification cycle always captures fresh config before running steps.
Old pass/skip receipts cannot satisfy that cycle, and supersession creates no
failure or failure-budget charge. Unchanged config on a descendant head retains
its pin; every new cycle still rereads the checkout. Read, parse and Git evidence
failures block verification as infrastructure failures. Recovery and readiness
read the capture's exact revision, so a concurrent deployment reload cannot
replace its build-owned sections. Historical streams capture before further
verification. Deployment-owned reloads remain live; environments are not
re-provisioned.

Four configurable narrowing mechanisms govern which verify steps run, all
resolving to the ordinary `skipped` outcome so exclusions stay queryable:

- **Post-reconcile policy.** The cycle snapshot resolves repository and step
  `afterReconcile` settings before any plan or path exclusions, including for
  `always` steps. It applies only after a completed reconcile.
- **Clean-restack policy.** A root-targeting leaf's clean awaiting-merge
  restack freezes repository and step `afterCleanRestack` settings in its
  restack intent. When any step is opted in, the cycle it opens skips the
  rest before any plan or path exclusions, including for `always` steps.
- **Plan selection.** An approved plan may declare the complete subset of
  optional verify steps warranted by the spec, in strict front matter
  validated at deposit. The selection paired with the approving review
  verdict is authoritative; `always = true` steps can never be deselected.
  Missing metadata means all configured steps, so historical builds keep
  their behavior. If the approved selection later names any step absent from
  the cycle's pinned configured universe, the entire selection falls back to
  all configured optional steps. The kernel records one observation per cycle
  and plan revision naming the unknown steps. Mandatory steps, paths and
  post-reconcile and clean-restack policies still apply. A valid selection continues to skip
  genuinely omitted optional steps. Strict new-plan validation is unchanged.
- **Path applicability.** A step may declare positive changed-path selectors,
  evaluated by the kernel immediately before the step on every verify cycle,
  diffing `HEAD` against the build's durable base (promoted by a completed
  reconcile, so upstream-merged work is not attributed to the build). No
  match skips without launching anything; a Git failure is infrastructure and
  fails closed, never a synthetic skip.
- **Verify base for checks.** A `check` command runs with `AB_VERIFY_BASE`
  set to that same durable base, or to a node's integration cycle parent, so
  a check can judge the change relative to it; the variable is absent when no
  base exists.


#### Post-reconcile verification policy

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

#### Clean-restack verification policy

Clean-restack re-verification defaults to disabled: omitting
`[verify].afterCleanRestack` means `false`, and omission is preserved in the
captured configuration. An optional boolean `[verify.<step>].afterCleanRestack`
overrides the repository setting in either direction. Opt in per step on
deterministic checks, for example `afterCleanRestack = true` in
`[verify.lint]` and `[verify.types]`; an agent step re-runs only when opted
in. Each target move under a waiting leaf re-runs every opted-in step, so
keep the set to checks that are cheap and catch semantic drift.

The policy applies only to a root-targeting leaf's clean awaiting-merge
restack, including one whose conflicts were all `[[generated]]` files and
were regenerated. A leaf targeting an integration node relies on that node's
own verification before root. When the runner builds the restack intent, it
resolves the ordered policy from the configuration it decided with and, only
if at least one step is enabled, freezes it as `cleanRestackPolicy` in
`restack.publish-intended`. The same value is recorded on `restack.rewritten`
and `restack.completed`, so a crash between intent and completion keeps the
frozen policy. That completion is a verify cycle boundary, not a replay
boundary: no further restack runs. While it is the newest code boundary,
each step the policy disables records `verify.completed` with outcome
`skipped`, `skipCause = "clean-restack-policy"`, and a reason naming the
setting ("skipped by clean-restack policy: verify.afterCleanRestack = false").
Enabled steps follow plan selection and path rules and cite the restacked
base and head. A step absent from the frozen policy runs.

The leaf does not land until the cycle is satisfied. A failure routes through
the ordinary repair loop (implement → code-review → verify-entry restack →
ordinary verification) and counts toward `maxVerifyAttempts`. When every
step passes or is skipped, the build returns to waiting, and landing consent
survives as it does for any clean restack. An omitted or all-false policy
records nothing, so existing event streams and decisions are unchanged. Node
verification and optimization measurement invalidation are unaffected.

### 16.3 Skill installation: vendored, namespaced, editable [D11]

This project ships 14 canonical default skills for the fixed phases, the
optimization node's `propose` phase, the non-phase surfaces (`spec`,
`tickets`, and `guide`), and the outer-loop skills.
Repository setup guidance ships as `guide/references/setup.md`, not as a skill;
each repository authors its own acceptance-check skill. No generic verifier
skill ships. `ab init` installs into a repo:

- **A stack-neutral `autobuild.toml` skeleton**, rendered only when absent. It
  declares no setup command or verify step and inspects no language or package
  manifest. Its explicit `[roles.default].runtime` is only a schema placeholder.
  Existing config is never overwritten, even with `--force`.
- **An agent-driven setup handoff.** Init probes every registered runtime and
  reports each usable/unusable result, then chooses an interactive setup agent
  using the product-fixed `claude`, `codex`, `pi`, `antigravity` preference order. The launcher
  choice does not constrain the pipeline's final roles or models. On an
  interactive terminal, init starts that coding-agent CLI directly in the
  target repository with inherited terminal I/O, no `AB_*` session identity,
  and a short prompt pointing to the installed editable
  `.agents/skills/ab-guide/references/setup.md`. The prompt carries the
  new-config or existing-config preface but does not embed the reference body.
  Its exit status is init's. This direct process creates no build, session,
  transcript, event, or BuildStore record. Without a usable shipped runtime or
  an interactive terminal, installation still succeeds and init prints the
  exact same pointer prompt for the user to run in a coding agent. A missing
  setup reference in an older or partial distribution does not fail init. On
  rerun, the prompt asks the agent to review and improve the preserved existing
  config.
- **Copies** of the 14 default skills into the project skills directory,
  namespaced `ab-*`. Copies, not references — per-repo customization is the
  point: this repo's code-review standards and setup reference live in the
  vendored trees. Harness-specific discovery paths are symlinks to the one
  canonical editable copy. Setup directs the repository to author and configure
  an acceptance-check skill selected from an agent verify step in every repository.
  Wire an existing maintained end-to-end or browser test suite into an ordinary `check` step. If none exists, do not create one during setup. The acceptance check neither substitutes for nor seeds a suite.
- **Model-invocation discipline.** Phase skills are installed
  non-agent-invocable: they are invoked explicitly by the runner or a human,
  never auto-triggered by a model pattern-matching a description — a model
  must not start a pipeline phase by accident. The model-invocable exceptions
  (`ab-spec`, `ab-tickets`, `ab-guide`, `ab-operate`) are exactly the four
  skills that **drive no phase**; membership is decided by that criterion, not taste.

When `.agents/skills` and `.claude/skills` resolve to the same filesystem
entry, that repository-level alias already satisfies harness discovery. Init
and upgrade create no per-skill links through it and do not reinterpret its
live or pristine files as legacy `.claude` copies. A real
`.claude/skills/ab-*` directory that is a distinct filesystem entry remains a
conflict: all other skills are still processed, every such conflict is reported
with move/remove guidance, setup is not launched by init, and the command exits
nonzero.

**Installation identity** is local to the running distribution. `ab --version`
reads its package version, Bun-recorded forge commit when present, and the
independent plugin API version; it needs no repository, config, store, or
network. A source checkout is identified by its `.git` marker. A managed Bun
install has one of two channels, both derived from the owning `package.json`
dependency and `bun.lock` record, never hardcoded. An npm registry install is
identified when the direct dependency is a semver range the installed version
satisfies and the lock resolves that name to the same registry version. A
movable Bun forge install is identified only when the distribution's
`.bun-tag`, its owning direct `github:owner/repository` dependency, and
`bun.lock` record agree; a fork install therefore follows its fork. Unknown or
contradictory provenance is a named refusal, never a guessed install command.

**Upgrades** run only on explicit `ab upgrade`. By default the command resolves
the latest published version on the installation's channel: the registry's
version document for an npm install, or the latest full GitHub Release of the
installation repository for a forge install. If newer, it
uses the matching Bun local or global operation to install the release, then
hands off to a fresh process from the replaced distribution before touching
skills. Thus both defaults and merge logic come from the new version. A local
install updates the owning project's `package.json` dependency and `bun.lock`;
a global install updates Bun's global package-manager state. An already-current
(or locally newer) install proceeds directly to skill merge. A source checkout
is never mutated and still merges installed skills, including when an exact
release was named. For the default latest operation, an indeterminate mechanism
or lookup/install failure warns and also merges installed skills. For an
operator-selected `--version <semver>`, indeterminate mechanism, resolution, or
install failure is fatal and does not merge against the wrong defaults.
`--no-self-update` always selects merge-only
behavior. An exact version may be older than the installed version.

Before installation or project writes, upgrades targeting a hosted store probe
its public health range. An incompatible target produces a directional warning
(service first for a newer target, project upgrade for a stale target) and
continues. A legacy health response has an exact-version contract; different
targets warn that the service needs the compatibility-window release. Failed,
timed-out, or malformed probes warn that connectivity could not be verified
and may fail after upgrade, then continue. Merge-only and replacement-process
handoffs check the distribution actually applied before skill writes.

Upgrade records its successful work in one local commit on the target's current
HEAD by default. The exact ownership boundary is the reported skills' canonical
`.agents` trees, pristine records, and `.claude` discovery paths, plus
`package.json` and `bun.lock` only when this run's successful local Bun update
wrote those files inside the target repository. A global update contributes no
repository path. Additions, modifications, symlinks, and deletions all
participate; a run with no owned Git change creates no commit. The message
identifies `ab upgrade` and lists every skill with an owned byte change together
with its reported outcome. It supplies no authorship or attribution trailers.
Unrelated staged, unstaged, and untracked work is neither committed nor
unstaged.

The baseline is captured before self-update and carried to the replacement
binary. `--no-commit` also survives that handoff and leaves the merge exactly as
written. A replacement child marked as a handoff but missing that pre-update
baseline — as when an older parent launches a newer child without the newer
context — suppresses the entire automatic commit, names the cross-version
compatibility reason, and leaves all upgrade-owned changes uncommitted for the
human. The skill-upgrade results and merge-derived exit status are unchanged.
Any content conflict, Claude discovery conflict, pre-existing dirt in an owned
path, non-Git target, changed HEAD/worktree identity, or in-progress merge,
rebase, or cherry-pick likewise suppresses the whole commit and prints the
reason. If upgrade cannot snapshot the worktree's Git index, it warns and
declines to stage. A staging or commit failure restores that exact pre-attempt
index without touching the merged worktree files, and warns with the original
Git failure.
Commit suppression or failure never changes the merge-derived exit status:
content conflicts remain zero and discovery conflicts remain nonzero. Upgrade
never pushes or rewrites existing history.

Skill handling remains the classic vendoring problem: `ab init` records the
pristine version of each installed skill; upgrade three-way merges (pristine
base × local edits × new default). Two fixed former defaults, `ab-setup` and
`ab-verify-e2e`, additionally have one-time retirement handling when absent
from the incoming distribution. A pristine record is required to prove
Autobuild provenance; without it, a same-named repository-authored skill is
untouched and unreported. Upgrade reports `removed` when the complete live and
pristine trees match byte-for-byte, no configured agent verify or finalize step
names the skill, and no user-owned Claude discovery entry remains; it also
reports `removed` when the canonical live tree is already missing. In the latter
state it clears obsolete provenance and removes only an Autobuild-owned dangling
discovery link. Any customization, config reference, or inability to inspect
config safely preserves the live tree and reports `kept`. When an otherwise
removable canonical tree is shadowed by a user-owned
`.claude/skills/<name>` discovery entry — either a distinct real directory or a
foreign symlink — upgrade reports `kept`, removes only the canonical/pristine
Autobuild-owned trees, preserves the entry byte-for-byte (including a symlink's
link text and target), and includes it in the existing structured
discovery-conflict report and nonzero exit behavior. Every terminal
classification clears obsolete pristine ownership, so a second upgrade neither
recreates a dangling link nor resurrects or re-reports the retirement. All
other installed skills absent from the distribution retain the `unknown`
local-addition classification.

A conflict may be resolved by the optional
tool-free `upgrade` one-shot with a standing bias: **prefer the local
customization**. The agent output is only an untrusted proposal — deterministic
validation verifies skill identity and exact preservation of every already-clean
merge region before anything is written. Each per-file judgment has a fixed
generous deadline of at least ten minutes. While it runs on an interactive
stdout, upgrade redraws a live indicator naming the skill and path, elapsed
time, and Ctrl-C cancellation. Ctrl-C there aborts only that invocation: the
file becomes an ordinary byte-untouched content conflict and upgrade continues.
Outside an active resolution Ctrl-C retains ordinary process termination.
Non-TTY output stays byte-identical and line-oriented. Failed, timed-out,
cancelled, or unavailable judgment leaves both live and pristine byte-untouched
and names the manual merge path. These content conflicts remain exit zero;
discovery conflicts retain their nonzero contract. Local customization survives
upgrades; divergence is visible instead of silent. No other command checks for
or installs releases in the foreground or background.

## 17. Out of scope (explicitly)

- True push `subscribe` (interface reserved; polling implementation).
- Live transcript streaming for writers and readers (the stream primitive —
  SPEC §7.6 — has shipped; agent runners emitting parts and operator UIs
  rendering them remain future work).
- Web UI (seam designed; terminal first).
- Generic workflow DAGs (the grammar is fixed; extension via `verify:*` and
  `finalize:*` only).

## 18. Open threads

1. **[OPEN] Other-ingester detail** — observation harvest is decided (§8.8,
   §12); per-source filter design for scheduled `ingest:*` sources remains
   open.
2. **[OPEN] Retention/archival policy** — the pilot's archival gap, now a store
   config concern rather than a repo problem. Needs a default (e.g. prune
   blobs for merged builds after N months, keep events). Immutable reconcile
   archive refs and `history-objects-<sha>` copies are retained indefinitely; their retention policy is
   part of this open thread.
3. **[OPEN] Global capacity** — per-repo capacity is the top-level `capacity`
   scalar (§16.1); whether a cross-repo global cap is needed, and where it
   lives, is unresolved.
4. **[DECIDED] Hosted, multi-host deployment** — independently deployed
   kernels, build sessions, and operator clients reach the hosted HTTP service
   tier described in §7.2. The tier owns authentication, write-rule and version
   enforcement and will colocate later session-authenticated human routes.
   Artifacts remain content-by-value for now; direct-to-blob references are a
   possible later protocol revision, not a second current deployment path.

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
including the ticket's own issue; GitHub tickets carry no comments, and assignees
are not part of a GitHub revision. Reverting
identical content restores its fingerprint. File checks
re-read immediately before writing, with the existing no-lock race window.
Direct file edits and state-directory moves change revisions. File revisions also
cover structured comments and portable attachments. Legacy file comments change
the body; structured comments preserve it. Separate hosted comments do not change
ticket revisions. Hosted revisions
are monotonic decimal bigint strings, and checks run under the same row lock
and transaction as all requested changes. Hosted reads return a coherent
snapshot of fields, blockers and revision.

### Independent hosted ticket service

`[tickets] url` selects hosted ticket transport independently of BuildStore selection;
without it, tickets use the selected remote build store. Local builds require an
explicit ticket URL. Project registration and ticket policy publication through
`ab connect --tickets URL` work before dispatch. Policy is a durable per-registration
record, outside BuildStore events/artifacts; legacy uploaded configuration remains
a compatibility fallback. Hosted lifecycle defaults are triage/ready/doing/done.
Independent harvest uses revocable, expiring, service-bound ticket grants with
read/create runner authority and read-only child authority. Build state and harvest
journals remain exclusively in the selected BuildStore.

### Ticket source migration

`ab ticket export <dir>` enumerates all states through TicketSource and writes a
portable file tracker atomically to an absent or empty destination.
`ab ticket import <dir>` preflights the entire tracker and target inventory, then
creates or adopts tickets, maps blockers, deduplicates comments by exact body and
restores current attachments. Both run sessionless without forge access. File,
hosted and GitHub sources support import; every built-in source supports export.

TicketCreateOptions includes optional `requestedId`. Unsupported sources reject
it. File keeps safe ids exactly; hosted preserves canonical own-team positive
numbers and advances its counter above every occupied number. Creation-key
adoption precedes collision checks. Known kept-number clashes stop import before
any target mutation. Stable migration identities and atomic mapping files make
interrupted imports resumable without content-based adoption.

A source whose ids cannot be chosen declares `allocatesIds`; GitHub does. Import
then plans no requested ids and runs no target inventory: every ticket is created
without `requestedId`, remapped to the id the source returns, and adopted on
resume by its creation key inside `create`. Optional `readComments(id)` returns
comment history for export and import only, never on a recurring path, so `get`
may stay comment-free. Optional `importProblems` reports every destination
refusal (unrepresentable states, colliding labels, unusable creation keys)
before any write, together with import's own preflight problems. Issue links are
rewritten through the mapping only for an export from GitHub, whose issue
numbers are the exported tickets.

The export manifest records `roles`: each state directory's lifecycle roles under
the exporting configuration. Import lands a role-holding state in the
destination's state for its first role in the order done, rejected, claimed,
ready, backlog, triage, proposal, create, and refuses when the destination
configures no state for that role. `ab ticket import <dir> --states <a,b>`
imports only tickets in the named states. A blocker on an excluded ticket in the
done role is dropped as resolved; any other blocker, target or GitHub issue link
naming an excluded ticket, and any unfinished build whose ticket or target is
excluded, is refused before any write.

File frontmatter additionally supports optional structured `comments` (body,
createdAt, optional author) and `attachments` (kind, name, layout, entries with
file base64 bytes or directory paths). Legacy absent fields retain old behavior;
new creates use structured comments. Native file assets retain historical
revisions in hidden source-local metadata and compose with legacy BuildStore
assets. Build claims and spec re-pins freeze native assets into durable snapshots.

State normalization and the complete operator procedure are documented in
[Ticket migration](docs/ticket-migration.md). The same reference is delivered in
the installed guide. Export keeps each ticket's state and records the configured
roles each state held; import maps role-holding states by role, reuses unique
case-insensitive states for the rest and creates normalized missing ones.


Completed `ab ticket import <dir> [--store <ref>]` records a durable repository
`tickets.migration-recorded` fact after all ticket and asset work succeeds. The
fact carries the stable export identity, source/destination adapter names and
complete actual ID mapping. `ab ticket migration record <dir> [--store <ref>]`
verifies a manifest-backed export used directly as a file source, checking every
ID and creation key, and records the same continuity without importing. Tickets
filed afterward in the exported tracker are allowed; only original manifest IDs
enter that mapping.

Current operations resolve historical ticket references forward through recorded
mappings. Completeness, targeting, admission, ancestry and lifecycle writes
retain their gates. Missing routes, uncovered IDs and inconsistent evidence fail
closed at current-ticket and frozen-membership operation boundaries: an
uncovered live claim fails closed when a candidate ticket's lookup reaches it.
Unrelated uncovered claims and history do not block intake or alias
current-source tickets. History
is never rewritten. Preserve the BuildStore and repository,
quiesce ticket writers during cutover, and resume in-flight builds after recording
and destination validation. See [the migration procedure](docs/ticket-migration.md).


### Tree and consent operator reads

The shared dashboard projection supplies root, node, target, integration build,
merge, restack and consent vocabulary. The terminal groups ready decisions in
one consent queue, retaining build-slug selection for merge/hold controls. Nodes
show stored open children/completeness diagnostics, restack state, current-cycle
verification and merge readiness. Ordinary repositories omit empty tree sections.
The web dashboard consumes shared terminology without introducing a tree surface.

`ab merges [--json] [--store <ref>]` and registry `merges.list` expose the
same deterministic, repository-scoped ready consent/held candidates. A recorded
current decision is required; auto-authorized and consented candidates are absent.
Queue entries and build status show the current candidate head and the head
consent was given at (null without consent), and a current forge CI failure
(`ciFailure`, §15.7) in the shared vocabulary.
Source `ab ticket tree` / `tickets.tree` enumerate all ticket states with listing
diagnostics; effective build targets remain frozen independently of source metadata.

Default watch attention includes `integration.verification-failed`, `integration.landed`,
`landing.consent-revoked`, `pr.checks-failed`, and `optimization.noise-exceeded`.
Conflicted `restack.replayed` and `node.item-conflicted` are routine: reconcile or
generated-file regeneration resolves them, so they stay out of default watch and
wait attention, as they do in `repository.attention`. An unresolvable conflict
reaches the operator only as `escalation.raised` (a reconcile escalation,
exhausted reconcile attempts, or no progress) or `landing.consent-revoked`.
Derived `build.consent-ready` observations
carry target, branch, candidate and the durable readiness entry position in the
existing cursor envelope. Cursor identities retain readiness episodes across
restart; a new candidate or exit/re-entry can wake again. Explicit event globs
remain event-only. Wait adds `consent`, `node-merged`, and `restack-conflicted`;
attention includes consent and node merges but not restack conflicts, which
`restack-conflicted` opts into. Current-state waits return immediately, backlog
replay retains event ordering, including merge before terminal completion.

Consent/hold readiness is signalled exclusively by `build.consent-ready`,
including first discovery in a repository-wide watch. `build.merge-decision`
reports current gate deferrals or unsafe forge outcomes, never a second consent
or hold wake. Readiness observations and queue entries share the effective
target shape `{kind, branch, ticket?, build?}`. Tree display labels are owned
by the shared projection vocabulary and reused by terminal and CLI text.

## Forge failure recovery

Destination heads come only from the authoritative forge branch; dispatcher-host
refs are never a fallback. Failed remote reads retain the accepted observation;
dispatcher-classified rate limits use repository forge degradation and cooldown. Changed
heads require immutable commit ancestry proof against the accepted target and
the destination base already used by replay. Missing capability or failed proof
defers new replay. A non-descendant without kernel lineage records
`target.rewritten` with branch,
previous SHA and observed SHA, and retains the accepted target. Repeated rewrite
pairs are deduplicated. Returning to a safe target clears the wait
(`target.rewrite-cleared` when the accepted tip is unchanged). Upstream
force-pushes are never adopted on top of existing work automatically:

- A leaf with no work of its own (no published head, no PR, no commits beyond
  its base in use) is reprovisioned from the current target by its next runner,
  without operator action: `target.rewrite-reprovision-prepared`, a branch
  reset, then `target.rewrite-recovered` (`reprovisioned`). A runner that dies
  mid-reset completes it forward.
- A leaf with work raises one `policy/target-rewritten` escalation per episode
  (a run of rewrites of the same rejected base), naming that base, the new
  target head and its own commits. `ab answer <slug> --accept-target` waives
  the rejected base (`target.rewrite-recovered`, `accepted`) and restacks its
  own commits onto the target at the next replay boundary; `ab abort` is the
  other way out.
- A node waits, and raises watch/wait attention once per episode.

`ab build status` names a leaf's recovery state, and the base when the build's
first provision adopted it from a pre-existing branch. Accepted node reparenting
starts a new branch scope; frozen transactions recover their retained inputs.

Kernel restacks of a node are admitted through durable guarded publication
receipts, not treated as external force-pushes. The dispatcher walks an index
keyed by node and previous head, at most 64 receipt lookups from each child
baseline; cost is capped independently of journal length or total receipts.
Exact links use point lookups. When forward child landings separate restacks,
the dispatcher walks backwards from the latest publication with an indexed
previous-receipt cursor. Every gap requires immutable ancestry from the earlier
published head to the later receipt's previous head, as do the baseline and tip
ends of the proof. Missing links never imply rewrite authority.
The proven receipts travel in `target.moved.lineage`; build-scoped runners use
that recorded proof without reading another build. Clearing attention for an
unchanged accepted SHA retains newly proven lineage in `target.rewrite-cleared`.
Missing receipts or a gap
over 64 still record `target.rewritten` and raise attention. Each hop makes at
most two immutable ancestry comparisons. The exact walk and gap recovery share
the same 64-read cap, including unsuccessful lookups. Unchanged accepted
polls read no receipts or event rows.

A historical `publication.lost` does not prove that every copy of its candidate
is gone. Recovery checks the exact branch and private archive refs and retained
store copies first. Replay copies are read in either format (the chunked manifest
or a legacy base64 pack); when a thin pack's base is missing, recovery fetches the
published target first and applies the pack with `git index-pack --fix-thin`. An
available candidate is retained best effort, in the leaf order above, before
guarded publication continues; a refused archive does not block it, and a remote
provider's `recoverCandidate` reports the candidate available even when archiving
is refused. A commit retained nowhere redoes the work from the published branch,
as above. A genuinely missing reconcile or automatic restack candidate records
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

A forge that refuses a dispatcher-side finalize PR create with a non-transient,
non-rate-limit answer (a 4xx such as a validation error or GitHub's "No commits
between" 422) is a question for the operator, not a provider failure. The
kernel raises one `finalize` escalation (`policy`, `non-retryable-phase-failure`)
whose question names the forge, the HTTP status and the forge's message
verbatim. It records no `infrastructure.failed` and consumes no
`maxInfrastructureAttempts`. While it is open the request is parked without
calling the forge. A `retry` answer re-attempts the PR create once; a repeat
refusal raises a new escalation. Rate limits and transient forge failures keep
their existing handling.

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
another. The first `build.aborted` also ends the episode and closes its
escalation, so abort cleanup failures start a new episode with a new id. `policy.janitorBackoffMaxSeconds` sets the positive integer cap.
A pending control the janitor can act on wakes it during backoff: an abort, a
pause, a resume of a paused build, a queued discard or an unacknowledged landing
command. A leaf's resume that only cancelled a never-acknowledged pause is not
one and waits out the backoff; a node's janitor acknowledges every pending
control itself, so any node command wakes it.
A dispatcher that cannot execute Git for kernel node work (a missing or
unloadable `git` for the bare clone) records no janitor failures. It records
one durable `dispatcher.kernel-git-unavailable` repository condition, node work
waits, and `dispatcher.kernel-git-recovered` closes the condition once a clone
succeeds.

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

Opened integration nodes poll every tick until their durable activity has been
quiet for `policy.nodeIdleAfterSeconds` (default 600 seconds), then poll every
`policy.nodeIdlePollSeconds` (default 120 seconds). Holds and waiting for consent
qualify normally. Child claims, PR and merge activity, operator commands
(including repeated holds), restack requests and answers wake the next tick.
GitHub-only changes are discovered on the next due check, within the idle
interval plus normal tick scheduling while the dispatcher is running; failure,
cooldown and transport-budget gates still apply. Pending operations retain
active polling and action-time readiness checks remain fresh. Successful
`node.poll-checked` advisory facts preserve quiet history across restarts.
Each successfully observed activity or policy epoch records one quiet-period
anchor; unchanged active checks add no checkpoints. At the quiet threshold a
check may be immediately due, then each successful due idle check records its
completion. Growth is bounded by one anchor per observed epoch plus due idle
checks. Missing or unusable evidence forces a fresh check; interrupted or
contended writes leave the durable deadline unchanged and retry conservatively. `ab build status` reports active or idle cadence and the
last durably recorded successful check (or unrecorded evidence); this timestamp
can trail successful active checks.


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

## Integration verification attention

A failed node verification cycle records `integration.verification-failed` with its prepared cycle id, failed steps, exact head and parent, and guidance to file a repair child targeting the node. The kernel reports durable failed receipts; dispatcher housekeeping recovers missing reports for the current cycle using a per-cycle CAS guard. Superseded cycles are never backfilled with repair instructions: recovery requires the latest prepared cycle to match the node’s observed head and parent. This fact is decisive evidence and bookkeeping, and does not change verification or leaf routing.

Default `ab watch` includes this event. Watch cursors deliver each failed cycle once and baseline failures when first armed; reconcile build status after arming. `ab wait --for attention` also detects a current failed node cycle before the report is written. Historical facts remain queryable after repair without retaining current attention. Explicit event globs and existing stored wake choices are preserved.


### Project secrets

Project secrets are product-managed write-only project environment values,
separate from machine credentials and BuildStore artifacts. A connected member's
saved owner credential can list metadata, set/replace and remove; every operation
revalidates project membership. Build, dispatcher, delegated, internal and admin
credentials cannot manage them. The current setter is the owner; values serve all
builds of the project. Values and refresh/access state are authenticated-encrypted
under a deployment-held key; audit records contain only actor, time and operation.
No public surface returns material. Authority and process-control names are reserved.

Every hosted tick resolves a coherent complete set, overlays project values onto
its own deployment environment, and records revision-fenced supply timestamps at
kernel handoff. Encryption keys are excluded from child environments. A failed
resolution prevents intake and launches for that project. If ready credentials can
be read and revision-fenced, an observation-only recovery pass supplies them solely
to repair running execution policies, withholding unavailable names. Unrelated
account transforms remain active; no janitor, resume, lease-sweep, or harvest work
is launched. If the ready subset cannot be read, the project is skipped. Projects without secrets
resolve and hand off an empty set without encryption configuration; all secret
mutations still require a valid key. Adding a secret invalidates an earlier empty
snapshot before handoff. Local dispatch behavior
is unchanged. Refresh kinds serialize external rotation with a committed CAS
attempt, persist replacement state before delivery, and fail expired attempts
without takeover. A failed credential requires explicit replacement. Valid
credentials before refresh is due remain usable, even inside a requested future
validity horizon. Hosted refresh is due at or after both the ten-minute
pre-expiry threshold and any provider earliest-refresh floor. The first eligible
five-minute hosted tick persists rotation before supply, including expired access
state after downtime when both gates hold and the refresh credential remains
ready. Expired access behind a future floor is never supplied. Failed or uncertain
refresh attempts prevent supply. A refresh window shorter than five minutes plus a one-minute
margin emits typed advisory metadata, never invalidates a valid credential and
never causes revocation. The public
CLI writes static values or typed ChatGPT registrations. The fifth web tab,
Settings, lets any project organization member or super user inspect metadata
and account credential slots, set static values, and remove secrets. Browser
writes use the unexpired cookie session and fresh project membership, attribute
the normalized signed-in email, and require same-origin JSON. Browser replacement
atomically refuses non-static credentials; renewing those stays in
`ab accounts login <account> --project`. Password fields are transient and clear
on acknowledgment; reads never refill them. Removal requires the shared
confirmation dialog. Secret management remains available without recorded
dispatcher configuration. See the project-secrets section of the remote-store protocol.

### Named billing accounts

Deployment-owned `[accounts.<name>]` descriptors contain `kind` and
`credentialEnv`, plus the closed Kimi `region` (`overseas` by default or `china`).
Role and alternate `account` axes inherit independently. Claude routes default
to the sole Claude subscription account; ambiguity, unknown references and
incompatible runtimes fail configuration. No accounts preserves legacy behavior.
Claude and Kimi accounts require the unmodified Claude Code runtime; ChatGPT
subscription accounts require explicit Codex selection. Use the user's own plan
for ordinary individual usage. Claude and Kimi credentials are provisioned
manually. ChatGPT credentials are authorized with `ab accounts login NAME
[--local|--project]`. The local dispatcher or hosted refreshing project secret
is the sole refresh owner; no sandbox refreshes. Local Codex uses a protected
loopback inference transport and isolated CODEX_HOME, preserving the shell HOME
and leaving ambient login untouched.
Hosted validation uses write-only metadata and states that the first hosted
build is the live check; local validation makes a minimal runtime request.

Dispatch credential admission uses only effective primary and alternate routes,
including internal roles and agent verify/finalize runners; unused descriptors
remain readiness targets only. Local dispatch refuses missing selected sources
before acquiring the repository lease. A nonempty environment slot counts when
no local login record exists; a matching safely owned refreshing local record
may supply it, while failed, mismatched or unsafe records fail closed. Startup
inspects ready peer-owned records without claiming them, allowing a losing
invocation to yield to the repository lease holder. Execution ownership is
claimed only after acquiring that lease; foreign ownership then fails closed.
Local worktree Claude routes can use the host login without a named token;
sandbox and hosted routes require the configured slot. Presence checks make no
inference request. Successor preflight inspects
transferable predecessor ownership without claiming or rotating it; missing
sources refuse yield and retain the running generation with upgrade attention.
Actual successor admission checks again.

Hosted dispatch uses the project-secret snapshot exclusively for selected account
slots, including an empty snapshot; service environment and local logins cannot
supply a fallback. Missing selected accounts hold new account-dependent work,
including resumed work and harvest, while observation, policy repair, controls
and cleanup continue. One durable unavailable condition per account carries its
nonsecret descriptor, source and remedy; unchanged ticks append nothing, recovery
or removal from routes clears it. A new dispatcher run never clears it. The next
tick after setting `ab secrets set VARIABLE` (or `ab accounts login NAME --project`
for ChatGPT renewal) admits work automatically. Local remedies retain
`claude setup-token` plus setting the dispatcher variable, replacement of a Kimi
membership key, or `ab accounts login NAME --local`. Missing credentials at a
provisioning race are typed repository conditions, never infrastructure failures,
setup failures or build escalations; genuine missing environments keep their
infrastructure budget. Present rejected credentials keep account-specific rejection
attention. Repository status, watch and both dashboards expose the same condition.

Selected Claude/Kimi credentials stay out of process arguments: each invocation
uses a private 0700 directory and a regular 0600 settings file, removed after
normal exit, launch failure or cancellation. The settings preserve selected-account
authentication precedence over saved user/project settings. Remote settings and
environments continue to contain placeholders only.

Local sessions resolve host credentials after ambient merging. Remote sessions
receive account placeholders; exact provider hostname and placeholder header
matches broker real credentials on the host. Both Kimi endpoint and host derive
from one closed regional mapping, without cross-region retry. Observation ticks
refresh the live egress policy from dispatcher environment values. Selected
account descriptors persist with sessions for continuation; configuration and
launch artifacts contain no secret values. Credential rejections require renewal
and bypass alternates; quota and availability retain existing fallback behavior.
Account secrets are redacted at persistence boundaries, including split streamed
deltas and prior values retained across rotation.


### Hosted project deletion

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

The Projects web surface allows super users and organization owners to preview
counts and permanently delete their authorized projects with the shared confirmation dialog.
PostgreSQL fences the registration generation before physical blob cleanup and
retains durable pending inventory for restart/retry. Upload ownership is reserved
in a separate committed transaction before provider I/O; transaction-scoped shared
blob locks cover upload/publication, and exclusive locks cover reference checks
and physical deletion. Other projects' references and reservations preserve shared
bytes. Completion removes all project rows except repository, actor, deletion time
and an opaque generation id in the deletion audit. Old credentials receive 401;
repository-established requests receive 403 project not registered. Approval of a
fresh connection starts empty and resets hosted ticket numbering. `ab disconnect`
revokes credentials only; admin `projects remove` unregisters without purging.
See [project deletion protocol](docs/operator-api.md#permanent-project-deletion).
