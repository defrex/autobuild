# Architecture

The contributor-facing map: how the codebase is organized and where the
seams are. `SPEC.md` is the source of truth for the design and terminology;
this document maps it to the code. For the user journey — install, configure,
operate — see [`README.md`](../README.md); for the complete declarative surface,
see [`docs/configuration.md`](configuration.md). The hosted sessionless control
surface is specified in the [operator API reference](operator-api.md). Behavioral detail beyond what
a map needs lives with the code and its tests; when this document and the code
disagree, the code is authoritative.

## Constitution

1. **Judgment in skills, determinism in code.** Agents never decide phase
   transitions, signal identity, or state. Narrow non-phase judgment such as
   slug naming and skill-conflict proposals remains behind deterministic
   validation and fail-safe fallback.
2. **Resumability is not a feature.** Re-running `ab dispatch` attempts every
   actionable current build; each phase resumes as a function of durable state.
   Startup is not an answer or a retry. Open phase and policy escalations
   remain parked until an external answer, from the operator agent or you, is
   recorded; a build-phase agent never answers its own escalation. Ordinary
   janitor retries continue across startup, and a successful attempt closes a
   janitor escalation unanswered; a bare retry only brings the next attempt
   forward. Pending operator commands remain actionable.
3. **Ingesters propose, humans dispatch.** Nothing auto-generated passes
   Triage without a human grooming it to Ready, unless the repository waives
   that gate explicitly with `[tickets].proposalState` for its own harvest.
   An optimization node's attempts are the one other path: grooming the
   node's objective, purpose, budget and stop policy is the dispatch decision
   for the attempts its proposer files, so within that budget they go
   straight to Ready. The gate still holds for all other generated work.
4. **Every step leaves a paper trail** — queryable, not carried in the repo.

## Pipeline

```
spec → plan ⇄ plan-review → implement ⇄ code-review → verify:* → finalize
       └────────────────── epilogue: (pr.conflicted → reconcile → verify:*)* → merged
```

The grammar is fixed; `verify:*` and `finalize:*` are the only extension
points, declared per-repo in `autobuild.toml`. Observation harvest is
adjacent, never a build phase:

```
K unclaimed observation.recorded events
  → scan → synthesize ⇄ review → file approved proposals in proposalState
                                  (Triage by default)
```

## Workspace ownership

The repository is a Bun 1.4 workspace. The private root package, `autobuild`, is
still the sole Git-installed compatibility distribution: it owns the public and
private `bin/` entries, the `@defrex/autobuild/plugin-sdk` export, and the shipped
`skills/`, `templates/`, and documentation. Its implementation is included as
unbundled TypeScript from the private `@defrex/autobuild-core` workspace at
`packages/core`; the root repeats core's runtime dependencies so a packed or
Git installation never requires a separately published core package.

`packages/core` owns the CLI, kernel, adapters, shared types, dashboard
projection, plugin SDK, and reusable contract suites. The optional
`packages/hosted-store-service` workspace composes the public remote-server
surface with `packages/postgres-store`; the separate optional
`packages/hosted-dispatcher` workspace owns the cron-driven hosted dispatcher
(the `/api/dispatch` route driver, and the deploy-time `pack-distribution` and
`ship-deployment` commands that pack the guest archive and ship it, its
manifest, a self-contained `linux-x64` Git for kernel node operations, and the
selected provider plugins into the dispatch function) and
peers on both the core and the store service. The optional `packages/vercel-sandbox` workspace publishes the
`@defrex/autobuild-vercel-sandbox` provider plugin (AUT-517): while the
builtin hosts the implementation, its manifest re-registers the provider name
over the shared capability object and the loader skips it with a notice.
Neither optional package enters an ordinary CLI
installation's runtime dependency closure. `tools/` is repository-only
maintainer tooling. All workspace manifests share one version because the
remote-store protocol requires matching client and server versions.

## Layout

| Path | Contents | SPEC |
|---|---|---|
| `package.json` | Private `autobuild` compatibility distribution and Bun workspace orchestrator; owns bins and shipped assets | — |
| `packages/core/package.json` | Private `@defrex/autobuild-core` implementation workspace | — |
| `packages/core/src/ontology.ts` | The shared nouns — findings, verdicts, phases, refs, the canonical verify outcome | §4 |
| `packages/core/src/events/` | Separate build, repository, and operator-session envelopes/catalogs, frozen payload schemas, actor validation, the `via` attribution marker | §15 |
| `packages/core/src/harvest/` | Structured occurrence, scan packet, proposal, and ledger schemas | §12 |
| `packages/core/src/store/session-reducer.ts` | The operator-session reducer: status, open turn, pending approval, wake settings and cursors, and the turn list, reduced purely from the session event log | §7.1.1 |
| `packages/core/src/store/` | BuildStore contract spanning builds, the repository journal, and operator sessions; interface-enforced build, operator-session, and local ambient-session scope wrappers; memory, SQLite/blob, and remote HTTP adapters | §7 |
| `packages/core/src/store/agent-context.ts` | The repository agent-context record, pointer and continuation-slot codecs, their size bounds, and the latest-revision reader | §12 |
| `packages/core/src/store/streams/` | The stream primitive's shared core (§7.6): record/chunk types and the `ai-ui-message-stream/v1` constants, SDK-backed close-time `UIMessage[]` assembly, and the uniform bounded-wait read loop | §7.6 |
| `packages/hosted-store-service/` | Environment-only hosted Fetch handler, lazy PostgreSQL/blob composition, offline token binary, the Next.js operator web app (`app/`, `server.ts`, `next.config.ts`, `vercel.json`), tests, and deployment guide | §7.2, §18 |
| `packages/hosted-dispatcher/` | The optional cron-driven hosted dispatcher: endpoint driver, deploy-time `pack-distribution` and `ship-deployment` binary, packed-distribution trace helper, Git stager (`ship-git.ts`, `elf.ts`) and runtime locator (`shipped-git.ts`), provider plugin shipper, tests, and operator guide | §7.2, §12, §18 |
| `packages/vercel-sandbox/` | Published `@defrex/autobuild-vercel-sandbox` provider plugin: transitional manifest over the shared capability object with a guarded factory (implementation stays builtin-hosted until AUT-505) | §3.2.1 |
| `packages/hosted-store-service/server.ts`, `packages/hosted-store-service/vercel.json` | One host-neutral Bun listener used locally and by Vercel's Bun preset | §7.2 |
| `packages/core/src/kernel/` | Phase table, build reducer, engine; pure harvest, dispatcher-settings, dispatcher-status, and PR-attachment selectors; converge, stall detection, verify gating | §5, §7.5, §10, §12, §14, §15.4–15.5 |
| `packages/core/src/ports/` | TicketSource / Workspace / Forge / AgentRunner / Telemetry interfaces, adapters, and fakes; registry-aware builtin/plugin construction; eager primary/alternate runtime routing and provider-failure classification, awaited native identity observation and optional fresh-process native resume under `ports/runner/` | §3.2, §9, §13 |
| `packages/core/src/plugins/` | Strict versioned plugin manifests, dual-root repository/package Bun loading, owner-aware adapter registration, contract/credential metadata, and runtime-factory materialization | §3.2.1, §9 |
| `packages/core/src/plugin-sdk/` | The sole supported `@defrex/autobuild/plugin-sdk` barrel: port/manifest types, contract suites, and reference fakes | §3.2.1 |
| `packages/core/src/processes/` | build-runner and standalone child composition, durable execution config/diagnostics, dispatcher (+ janitor duty, sandbox idle settlement and harvest trigger), bounded-invocation budget (`invocation-budget.ts`), harvest deterministic core + runner, configured hook delivery (`hooks.ts`, `hook-command.ts`, `hook-webhook.ts`), repository agent-context capture (`agent-context.ts`, pure selection in `agent-context-assemble.ts`) | §3.3, §7.1.2, §12, §15.7, §16.1 |
| `packages/core/src/cli/` and `bin/` | The `ab` CLI — the only agent↔store channel — plus the shared presentation-only durable-progress projection, init/upgrade, the filesystem-only dispatch launcher and immutable generation cache, the dispatch frontend (Store-backed, plus the viewer's ticket-source triage count) and its in-process web server, its private supervised kernel entry, and `bin/ab-build-runner.ts` (one child per build) | §8, §14, §16.3 |
| `packages/core/src/cli/dashboard/` | `ab dispatch`'s fixed live frame: pure projection, renderer, poll cache, and deterministic image renderer | §14 |
| `bin/agent/ab` | Private launcher placed first on agent-session `PATH`; delegates to the canonical `bin/ab.ts` | §8.1 |
| `packages/core/src/config/` | `autobuild.toml` parsing and strict validation, the allowlisted `.autobuild/local.toml` override layer (`local.ts`), plus the pure role-key consumability diagnostics `ab dispatch` reports at startup (`roles.ts`); user reference in `docs/configuration.md` | §9, §16.1 |
| `packages/core/src/scenarios/` | End-to-end harness over a temporary Git origin and worktrees (integration tests) and product scenarios | — |
| `tools/` | This repository's local maintainer tooling, including verification, dashboard capture, and release cutting; not shipped product behavior | — |
| `skills/` | Canonical defaults; `ab init` vendors them to `.agents/skills/ab-*` and links `.claude/skills/ab-*` | §16.3 |
| `skills/guide/` | `ab-guide` — the model-invocable reference for the lifecycle and full config surface; `references/` is the shared installed-documentation seam for every vendored skill. Update it when config or shared guidance changes; `packages/core/src/cli/guide-skill.integration.test.ts` guards schema coverage and `packages/core/src/cli/skill-self-containment.integration.test.ts` guards installed references | §16.3 |
| `docs/spec-standard.md` | The standalone definition of "buildable" every ticket surface uses; kept byte-identical with `skills/guide/references/spec-standard.md` for installed agents | §6.1 |
| `templates/` | Valid setup-only config baseline with comment anchors rendered by `ab init` | §16.3 |

## Key boundaries

**Hosted store service.** `@defrex/autobuild/remote-store` is the supported protocol
export for the remote store's client half, wire schemas, and token minting; the
protocol servers (the remote BuildStore HTTP server, the operator API server,
and the hosted ticket-source server) ship in
`@defrex/autobuild-hosted-store-service`, which builds against core's
`remote-store`, `operator`, and `hosted-tickets` subpaths only. The hosted
workspace validates its environment,
serves health without touching persistence, and lazily retains one
`openPostgresBuildStoreFromEnv` promise per warm process. Its Fetch handler has
no Vercel branch; the package's `server.ts` is the sole `Bun.serve()` composition point.
The fixed 2.5 MiB decoded artifact policy is enforced before backing mutation.
The `ab-hosted-store` binary signs admin or build/session tokens offline from
`AB_STORE_SECRET`; the running service exposes no mint endpoint. Machine routes
and later server-session human routes intentionally share one deployment.


Where each mechanism lives, and the one rule worth knowing at the seam. The
full behavior is specified by each owner's colocated tests.

**Events and state.** `packages/core/src/events/payloads.ts`, `packages/core/src/events/repository.ts`,
and `packages/core/src/events/sessions.ts`
are the frozen catalogs; every write passes `validateEventWrite` /
`validateRepositoryEventWrite` / `validateSessionEventWrite`. `packages/core/src/kernel/reducer.ts` derives all build
status; `packages/core/src/kernel/harvest.ts` and `packages/core/src/kernel/dispatch-settings.ts` reduce
the repository journal independently of each other; `packages/core/src/store/session-reducer.ts` reduces an operator
session's status, open turn, pending approval, and wake cursors from its own
closed catalog. No decision anywhere
consults a snapshot in place of the append-only log.

**Incremental reducers.** Every pure projection of an event array is a fold plus
a final derivation, defined once with `defineReducer` in
`packages/core/src/kernel/incremental.ts`: `initial()` builds an empty
accumulator, `advance(acc, events)` folds in only the events newer than the
accumulator, and `finish(acc)` derives the public state. The whole-array
functions (`reduceBuild`, `reduceHarvest`, `reduceSession`, and the rest) are
wrappers over the same fold, so results cannot diverge, and a property test
checks every split point of fixture and generated logs. The accumulator is plain
JSON, so it survives a serialize-and-parse round trip. `advance` never mutates
its input: it clones, then folds, so a state derived earlier is never disturbed
by a later advance. Each reducer publishes a `version`, because a cached
accumulator is only valid for the version that wrote it. The version is derived,
never edited (`kernel/reducer-identity.ts`): a frozen legacy base, plus one for
each line naming the reducer's identity in the append-only revision ledger
`kernel/reducer-revisions.ts`, plus the versions of its declared parts. When an
accumulator shape or fold changes, `bun tools/reducer-revision.ts <shape|fold>
<identity> --reason "…"` appends a line with a random id. The ledger merges by
union (`.gitattributes`), so two branches that revise the same reducer combine
without a conflict into a version higher than either, and versions only grow.
Never delete a ledger line, even to revert: a lower version would be reduced
again on every read. The registry integration test's revision guard enforces
this against the verify base (`AB_VERIFY_BASE`): it fails a change that drops a
base ledger line, or under which any identity both commits construct derives a
lower version than the base's own code did, through the ledger, a frozen legacy
base or a part. A deregistered identity keeps its lines and is not compared.
`kernel/reducer-registry.ts` lists every reducer, and its
integration test checks the derivation and fails when an accumulator shape
changes without a revision. It also holds the identity records under
`kernel/__snapshots__/reducer-identity-records/`: per reducer identity and
revision set, the accumulator digest after each deterministic test corpus.
Every corpus a record has covered is kept in the content-addressed
`reducer-identity-corpora/` archive and stays checked under that identity, so
corpora may change freely while a fold change without a revision still fails.
`AB_UPDATE_REDUCER_SHAPES=1` on that test regenerates the shapes and adds one
new record file; record files are only ever added, never edited or deleted. One
state passes the records with a notice rather than silently: after revisions
combine through a clean restack and before anyone regenerates, the combined
identity has no record of its own. A base-relative clause catches a fold change
there: against the verify base (`AB_VERIFY_BASE`), a reducer whose change adds
no revision must fold every corpus as the base's records, or failing those the
base's own code, did. The clause is skipped, with a notice, in two cases: when
no base is supplied, and when the supplied base predates the revision ledger.
The revision guard skips, with its own notice, in the same two cases. Either way the identity-record checks above stay in force. Current-state consumers use the typed persisted
read helpers in `store/reduced-reads.ts`; whole-array reducers remain pure
reference projections for tests and explicit historical output.

**Ticket scan cadence.** Each checkpoint reads `getRepoReadiness` once and
uses the tagged `readiness-head:v1:<head>` fingerprint, including deferred builds.
No repository build listing or event rows are read. An older fingerprint causes
one safe refresh. BuildStore keeps one replaceable `scan_cadence` row
per repository, shared by fresh dispatcher processes. It acknowledges the
canonical changed-outcome scan event by sequence and stores only its scheduling
baseline, mode and input fingerprints. It is disposable coordination metadata,
not a reducer snapshot or authoritative outcome; loss permits a safe extra scan.
Keyed reads and atomic upserts have constant cost and never read journal rows.
The dispatcher skips the keyed read entirely while the recorded fact alone
proves the scan interval has not elapsed.

**Reducer snapshots.** The `BuildStore` port can keep, per scope (one build log
or the repository journal) and registered reducer, that reducer's accumulator as
of a cursor: `getReducerSnapshot(scope, reducer, version)` and
`putReducerSnapshot(scope, reducer, {version, cursor, state})`
(`packages/core/src/store/snapshots.ts`). The log stays the only authority. The
store enforces the invariants: the stored cursor never decreases (a write whose
cursor does not advance is a no-op, so concurrent writers cannot undo each
other), a row of another reducer version reads as absent, and a lower-version
writer never replaces a higher-version row even after advancing its cursor, and a cursor beyond the log's tail is refused and never
returned. Every consumer treats a missing, mismatched, ahead-of-log, malformed
or unreadable snapshot as a miss and replays the log, with identical results;
deleting all snapshots changes no observable output (the integration harness
audits this for every scenario at cleanup). Memory, SQLite, Postgres and the
remote client implement it, and the hosted store service serves it on
`GET|PUT /builds|repos/{id}/snapshots/{reducer}`
(`docs/remote-store-protocol.md`). SQLite creates the `reducer_snapshots` table
at open. Postgres keeps it outside the versioned schema: `reducer_snapshots` is
created by the idempotent `SNAPSHOT_SCHEMA_DDL` in `migratePostgres`, with no
marker, version or checksum change, so a deployment at the current schema keeps
serving across the upgrade, a new client against a database that lacks the table
reads every snapshot as missing and replays (SQLSTATE `42P01` is never an
error), and an older client never asks. Run `bun run postgres:migrate` once to
gain the table; until then the dispatcher and every other reader replay in full.

**Mixed-version event decoding.** `events/compatibility.ts` separates opaque
stored facts from the known event unions. Strict producer schemas stay in
`events/payloads.ts` and `events/repository.ts`; `events/policy.ts` exhaustively
classifies every type and stamps writer release metadata. Named read boundaries
project known payloads before adapting selector rows, while build and repository
facts retain compatibility counts across incremental resumes. Unknown facts
still advance sequence cursors. `kernel/mixed-version.ts` guards affected build
decisions and deduplicates the default-watch attention fact. Other builds and
read-only queries continue. The [hosted upgrade guarantee](remote-store-protocol.md)
describes recovery and the supported-window boundary.

All event-derived checkpoints include the combined read-catalog fingerprint in
their keys, independently of numeric reducer versions. Snapshot envelopes validate
that fingerprint; another catalog's rows remain untouched. Remote named values
keep their strict three-field JSON body `{version, cursor, value}`. Clients sending
both `x-autobuild-reducer-value-projection: 1` and an unrecognized
`x-autobuild-catalog-identity` receive the canonical answer, including source clients
whose catalog identity differs from the service's. The client projects the value
onto its own shape (`projectReducerValue` in `store/reducer-value-validation.ts`),
dropping unknown properties, so reducer version skew alone is not an error.
Published clients with a recorded published catalog identity, or without a catalog
identity, receive answers projected onto their
frozen released contracts in `store/remote/released-reducer-values/` and stamped
with their released reducer versions, including projection-capable published clients.
The projection covers both named reducer values and historical stream seeds.
`reducerValueForClient` omits optional `lastEvent` fields the release cannot
represent (newer event variants, or well-formed events with newer payload values),
including nested build state, and filters `seenTypes` to known event types while
preserving canonical cursor, progress, and compatibility facts. Widened literals are
rewritten or omitted at the sites declared in `store/remote/released-value-policy.ts`;
`released-value-coverage.integration.test.ts` sweeps populated values covering every
union variant against every supported contract and fails on an undeclared divergence.
An invalid envelope or an unrepresentable required value raises
`ReducerValueIncompatibilityError` with client/server versions, validation detail and
upgrade advice; `ab watch` and `ab wait` treat it as terminal. See the
[reduced-value protocol](remote-store-protocol.md) for the response
contract. No remote named read replays events.
Repository digest batches likewise return the server batch with one scoped
request and no discovery or per-build fallback.

**Named reducer values.** `BuildStore.getReducerValue(scope, {reducer, args?})`
returns `{version, cursor, value}` for each eligible entry in the executable
reducer registry. Eligible reducers consume build or repository events and finish
as plain JSON; raw journal-event lists, operator-session reducers, collections,
selector functions, and top-level optional results are explicitly excluded with
reasons. Factory arguments are validated and participate in a bounded digest
cache key. The persisted envelope also records the canonical scope, arguments,
name and version, and nested accumulator shapes are validated before restore.
The `value.*` namespace is reserved: public snapshot reads and writes reject it,
and the engine persists through private adapter hooks. Versioned cache keys
exclude checkpoints produced while the old namespace was publicly writable.
`tools/reducer-value-shapes.ts` regenerates those structural validators from the
declared accumulator types.

Memory, SQLite and Postgres use the same algorithm: capture the authoritative
high-water, load persisted state on every call, fold the indexed contiguous delta
through that boundary, persist, and return an independent JSON value. There is
no process-local accumulator cache. A foreign checkpoint newer than the initial
boundary causes a fresh high-water check. Normal writes are monotone; corrupt,
wrong-version or ahead-of-log rows are repaired only by comparing the exact row
observed, atomically with the log boundary. A losing writer still returns its
correct prefix. Missing or unreadable cache state replays; log failures propagate.

**Derived reducers.** A `{kind: 'rollup', repo}` scope answers a value across a
repository's builds (SPEC §7.7). `kernel/rollup.ts` defines the three parts (a
registered build reducer, a pure invertible contribution, an accumulator with
`add` and `subtract`); `ROLLUPS` in `kernel/reducer-registry.ts` registers them.
`kernel/step-durations.ts` is the first rollup, folding
`cli/dashboard/timeline.ts`'s `buildTimeline` segments into the log-scale
histograms of `store/histogram.ts`. `kernel/build-roster.ts` is the second:
its `buildRosterEntry` build reducer feeds `buildRoster`, the live builds plus
a capped history of the newest finished ones, which `ab web`'s overview starts
from. `kernel/done-escalations.ts` is the third: its `doneEscalationEntry`
build reducer mirrors the build reducer's open-escalation rules and feeds
`doneEscalations`, the done builds whose escalation still awaits
acknowledgement, which every dashboard and `operator.attention` read beside
the open builds. `store/rollups.ts` is the one engine every
adapter runs over a narrow `RollupStorage` port: fast path on an unchanged
change position, otherwise an advance by the changed-builds feed, serialized
per key and committed atomically with each build's absorbed contribution in
`reducer_snapshots`. The memory adapter serializes with a keyed mutex, SQLite
with a `rollup-lease` row, and Postgres with a transaction-scoped advisory lock
whose transaction runs every query of the advance. Remote clients make one
`rollup-values` request and require an equal version.

The remote adapter makes one value request; only the finished answer crosses the
wire. The service uses named effective-configuration references for hosted ticket
operations (including policy publication) and semantic build/harvest lifecycle
facts for delegated authentication and issuance. Lifecycle snapshots keep session,
execution and terminal evidence, including historical endings, without dispatcher
tick tails. Anchor membership follows the contiguous log prefix. The legacy
state-events route remains a deprecated compatibility endpoint. Public generic
snapshot routes remain compatible, but current consumer reads do not restore the
former dispatcher work bundles.

**Dispatcher repository view.** `RepoViewStore`
(`packages/core/src/processes/repo-view.ts`) coordinates repository metadata and
source promise chains. Its build and journal facts come from persisted reduced
values. Reads after an append or lost conditional append consult that boundary
again, so no process-local memo suppresses a required delta. The adapter owns
cache persistence and recovery; the view neither writes work bundles nor hydrates
whole logs for decisions. Dispatcher `refresh` starts a lazy epoch without
build discovery. Named entries use persisted digests; writes and change notes
invalidate them, and a later epoch cannot serve stale roster entries.
Explicit listing APIs initialize their full listing only when requested.
`buildEntries` serves named builds' records and digests for
the dispatcher's indexed node, target and attempt lookups: from the epoch's
listing when it holds them clean, otherwise with one record and one
persisted digest read each, and it never lists the roster. Operator passes discover through
`refreshOpen` and the store's `listOpenBuilds`, which never reads a settled
build. Raw methods forward actual cursor event output.

JSON-safe companion projections preserve collection and optional-value contracts.
The build facts projection returns one prefix for engine routing; its log-index
rounds and finalize steps reconstruct Maps and Sets explicitly, while publication
selectors reconstruct from a JSON ledger. Repository facts retain configuration,
control, Harvest, and dispatcher run correlations. Lease metadata and clocks stay
outside event reducers: liveness combines durable run facts with the current
repository record and observation time, including an older lease holder hidden
by a newer run. The shared repository value keeps a bounded recent-run window, including the
latest started and stopped runs. Its dispatch status (`foldReportedDispatch` in
`kernel/dispatch-status.ts`) describes the run holding authority rather than the
latest started: a start waits as one of at most 16 pending runs while a live,
ticked run is reported, and replaces it only by recording a tick boundary. Fresh invocations use those shared facts for
first-tick publication, liveness and supervision without creating a cold
parameterized cache. Older holder correlations can use `dispatcherRunFacts` for
the requested historical run. A never-started fresh invocation does not request
historical correlation. Stopped dispatcher history is not copied into every
current read.

Consumer validation failures report the reducer name, scope, returned store
cursor, structural field path and expected shape without persisted values.
Dispatcher tick warnings and stored failures add the running distribution's
version and source commit, captured at startup (or `unknown` without metadata).

Hosted project build listings use the optional backing-store
`listBuildsForRepo` capability with the authenticated repository. Postgres filters
build rows in SQL before hosted ticket readable-id projection. Admin listings
remain global; adapters without the capability retain application filtering.

**Operator and CLI reads.** Build listings and details, repository and Harvest
status, dispatcher decisions, operator API queries, MCP delegation and web
dashboard refreshes use the same typed persisted read helpers. Shared projection
functions render those facts; whole-array overloads remain reference oracles.
Operator passes are single-flight per repository, with requests arriving during a
pass queued for one trailing pass. Fresh readers use persisted cache rows too;
steady-state event-row cost depends on newly appended events at fixed build/run
cardinality, not on log length. Reduced collections may legitimately grow in JSON
size. Ordinary reducer cache loss or corruption can replay history once to recover
the same answer. Checkpoint-backed `buildStreamSeed` and `repositoryAttention`
generations instead fail with typed `checkpoint-integrity` for missing admitted
canonical state, corrupt existing state or unreadable storage. New-identity rebuilds
and valid legacy-coverage repair remain separate cases; see the
[checkpoint rules](remote-store-protocol.md#hosted-event-bounds-and-exact-resume).

Watch and wait register from a compound persisted `buildStreamSeed` at cursor C.
Its build accumulator, deferral ledger and insertion-ordered historical PR
eligibility describe that same prefix. Ordinary polling, including the first
batch on an old build, reads only events after the cursor and advances that seed
event by event, preserving state at event N in each emitted record. Watch uses
historical eligibility for baseline suppression; wait retains its separate
current-attention registration policy. For an explicit `--since` older than C,
hosted stores retrieve an exact server-owned checkpoint and read only the bounded delta; local adapters retain
historical prefix reconstruction in `cli/historical-build-state.ts`. Hosted
cursors outside the tail window fail without replay; see
[hosted event bounds and exact resume](remote-store-protocol.md#hosted-event-bounds-and-exact-resume).
Actual event listings, transcripts and cursor streams remain raw reads. The
interactive terminal frontend retains its independently established incremental
feed. `tools/persisted-reduced-reads.integration.test.ts` scans production TypeScript calls
and maintains precise, reason-bearing exceptions for these boundaries and pure
reference projections; stale exceptions fail the check.

**Session Store authority.** `packages/core/src/cli/binary.ts` validates a complete build or
Harvest ambient tuple before opening its phase Store through
`packages/core/src/cli/store-opening.ts`. `packages/core/src/cli/env.ts` also classifies optional ambient
identity for the finite `builds`, `build status`, and `artifact download` read
shells: no identity retains operator authority, while any partial, malformed,
shared-only, or mixed identity fails closed before Store opening. Remote
references keep the existing token-backed client unchanged. Local references
are wrapped by `packages/core/src/store/phase-session.ts`, which permits the exact
ambient build or repository resource (this is the phase-session wrapper, not the
operator-session scope handle in `session-handle.ts`) and rejects
agent-attributed event writes
for any session other than `AB_SESSION`. One read-only exception serves a
targeted build that is not itself a node, such as an optimization attempt or
another node child: it may read its target node's `buildReadFacts` value, its
own repository's `repositoryReadFacts` value and that repository's record, so
attempt context, harness protection and `--no-improvement` work in the session.
The grant is derived once per handle from the scoped build's own facts. Every
other foreign read, any unrelated build or repository, and every foreign write
remain refused. The wrapper deliberately allows
non-agent actors because phase terminals also run trusted kernel plumbing in
that CLI process; resource authority still applies to every operation. Generic
sessionless opening remains unwrapped; only those three reads use the dedicated
ambient-aware finite opener.

**Judge panels.** `packages/core/src/kernel/panel.ts` holds a judge panel's
pure half: each judge's A/B order, the candidate's score, the win rate with
ties counted as half, and the latest run's reduced state (`BuildState.panel`).
`packages/core/src/processes/panel-runner.ts` materializes each pending judge's
root outside any repository from a private Git directory over the workspace's
objects, pins every harness path, copies `ab-judge` from the harness pin and
removes that material before any session starts. It computes the protected
locations (workspace, checkout, Git common directory, main checkout, local
store), refuses a scratch base or root in one of them or inside any Git
repository with fail-closed discovery, writes the judge-only launcher, and
refuses an interpreter or runtime executable found only in a protected
location. Its loop reclaims dangling sessions, completes saved preferences and
launches each wave concurrently. `packages/core/src/cli/judge-entry.ts` is the
judge-only `ab`, bundled into one file by
`packages/core/src/processes/judge-launcher.ts`. `sessionEnv` in
`packages/core/src/ports/runner/session-env.ts` builds the judge's launch
environment, scrubbing every inherited value that names a protected location;
`judgeAmbientAliases` in `panel-runner.ts` first resolves inherited paths so a
symlinked spelling of one, or one embedded after a prefix such as `-I`, is
scrubbed too.
`BuildRunner.runPanel` records the run's kernel facts, the order in
`panel.judge-started` before each session, and `panel.judged` after it, and
commits a local judge's preference outbox. Its `runJudge` runs the `judge`
role's primary-first provider chain for one judge, opening a session stream
per judge session and closing it before `panel.judge-ended`; the panel loop
hands each launch a preflight that checks an alternate's executable against
the run's filtered `PATH` and protected locations before it starts. `BuildRunner.runMeasurement`
calls it for an attempt's panel measurement request, under the panel id `attemptPanelId`
derives in `packages/core/src/kernel/measurement.ts`, and records the win rate
in `attempt.sampled`; the dispatcher decides it against the node's current ε
there too (`decideSampledMeasurement`, `panelDecision`), and
`packages/core/src/kernel/landing-measurement.ts` classifies the recorded win
rate for landing. A judge session has no read authority: `packages/core/src/store/judge-authority.ts` is the shared rule (one
`panel.preferred` for its own panel, judge and session, while that session is
open). Its `appendJudgePreference` decides and appends in one conditional step
for every holder of the store: the hosted `build-judge` route, the kernel's
outbox commit and the local wrapper in `packages/core/src/store/phase-session.ts`.
`packages/core/src/cli/judge.ts` implements `ab judge context` (no store read)
and `ab judge prefer`, and any read command run with `AB_JUDGE` set fails
before opening a store. The node runner calls
`runPanel` for a panel node's starting self-comparison and for its progress
after each accepted attempt, selected by `baselineMeasurementDue` and
`progressMeasurementDue` in `packages/core/src/kernel/measurement.ts`.

**Phase decisions.** `packages/core/src/kernel/phases.ts` owns the phase table,
`packages/core/src/kernel/engine.ts` the deterministic transitions;
`packages/core/src/processes/build-runner.ts` executes the decisions. Repeated phase starts
left by recovery are execution evidence, not policy counters: logical verdict
rounds, `phase.failed`, failed verify completions, and distinct completed
reconcile attempts own their respective budgets. Agents reach state only
through `packages/core/src/cli/` terminals, which convert artifact deposits into event facts
atomically — the engine never reads blobs. Engine crash-gap and
exhaustion guards query the event log for a later escalation raise with the
exact same source/class and target phase; the triggering sequence remains the
re-arm boundary. `BuildRunner` applies the same independent targeting at the
setup seam, where only a setup-targeted policy raise can satisfy setup
exhaustion.

**Phase-session budgets.** `packages/core/src/ports/runner/routing.ts` resolves one inherited
`sessionBudgetSeconds` value for each logical role, with the policy default as
its final fallback. `BuildRunner` captures it at the session action boundary,
starts an unref'ed timer after `session.started`, and composes expiry with the
existing operator `AbortController`. Operator abort and deadline remain
independent: abort cancels promptly, while the captured deadline still stops
waiting if the adapter ignores that cancellation. First cause owns
classification, so an operator-first deadline release returns to abort
acknowledgement without `phase.failed` or provider substitution. Ordinary
expiry best-effort ends an available or late-returning handle, drops producer
continuation state, and reuses retryable `phase.failed`; it does not enter the
provider-alternate classifier. The event log is checked before failure so a
typed terminal racing either boundary remains authoritative. Finalize agent
post-steps reuse the timer but drain expiry through their existing failure-tolerant
completion and observation path. Harvest and deterministic commands do not use
this build-phase timer.

**Guidance delivery.** The routing fact is an `escalation.answered`
event carrying `resolution: "guidance"`; nothing else routes an answer. `ab
answer` and the dashboard's blocked-build resume control are two surfaces over
the one `packages/core/src/cli/build-control.ts` operation that appends it, so delivery is
identical whichever surface the operator agent or you used.
`packages/core/src/kernel/engine.ts` routes answers from `plan` and `plan-review` to the next
`plan` round, and answers from `implement` and `code-review` to the next
`implement` round. An agent verifier's own escalation is the deliberate
exception to producer routing: its answer returns to that same step on
`verify.started.feedback`, and `PHASE_SPECS.inputs.currentFeedback` makes `ab
context` the delivery channel. When a failed verify report instead exhausts
policy, guidance answering that policy escalation takes precedence over the
pending report as the failure routes to the next `implement` round. For these
engine-routed destinations, `engine.ts` chooses the newest answered guidance
for the requested destination before checking whether its durable carrier
reached a matching session launch. That ordering makes supersession durable:
delivering the winner cannot reveal an older same-destination answer, while
plan, code, and exact-verifier destinations remain independent and a new answer
after delivery remains eligible. The projection uses only event history, so
restart and decision replay agree.
`finalize` and `reconcile` have no producer round, so
`PHASE_SPECS.inputs.answeredGuidance` makes `ab context` their delivery channel
for the latest answer addressed to that phase. On every receiving path,
Build agent environments carry `AB_CONTEXT_DIR`, a workspace-relative directory
under `.ab/`: core phases use their phase name, agent verifiers use
`verify-<step>`, and agent finalize post-steps use `finalize-<step>`. Hydration
replaces only the receiving directory's disposable files. The manifest records
`contextDir`; `materialized` keys are directory-relative, while manifest path
fields remain workspace-relative. Sibling contexts remain readable.

`packages/core/src/cli/context.ts` materializes `$AB_CONTEXT_DIR/guidance.json` with the escalation id and
answer text. For producer and verifier feedback routes, `packages/core/src/kernel/engine.ts`
indexes each guidance-bearing phase start as a durable carrier and pairs only
the latest carrier for an exact phase plus round/attempt with a subsequent
matching `session.started`. An unpaired carrier remains deliverable across
recovery; the matching launch consumes it once without process-local state. A
producer round's feedback is a discriminated union — findings, a
failed verify report, or guidance — and a round may carry none, so a round with
guidance writes no `$AB_CONTEXT_DIR/findings.json`. The receiving skills document their
corresponding input, and `packages/core/src/cli/skill-guidance.integration.test.ts` derives that
requirement from the phase table.

**Finalize publication.** Content-producing `finalize:*` checks or agents
select and commit files locally and leave a clean worktree. `build-runner.ts`
derives the last published head from event facts, rejects a non-descendant
`HEAD`, freezes that SHA, and uses the Forge port for a regular kernel-side push
and exact authoritative readback before checkpointing the new head on `finalize.step-completed`. An unchanged
head is a no-op; Git/Forge failures stay failure-tolerant observations.

**Verify gating.** `packages/core/src/ontology.ts` owns the canonical
`pass | fail | skipped` outcome (only `fail` routes back to implement or
consumes attempts; a skip satisfies one step without being passing
evidence). Four kernel-authored skip sources narrow the configured universe:
post-reconcile policy, clean-restack policy, approved plan selection, and
changed paths.
The engine captures the ordered effective `afterReconcile` policy in
`verify.reconcile-policy-captured` at the action after reconciliation completes,
before verification starts. Log-index replay keeps it scoped to that completion;
subsequent config changes cannot replace it mid-cycle. Historical already-started
cycles without a snapshot retain rerun-all behavior. A later code-review approval
restores ordinary verification. Policy exclusions precede plan/path applicability
and carry `skipCause: "post-reconcile-policy"` plus a setting-specific reason.
The shared dashboard model renders that reason, as does the PR summary.
Excluded steps do not re-verify merged code, so combination-only breakage can
merge; forge requirements and reconcile budgets remain independent.
The clean-restack policy is frozen earlier, in the restack intent itself:
`kernel/clean-restack-policy.ts` resolves `afterCleanRestack` for a
root-targeting leaf's awaiting-landing intent in `BuildRunner.restack`, and
the intent, rewrite and completion all carry it as `cleanRestackPolicy`, so no
gap exists between the restack and the policy capture. While that completion
is the newest code boundary (`cleanRestackPolicyInForce` in
`kernel/verify-stages.ts`), disabled steps skip with
`skipCause: "clean-restack-policy"` before plan/path applicability.
For enabled steps,
`packages/core/src/kernel/plan-verify-selection.ts` resolves an approved plan's front-matter
selection (applied at the planner's `ab done` in `packages/core/src/cli/terminals.ts`,
snapshotted by the engine at approval), and
`packages/core/src/kernel/verify-applicability.ts` matches changed paths against a step's
selectors, resolved by the build runner via `git diff` against the initial
branch-cut base (or the effective base promoted by successful restack/reconcile publication).
This verify-only base is deliberately independent from implementation's
focused review range. All narrowing mechanisms produce the ordinary
queryable skipped outcome; Git failure is infrastructure and fails closed,
never a synthetic skip. Verify escalation routing is also explicit in the
engine: guidance answering an agent verifier's own `ab escalate` returns to the
same step on `verify.started.feedback`, which `ab context` materializes as
`$AB_CONTEXT_DIR/guidance.json`; that cited start remains recoverable before launch, and the
matching `session.started` for the same step and attempt consumes the answer
once. Guidance answering the policy escalation after failed-report exhaustion
instead routes to `implement` and outranks the pending report. A bare retry carries no
feedback.

The dispatcher launch boundary uses `processes/execution-no-progress.ts` to
project clean empty execution streaks through `RepoViewStore` snapshots and
conditionally raise an ordinary setup policy escalation before a fourth launch.

**Launch ownership.** `packages/core/src/cli/dispatch.ts` is the kernel owner and
single-flights supervised build executions per slug within its process. It
publishes effective config into the build artifact namespace, claims the exact
execution-instance lease, then calls the workspace-adjacent `BuildExecution`
capability; it never constructs a `BuildRunner`. The shipped local capability
starts `bin/ab-build-runner.ts` with ignored stdio as a detached POSIX
session/process-group leader. That child immediately scopes its Store handle, discovers
its workspace from durable events, and composes the existing runner. Config and
instance-correlated diagnostics remain build artifacts. Local completion first
reaps the complete inherited process group, escalating group-wide from SIGTERM
through the existing bounded delay to SIGKILL; only then is it a liveness signal
and only then does the kernel release the exact lease. Interactive `ab dispatch` runs the kernel owner in the
private `bin/ab-dispatch-kernel.ts` child;
`dispatch-launcher.ts` freezes the invoking distribution and installed production
dependencies offline under `.autobuild/runtime/`, then starts
`bin/ab-dispatch-generation.ts` using the pinned v1 process contract. It loads
only filesystem/process helpers and never opens a Store. The generation's
frontend, kernel, local runners and agent CLI use one completed immutable root;
`dispatch-runtime-use.ts` protects current/previous/held/live entries during
spawn and pruning. Source guest archives are captured at installation. Source generations deliver
the exact packed source archive; registry generations keep a separate,
digest-validated GitHub release asset matching the cached manifest version,
resolved and atomically cached at first guest use. Local launch remains offline.
Installation provenance uses Bun store/lock evidence across isolated and hoisted
layouts, preserving source/forge markers before staging.
The normalized host archive retains its independent compiler boundary. Guest
archive delivery uses the authenticated provider transport after launcher startup,
keeping HTTP code outside the resident launcher’s eager filesystem/process graph.
`--once`, origin/hosted paths and injected hot dashboard rendering remain direct.
`dispatch-upgrade-target.ts` reads manifest and lock blobs from one authoritative
base snapshot, or rereads the original install pathname when unpinned. Frozen
launcher eligibility selects source mode for a source root sharing the dispatched
repository's Git common directory. `dispatch-upgrade-source.ts` exports exact
commits into private cache staging and fingerprints actual packed contents and
the production-reachable Bun lock closure. Source preparation installs with the
frozen lock and scripts disabled, then publishes through the existing immutable
runtime cache. Neither resolution nor installation changes an operator/build
worktree. Excluded-file commits change observed provenance without adoption.
`dispatch-upgrade-install.ts` stages and validates exact targets;
`dispatch-upgrade-controller.ts` checks immediately and every 60 seconds, suppresses
failed target inputs and publishes durable prepared targets. `dispatch-preflight.ts`
checks target configuration, provider compatibility and actual protocol-write
admission before requesting yield. `dispatch-yield-observer.ts` watches the reduced
upgrade value at a fixed cadence and step limit while the run has a prepared
target, and queues acceptance through the tick serialization.
`dispatch-release-observer.ts` holds the successor's two-read post-yield
observation step and its pause schedule: 25 ms for at most 240 observations,
doubling to 500 ms, never shorter than the last observation.
`kernel/dispatch-upgrade.ts` folds correlated
acceptance, terminal release, takeover, per-execution retirement and completion.
The runtime-owned `dispatch-handoff.ts` reader lets the filesystem-only launcher
supervise overlapping generations without owning Store or config decisions.
Each reader is a fresh process, so it initializes only what its operation uses:
`dispatch-handoff.ts` loads store, reducer and argument modules at first use; a
journal-bound reader opens through `cli/production-store.ts` without
repository configuration, and a local journal reference also avoids the remote
adapter, which HTTP(S) references load when opened; `store/local/capabilities.ts`
loads write validation and the other unused local-store capabilities on first
use, before the write's transaction; and `kernel/reducer-value-index.ts` loads
only the requested module for the indexed reader reducers (`dispatchUpgrade`,
`repositoryReadFacts` and `dispatcherRunFacts`), while any other name loads the
full `REDUCERS` registry on first demand. Both paths build entries with the same
`valueReadEntry`.
A runtime-owned repository-record projection binds the journal transport before
initial spawn and across handoffs, including when later config edits are invalid.
The optional conditional `--read-upgrade` environment extension in
`dispatch-launch-contract.ts` is versioned independently of launch/overlap v1.
The launcher caches only the current successful projection, guard inputs and
pre-read position for each exact runtime/journal/run/lineage/recovery query.
`dispatch-handoff.ts` checks `getRepoChangePosition` before any metadata or
reducer reads on a bound query: unchanged helpers make one request and read zero
event rows, including with cold process/store facades. Changed helpers share one
store handle and attach the earlier position, so concurrent appends invalidate
the following check. Durable handoff selection is separate from local target
identity and rollback-retention guards, which run on every check. Errors clear
conditional state; a separate predecessor-reader cache uses the active run's
journal context when the target cannot load. Old peers keep full v1 responses.
Polling stays at 1 second idle / 250 ms pending, and cached projections still
pass through ordinary child-exit, pending-preflight and recovery handling.
`dispatch-launcher-cadence.ts` paces supervision: while the active run's
durably detected upgrade has no prepared target, failure, request or handoff,
the reader's advisory `preparing` correlation earns 50 ms checks, at most 600
per detection, before the idle cadence resumes. Older readers omit the field
and keep the ordinary cadence; operator shutdown ends any pause.
`dispatch-frontend.ts` acknowledges terminal release only after joining input
and rendering. The old kernel releases repository authority but retains local
execution supervision until completion or the hot policy deadline. Build-log
execution authorization permits expected mixed-version deferral without restart
attention. Accepted authorization also carries the target runtime.
`processes/execution-relaunch.ts` compares immutable identities from existing
boundary facts; local and remote runners finish the phase, record an instance-correlated
relaunch request and clean up. Confirmed teardown records a neutral relaunch
outcome. The current owner's ordinary lease sweep resumes durable work promptly,
including after an ownership gap. Remote captures authorize exact guest runtimes
independently of local retirement, including late attachment after completion.
The existing repository execution digests bound recovery and handoff capture reads
to open executions; multiple historical captures share one read per live build.
Guests detach without losing leases; re-attachment refreshes their archive before
the next phase. Deadline suspension applies only to local runners. `kernel/dispatch-drain-recovery.ts` reconstructs unfinished retirement
after a predecessor dies. Cutover suspends immediately when provider evidence
cannot establish safe overlap. Automatic upgrades can be disabled; targets
without preflight capability require manual restart.

**Automatic runtime rollback.** The filesystem/process-only launcher in
`cli/dispatch-launcher.ts` owns the crash budget, anchored to durable takeover.
`cli/dispatch-crash-budget.ts` counts three failed exits within ten minutes;
`cli/dispatch-launch-contract.ts` negotiates a separate rollback capability while
preserving v1 launch/overlap compatibility. Generation-owned readers expose takeover
and capability evidence. `cli/dispatch-handoff.ts` validates recovery against that
evidence and deposits the idempotent rollback fact after lease acquisition.
`kernel/dispatch-upgrade.ts` reduces lineage holds and historical rollback;
`cli/dispatch-upgrade-controller.ts` clears a hold only after resolving a different
target. `cli/dispatch-runtime-use.ts` transfers reservations to generation-owned
hold retention under the pruning lock. Existing runner leases and decisive-read
deferrals remain the boundary recovery authority.

Local harvest suspends durably before repository lease release on handoff or
clean stop. The next generation resumes eligible native sessions with fresh
logical credentials, or records a reasoned `harvest.session.resume-fallback`
and starts fresh. Orderly suspension spends no recovery attempt; real crashes
retain recovery accounting.
A hosted harvest launch that is still preparing stops at its next boundary, and
teardown joins it before releasing the lease. A harvest that a dispatcher
launches never claims, renews or releases the repository lease on its own
behalf.

The advisory
`dispatcher.upgrade-target-resolved` fact independently retains each run's latest
successful mode/base/SHA observation without clearing failure evidence; repeated
identical observations append nothing. `dispatch-frontend.ts` owns only terminal/Store adapters and
`dispatch-process.ts` owns child supervision. SIGINT, SIGHUP, SIGQUIT, and
SIGTERM restore terminal modes immediately and begin one supervised drain;
persistent frontend and child handlers keep repeated signals graceful until the
kernel child is reaped, after which SIGHUP and SIGTERM are replayed in the
frontend, while a drained SIGQUIT exits 131 rather than dumping core. A
supervised generation returns SIGQUIT through `GENERATION_EXITS.stopped` and
the launcher exits 131. A parent-liveness watch remains the detached-kernel fallback.
The repository record carries constant-size, lease-holder-fenced tick telemetry:
`beginRepoTick` opens the unsafe boundary, and `finishRepoTick` atomically closes
it and appends selected tick facts. Unchanged standing ticket counts and diagnostics do
not publish tick pairs. Changes to those counts or diagnostics, per-tick activity,
recovery from a failed tick, and due attention retries still publish. The last published
diagnostics remain visible while lease-fenced completion telemetry advances
independently of the journal cursor. Successful unchanged ticks append nothing;
queue transitions, activity counters, changed diagnostics, attention resets/retries, and failures
retain their journal evidence. Buffered starts preserve actual `startedAt` for
attention cooldowns; old starts use their envelope time. Liveness reads refresh
the repository record even with an unchanged event cursor, merging matching-run
completion samples with journal ticks. Heartbeat renewal cannot invent progress.
The memory, SQLite, Postgres and remote adapters share this contract, including
no mutation after lease expiry and no partial publication on validation failure.
Repository read failures fail a watch tick and retry on the next iteration;
continuous durably reported failures use the existing five-minute persistent-tick attention.
Watch mode keeps running when both a tick and its failure publication fail,
warning locally with both errors. Failed iterations wait at least the configured
interval or one second, whichever is longer. One bounded in-memory episode
retains the original error, count and observation window; recovery appends a
standalone `dispatcher.tick-failed` diagnostic before the next operational tick.
An unacknowledged diagnostic remains pending and may be duplicated after a lost
response. Reporting never closes a later tick boundary or gates committed
handoff acceptance. Explicit shutdown, supersession and fatal forge publication
still stop the loop. Once mode ends its run after its tick: a durably reported tick
failure records a normal `dispatcher.run-stopped` with exit code 1 and the error
(`DispatchTickFailedError` carries it to `abDispatch`), then rethrows the original
error; an unreported failure, fatal forge publication or fatal ticket preparation
stops abnormally. Stopping before recovery leaves only local warnings for
unreported failures. A tick-failure episode in `kernel/repository-attention.ts`
spans runs, so consecutive one-tick hosted runs still reach the five-minute
persistent-tick attention.

`dispatcherTicketSource` returns a hosted source with its preparation deferred:
`DispatchLoop.prepareTickets` publishes the ticket policy and settles targeted
listing at the first tick boundary, once it succeeds. A transient
(`RemoteUnavailableError`) failure there is an ordinary tick failure;
any other is wrapped as `FatalTicketPreparationError` and stops the run
abnormally with the original error. `abDispatch` scopes the invocation deadline
(`withRemoteRetryDeadline`) so it also bounds client retries.
Failure settlement writes through the fenced backing store without reading the
failed projection. Repository view writes distinguish a committed result from a
subsequent refresh failure, retaining the last complete snapshot while propagating
the read error to the operational caller. Exact metadata confirmation acknowledges
lost finish responses without requiring another projection read or duplicating
boundaries. Every operational tick refreshes facts before routing work. Startup
configuration errors, fatal forge publication errors and lease fencing retain
their existing semantics.

Timeout escalation is held while the matching repository tick observation is open
(with historical `tick-started` journal fallback when no observation exists),
because force-killing the ticket claim before build creation would not be
recoverable. After a build child claims a takeover lease, it reduces one
captured event prefix, retains an eligible local native recovery candidate, and
appends transcriptless reclaimed `session.ended` facts for unrelated open
sessions before `runner.attached` cites that same boundary. Partial closure is
retry-safe; historical orphan-only logs keep their
old projection until an actual takeover records those facts. The supervisor
waits for graceful kernel-child teardown without a force-kill deadline
and projects the same normal, forced, or abnormal result (with available
process/error detail) that the repository run-stopped evidence records. Ordinary
kernel teardown stops and reaps all build groups. Every build-child terminal
path — natural completion, failure, SIGINT/SIGTERM, and parent-watch death —
first starts exactly one detached `bin/ab-process-group-reaper.ts` while the
leader still pins its process-group identity. The helper targets only that
negative group id and applies the same bounded TERM-then-KILL teardown, so it
survives abrupt kernel death. The live local supervisor independently awaits
full-group disappearance before publishing completion and releasing its exact
lease; lease expiry remains the durable recovery fallback. The BuildStore lease
remains the cross-process and workspace-release gate. `packages/core/src/processes/dispatcher.ts`
counts actual schedules, not suppressed polls. Open session history is never a
lock: a legacy dead session may remain open, while an actual takeover closes it
explicitly.

`processes/workspace-preservation.ts` owns the non-destructive fence, immutable
checkpoint and durable receipt ordering shared by the dispatcher's release
paths; merged completion bypasses it (see
[Leaf and reconcile restacking](#leaf-and-reconcile-restacking)). `ports/workspace/commit-preservation.ts` inventories the unpublished
change and restores exact refs or store copies, keeping detached producer objects
separate from the named branch. Provider provisioning and start failures signal
`WorkspaceCleanupRequired`; they cannot delete an existing build checkout.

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
the replacement consumes no infrastructure attempt. A preservation or release
failure is recorded against its build, as an infrastructure failure or janitor
attention, and never stops the dispatcher from advancing other builds.
Work a bounded invocation defers for budget (a provision, or a stopped-sandbox
recovery the Vercel provider admits on a realistic resume estimate rather than
the `recoveryTimeoutMs` ceiling) is noted per tick by `Dispatcher.noteDeferral`,
counted as `provisioningDeferred` or `recoveryDeferred` with one diagnostic line
per build, and carried in `placePending` on the latest-only
`dispatcher.pass-state` fact, which the tick writes once at its end (a bounded
invocation in teardown, through the tick's `teardownWrite` scope under the
cleanup signal): release-only cut-launch leases in `placePending.storeSettlement`,
provider-settlement deferrals in `placePending.settlement`, and carried
provisions, fenced cut launches, recoveries, and continuations in
`placePending.continuations`. On bounded passes (`runBoundedTick`), carried work
runs first in its own place: Place 1 (`store-settlement`) settles carried
release-only cut-launch leases through `settleCutHolder` and queues the released
builds for Place 2; Place 2 (`continuations`, and Place 8 `floor-continuations`
for any remainder) serves carried builds first through `serviceCarriedStart` —
settling a fenced cut holder first, then `attemptDispatchCompletion` for a build
still queued (a first provision the budget gate deferred after a claim), and the
ordinary `sweepBuild` pass otherwise, with the facts it already read and without
the first-claim grace; and Place 3 (`settlement`) serves deferred open-execution
observations first. `serviceDeferredWork` runs only on unbounded ticks
(`runUnboundedTick`), serving carried builds and preparations before settlement
and the janitor. Later places (`settlement`, `recoverDispatches`, and
`admission`) skip what an earlier place already took up. `sweepBuildPass` starts
a conflicted node
that holds its slot with no workspace through `startNodeConflictRunner`, the
helper the cascade's conflict branch also calls, so a node conflict start the
conflict visit deferred is carried like any other; such a never-started
conflict start is exempt from the first-claim grace, and the cascade remains
the only node-reconcile admission path. A resume the deadline cuts short is stopped
or left uncertain, and observation reports a budget deferral as a `running`
observation marked `deferred`.
A launch the work deadline cuts after `DispatchLoop.launchRunner` claimed the
build's execution lease records nothing itself: it throws `LaunchCutByDeadline`
(`processes/launch-cut.ts`) carrying the instance and whether the provider
start was requested, and `launchRunner` re-checks `acceptingBuildLaunches`
immediately before that start. `Dispatcher.startRunner` catches it and runs
`settleCutLaunch`, and `settleCutHolder` does the work through the tick's
teardown scope: it fences a requested start with the owning provider's
`recovery.fence` (passing `{ teardown: true }`, so Vercel bounds the calls by
its operation timeout and the cleanup scope), then releases the exact-holder
lease. What it cannot finish is noted with the cut `instance` and the step
still owed: a release-only cut lease is recorded in
`placePending.storeSettlement` and settled first in Place 1 (`store-settlement`)
on the next bounded invocation through `settleCutHolder`, while a fenced cut
launch is recorded in `placePending.continuations` and settled first in Place 2
(`continuations`) through `serviceCarriedStart` (on an unbounded tick,
`serviceDeferredWork` handles both). Starts are tracked in flight, and bounded
teardown awaits `Dispatcher.settleCutStarts()` as a racer beside provisioning
abandonment, before the repository lease is released; it prints each deferral
line the tick has not reported, and the cut pass's partial summary counts them.
Ticket preparations are carried before `build.created` too (#1431). Intake's
claim loop calls `Dispatcher.prepareTicket`, the one preparation path from the
`intended` append to the first dispatch, tracked as a start in flight. In a
bounded pass `appendIntended` stamps `workDeadlineAt` and the admitted `level`,
which a resumed attempt reuses; `preparationWontFit`
compares the time left with `preparationEstimateMs` (default 30 s), and
`deferPreparation` journals the admission as `intended` with `claimDeferred`
and no tracker call. A preparation the deadline cuts takes `prepareTicket`'s
cut branch instead of `failPreparation`. Both note the attempt through
`notePreparationCarry`, which writes the top-level `tickets` list on
`dispatcher.pass-state` and records the ticket on the active place
(`PassPlaceTracker.carryTicket`). Bounded passes resume carried attempts inside
the floor through `resumeCarriedPreparations` and `resumeCarriedPreparation` —
carried urgent and manual start-answering preparations first in Place 7
(`early-starts`), and carried late start-answering and other carried ticket
preparations in Place 9 (`admission`); unbounded ticks resume them in
`serviceDeferredWork` after carried builds. `resumeCarriedPreparation` re-reads
the ticket, confirms or claims as
the attempt's durable boundaries require (journaling a second `intended` as
the claim-started boundary of a deferred claim), and re-enters `prepareTicket`
with `resume`. It uses `creationReadback`, the readback it shares with
`recoverTicketPreparation`.
Every capacity measurement goes through `measureCapacity`, which adds
`reservedPreparations()` (unresolved, deadline-stamped attempts with no failure
or bounce) to the occupied slots, so a carried admission keeps its slot until
it resolves.
`capacityBuilds` reads the measured builds from the `slotCandidates` duty
query under the dispatcher's slot-rules token (`slotIdleRules` in
`kernel/dispatch-capacity.ts`), then each candidate's record, persisted digest
and facts. An unserved measurement records an idle verdict (`recordSlotIdle`)
for each candidate `slotIdle` finds idle. `withOpenPrBuilds` merges the
`openPr` duty query into `dispatch()`'s measurement while backpressure is
configured or engaged. `openNodeEntries` lists the `node` duty query for
`admitWaitingNodes`; `attemptClaimTiers` keeps its indexed target-ticket lookup
(`targetEntries`) so unrelated nodes add no reads. Ready-ticket dedup uses the shared
per-ticket indexed lookup (`ActiveTicketLookup`, detailed under Contract suites),
independently of the capacity list, which omits idle builds.
Bounded pass scheduling lives in `processes/pass-stages.ts` (pure: the ten
priority-ordered places, floor plan `boundedPassPlan`, `placeHardStop`,
`placeCut`, `placeFirstItemAllowed`, `pendingFirst`/`pendingSuffix`,
`PassPlaceTracker`, `boundPlaceRecords`, and `formatPassPlaces` /
`formatPlaceDeadlineStop`, plus legacy `formatLegacyPassStages` replay
rendering). `Dispatcher.runBoundedTick` divides the pass at `plan.floorAt` into
six pre-floor places (`store-settlement`, `continuations`, `settlement`,
`waits`, `woken`, `due`) and four floor places (`early-starts`,
`floor-continuations`, `admission`, `intake`), wrapping each in `runBoundedPlace`
with `withCallerStage(place, ...)` and gating every per-item loop on
`placeGate`. Between work items (never on an idle pass with zero started items),
`pollMidPassWakes()` performs one constant `getRepoWakeHead` read; when the head
moved, it reads `listBuildsChangedSince(repo, pos, { wake: true })`, resolves
named entries for newly woken builds and their `nodeTargets`, and checks
`RepoViewStore.refreshJournalIfChanged()` (one constant `getRepoHighWater`
check) independently of `feed.builds` so repository wakes arriving before a
build wake in the same interval refresh live `paused`/`intake`/`config` settings
and schedule a full-pass sweep in place. Self-wakes from a finished janitor
visit are suppressed via `janitorFinishedSeq` while still fanning out
`nodeTargets` and promoting continuations. Before `floorAt`, the pre-floor
driver re-enters the highest-priority pre-floor place that received newly woken
work and still has budget; `PassPlaceTracker` merges re-entries into one place
record.
The janitor does not rotate. `processes/pass-state.ts` (pure) owns the unified
`dispatcher.pass-state` fact: `planJanitorSelection` splits the pass's visit
order into `wokenOrder` (carried `placePending.woken` first, then newly woken
builds and `nodeTargets` sorted by `BuildDigest.priority` while preserving wake
arrival order within each priority tier, served in
Place 5 `woken`) and `dueOrder` (pending, due, safety polls, owed sweep
expansion, then retries last, served in Place 6 `due`) and decides full passes
and the backstop; `nextPassState` emits canonical state with `placePending`,
`waitsCheckedAt`, and top-level `tickets`/`parked`/`starts` (never emitting
retired `deferred`, `cursors`, or `owed`); `loadedPassState` and `seedPassState`
migrate legacy `dispatcher.work-deferred` and legacy `pass-state.{deferred, owed}`
once and drop retired cursors. Before any place reads digests,
`Dispatcher.readWakes` reads the wake head (`getRepoWakeHead`), the feed past
the watermark when the head moved (`listBuildsChangedSince`), and the due index
(`listWorkBuilds({ dueBy })`, caching lease-due slugs in `tickLeaseDue` for the
pass's initial timestamp), and calls `RepoViewStore.noteChanged` for every slug
they name. Sweep discovery shares one work-index expansion across the pass.
`janitorVisit` reports each build `finished` or `retry`, and `persistPassState`
writes the next state once a pass, only when it changed, through `writeHint`;
`ab dispatch --once` calls it in bounded teardown, after the starts settle. For
a hosted source each started visit also runs the identity duty (`identityNeed`):
it projects an open hosted build's canonical identity once in its life or
releases a completed one, and a projection that cannot finish downgrades the
visit to `retry`. The pass state's `identity` records the coverage key, and
`covered` once a sweep drained under it; `planJanitorSelection` forces a sweep
while it is missing. Each named entry acted on passes the memoized
mixed-version check. Place 3 (`settlement`) uses the `execution` duty filter,
Place 4 (`waits`) uses the `ticketWait` filter gated by `waitsCheckedAt` on
`ticketScanIntervalSeconds`, and Place 9 (`admission`) uses the `node` filter
for open nodes. Continuations, store-settlement, and waiting-leaf admission
discover named candidates from wakes, due builds, pending/retry visits, sweep
obligations, `placePending` carries, freshly settled executions, and changes
made earlier in the pass. Entries are read by name through the view and
invalidated after writes; discovery never caches eligibility. Hand-backs in
Place 3 resolve only repository-fact `build:` identities, with zero reads when
empty. Cold/reset/repository-wake passes, owed sweeps, backstops, and
unavailable wake reads expand the work index (respecting an owed sweep's suffix);
explicit startup resume expands it regardless of the watermark. Janitor alone
advances the sweep. Outstanding dispatch boundaries, pending wait requests and
first-claim grace, configuration-repair retries, and capacity waiters retain
named pending work across fresh dispatcher invocations. Normal idle passes with
zero started items read zero event rows, make zero mid-pass wake reads, and read
no unrelated parked digest or facts. `RepoViewStore.refresh` refreshes
repository facts and starts a lazy epoch, invalidating named entries and listing
validity without build discovery. Janitor resolves named wake, due,
pending/retry, locally changed, and due safety identities, including a terminal
child's node fan-out. Full discovery seeds the safety schedule for every
nonterminal build; targeted passes preserve absent future entries and retire
only confirmed ineligible entries. Overflow owes a sweep. Whole-pass read
budgets cover fresh processes, including refresh, idle passes, and mid-pass wake
polling. Each place checks builds it acts on with `versionDeferred`, sharing the
same memo. `pass.summary()` closes a place still in flight as stopped by the
deadline; bounded teardown in `cli/dispatch.ts` prints it and closes the open
tick boundary with `counters.places` under the cleanup scope. Those advisory
writes race beside provisioning abandonment and execution teardown, so a stalled
one never postpones them.
The janitor's per-operation cost (#1481) lives in `processes/janitor-meter.ts`:
`JanitorPassMeter.visit` runs each build's visit in an `AsyncLocalStorage`
scope, `enterJanitorOperation` partitions its time, and counting proxies
(`meterPort`, `meterExec`, `meterForge`) charge port calls to the current
operation — the `RepoViewStore` backing store, the workspace provider, the
ticket source, exec and the forge (wire requests through the dispatcher's
request observer when the adapter reports them). `DispatchSession` meters its
shared handles once with `meterDispatchHandles`, so its settlement callback and
the Dispatcher count through the same proxies. The pass aggregate becomes the
tick report's `janitor`; `persistJanitorVisits` deposits the per-build samples
as one retention-managed `dispatcher-janitor-visits` repository artifact, and
`processes/janitor-visits.ts` renders and reads them for `ab build status`.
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

**Store authority.** `packages/core/src/store/build-scope.ts` wraps every adapter with one
build's authority. Own-build record/event/artifact/lease/subscription calls
delegate; foreign-build, collection/admin, close, and repository-journal calls
raise `BuildScopeError`. The shared Store suite applies these checks to memory,
SQLite, and remote clients, while HTTP token scope remains defense in depth.

**Live configuration.** `packages/core/src/config/live.ts` owns the running dispatcher's
immutable last-valid main-checkout snapshot (`autobuild.toml` layered with
`.autobuild/local.toml` through `config/local.ts`), exhaustive hot/restart field
classification, and eager role resolver. The watch loop refreshes it before
each tick and publishes the exact accepted TOML and the composed effective JSON
atomically with a run-correlated `dispatcher.config-reloaded` repository fact
before making the snapshot visible. Startup similarly publishes the effective
artifact before the first tick. Missing, unreadable, malformed, and
routing-invalid candidates retain that snapshot with a durable deduplicated
operator notice; restoring a valid file resumes ordinary reload. Dispatcher
ticks and build/harvest actions capture one snapshot at their own boundary; the
dashboard validates and projects only the referenced effective artifact, so an in-progress
turn or command is never interrupted. Scoped phase CLI processes retain their
separate build-worktree config boundary. Startup-built plugin, forge, ticket,
and workspace adapter fields stay pinned; changed values are durable restart
notices rather than partial adapter swaps. `--once` retains static startup
configuration.

Lease sweeps in `processes/dispatcher.ts` retain at most 128 parsed build
effective-config pins in deterministic LRU order. Each sweep probes
`BuildStore.getLatestArtifactMeta` (one latest metadata row, no blob or revision
listing) before reuse; artifact-only revision changes force a full reread.
Current facts, live deployment settings and cycle captures are composed afresh.
Errors invalidate reuse and retain diagnostic/refusal and repair behavior.
Launch, resume and merge boundaries still read fresh artifacts. Restart,
eviction and adapters lacking metadata support preserve decisions with full
reads. Remote clients remember explicit unsupported-route/operation responses
per client and fall back to full artifact reads, never event replay.

`config/pipeline-source.ts` strictly reads the runner's execution checkout.
`processes/verify-cycle-config.ts` deposits immutable cycle config and checks
build-owned identity and source ancestry at settled stage boundaries. Typed
`verify.config-captured` and `verify.config-superseded` facts advance the result
boundary in the reducer and log index, independently of reconcile identity.
The advisory `pipeline.settled` fact records that the engine reached a leaf's
`wait awaiting-pr`. Leaf slots (SPEC §12 "What holds a slot") are durable
facts: the build reducer folds `slotAdmittedSeq` (`build.created`, or the
advisory `slot.admitted` the dispatcher's `leafAdmission` appends with
`appendIfCurrent` before any lease, provisioning or launch) and
`slotReleasedSeq` (`pipeline.settled`, an answer closing an open escalation
or a `wait.ended` while the build is not carried, `build.paused`).
`kernel/dispatch-capacity.ts`'s `leafHoldsSlot` holds a leaf admitted since
its last release that does not wait on the outside world (`leafOutsideWait`:
blocked, an acknowledged pause, a pending `revise-spec`, or a finished
pipeline with no epilogue work due), or whose only wait is open escalations
that `escalationCarried` (`kernel/verify-stage-state.ts`) carries: (A) a
verify stage member's question while another member runs, the engine's stage
exemption; (E) an open execution whose launch record precedes it, with no launch
failure or refusal between them; (L) a launch
record newer than the latest `execution.started`, launch failure and open
`execution-no-progress` refusal; or (B) an execution older than the earliest
open raise. Apart from (L)'s refusal, which the progress guard raises in place
of a launch, only (A) looks at escalations.
The answer fold applies the same predicate. Runner liveness never enters; only
launch records and execution facts do. Every other leaf without a slot
requests one, `resume` unless an epilogue reason names another.
`leafAdmission` admits a leaf that holds its slot at once, appending
`slot.admitted {}` as its launch record unless one is in flight or a live
lease will refuse the launch; it neither gates nor records for a leaf that
still waits on the outside world or acknowledges a pause or abort.
Node slots use the same seqs. The dispatcher's `nodeAdmission` appends
`slot.admitted {request, need}` before provisioning, where `need` is the
runner need's key from `nodeRunnerNeeds` (an active restack, a measurement, a
proposal or an integration cycle); the reducer keeps it as `slotAdmittedNeed`.
`nodeHoldsSlot` holds a node admitted since its last release, not waiting on
the outside world (`nodeOutsideWait`), whose admitted need is still current, so
finished work releases the slot with no write and a workspace, lease or
provisioning marker never counts. `nodeAdmission` admits a holder at once and
sends every other request (`nodeSlotNeed`) through the same tiers as leaves;
`nodeRunnerWork` finds holders whose runner must be relaunched. The version
transition is `legacyNodeRunner`: a node runner an older dispatcher launched
without an admission counts as holding its slot, and
`adoptLegacyNodeRunners` records its admission once. Node admission counts
every slot holder.
Reopening a settled leaf (SPEC §15.7) spans the same seams. The shared
`cli/build-control.ts` control appends the human `build.reopened` and, for a
spec, publishes the kernel's operator `spec.revised`; `ab reopen` and the
`builds.reopen` tool call it. `kernel/reopen.ts` holds the reduced-state
predicates the control's refusals, the engine's `awaiting-spec` park, capacity's
`reopen` slot request, landing readiness, `ab context` (`reopen.json`) and the
status surfaces share. The log index's `codeRestartSeq` is the code half's
restart boundary, so the engine re-runs implement, review, verify and finalize
without special cases, and the terminal guard lets the re-run finalize and
verify attempts complete again.
Slot admission order (SPEC §12) is arithmetic in `kernel/dispatch-capacity.ts`:
waiting entries carry the build's level (`buildPriority` over the reduced
`priority` and `priorityLevel` that `build.created` and `build.priority-set`
set), `startClaimDemand` counts pending start requests by tier (`startTierOf`),
`reservedAhead` counts, ahead of a waiter at one level, the manual requests and
every higher level's waiters, start requests and the latest admission scan's
claim demand (`urgentWaiting`, `highWaiting`, `normalWaiting`, read by
`claimDemand`), `intakeCapacity` gives each level's ordinary claims its own
budget, and `startCapacity` gives each start tier its own. The dispatcher's
`leafAdmission`, `nodeAdmission` and proposer admission defer a non-urgent
waiter that fits while claims can run and a higher-level claim can exist
(`higherClaimsPossible`); `dispatch` forces that tick's admission scan once per
deferral key, and `admitDeferredParked` retries the deferred admissions only
after the scan decided claims at every level: a leaf
through the build sweep, a node reconcile through `cascadeNode`, any other node
need through `admitNode`, and a proposal through `admitProposers`.
A bounded pass carries the leaf deferrals whose retry did not run (#1435).
`leafAdmission` records each deferred leaf in `pendingParkedRetries`, and keeps
the latest deferring measurement's occupancy as a witness (`witnessOf`): the
repository change position read once before the first such measurement, the
holders, the waiters with their levels, and the nodes `nodeSlotTimeDependent`
names, the only node slot states that read a clock or a lease.
`finalizeParkedCarries` runs once per pass, from `tick()` or from bounded
teardown's `settleCutStarts`. It moves what remains into top-level `parked` on
`dispatcher.pass-state`, names it on the intake place record
(`PassPlaceTracker.carriedAdmission`) and adds one deferred-diagnostics line
per leaf. The next bounded pass loads the entry, closes the admission boundary
for those slugs in `slotAdmission`, and `serviceCarriedAdmissions` in Place 9
(`admission`) rebuilds occupancy from the witness plus one
`listBuildsChangedSince` call, reading each witness, changed and carried
slug's record, digest and facts (`buildEntry`, `capacityBuildOf`) by slug. It then sweeps each carried
leaf, highest level first, with that occupancy passed to `leafAdmission` as
`measured`; `admitWaitingLeaves` skips it through `tickPrioritized`. Without a
usable witness the carried leaf keeps only its closed boundary for
`admitWaitingLeaves`'s ordinary visit. Every parked admission a place decides is
recorded through `PassPlaceTracker.admission` as `admitted` or `deferred`. The
in-memory record is uncapped; `boundPlaceRecords` bounds the durable copy to
1000 per place with `admissionsOmitted`.
Ticket waits (SPEC §11) span four seams. `cli/terminals.ts` (`waitOn`, routed
as `ab wait-on`) appends the agent's terminal `wait.requested`; the build
digest marks it pending. Place 4 (`waits`, or `leaseSweep` in an unbounded pass)
validates a pending request against the ticket source, adds `blockedBy`, and
appends `wait.entered` or `wait.refused`. `kernel/ticket-wait.ts` holds the
reduced-state predicates the engine, capacity, `ab context` and `ab build status`
share: a pending request decides `wait ticket-wait`, an entered wait parks the
leaf without a slot, and an ended one requests a `resume` slot. The digest's
`ticketWait` names each open wait; Place 4 (`waits`) checks them on the
`ticketScanIntervalSeconds` cadence (`waitsCheckedAt`, independent of
`acceptNewWork`) from `listWorkBuilds({ ticketWait: true })` with one batched
`dependencyStates` read: all completed appends `wait.ended {cause: automatic}`,
and a rejected or deleted ticket raises `policy/wait-unresolvable`, which the
reducer reads as the wait's end (`ticketWaitRelease` decides). An implement declaration
publishes first: `waitOn` pushes locally before the fact, or deposits
`publication.requested {operation: wait}` that `cli/publication-settlement.ts`
completes with `wait.published`; `serviceWaitRequest` enters the wait only
after that. `waitResumeRestackCycle` in the same module is the engine's
wait-resume restack predicate, decided ahead of the plan and code loops against
`leafBaseInUse` (`kernel/leaf-restack-state.ts`), which target observation
shares. `waitResumeReverifies` and `cleanWaitResumeCompletion` decide which
resumed completions open a new verify cycle (see "Leaf and reconcile restacking").
The runner's `restack()` replays published work through the guarded
automatic restack, fast-forwards an unpublished branch that has no commits the
target lacks and no uncommitted tracked changes (`advanceWaitResume`,
`restack.advanced`) and otherwise fails without discarding local work, and first supersedes a reconcile occurrence whose session
waited (`supersedeReconcile`, `reconcile.superseded`).
The runner refreshes after workspace mutation and before constructing members;
concurrent siblings settle before another stage is selected. Recovery and
readiness compose live deployment settings onto the captured artifact revision.
`kernel/plan-verify-selection.ts` keeps strict plan deposit validation separate
from runtime drift resolution: unknown approved names select all optional steps
and an explicit engine action deposits a deduplicated observation.

**Harvest.** The dispatcher owns the threshold trigger and starts runs
fire-and-forget; `packages/core/src/processes/harvest.ts` is the deterministic core (scan,
source-aware originating-ticket lifecycle projection, filing-time blocker
resolution, occurrence identity, and the exhaustion partition),
`harvest-runner.ts` executes the staged workflow under the heartbeated
repository lease, records declared/derived blocker provenance, and
`packages/core/src/kernel/harvest.ts` reduces runs, claims, recovery history, and the
committed ledger with ordered parked/exhaustion/open selectors. Its pure
creation selectors pair reservation/filing facts, bound unmatched keys to
active runs, and conservatively union reservations first seen between the
repository snapshots bracketing a ready listing. `packages/core/src/processes/dispatcher.ts`
correlates those keys before dependency reads or claims, retaining queue depth
and emitting creation-specific tick diagnostics. The recovery
invariants are SPEC §12; the mechanics live in the reducer and its tests.

**Ticket sources.** `packages/core/src/ports/tickets/`. `listReady` is an explicit
partial-listing seam: individually malformed records come back as
diagnostics (surfaced by the dispatcher's tick report and `ab ticket list`
stderr) while tracker-wide invariant violations stay fatal — one broken
ticket never blocks unrelated dispatch, but nothing that could permit double
dispatch is tolerated. `Ticket.creationKey` is the optional stable external
create/adoption correlation, distinct from `Ticket.ref.id`; Linear projects its
issue UUID and file/fake preserve their idempotency metadata through create,
adoption, get, and list paths. Legacy/plugin tickets may omit it and dispatch
unchanged. The ticket-source port optionally exposes `listPage(criteria, page)` for paged operator reads, with completion filters (`ports/tickets/completion.ts`) for sources declaring `completionPaging`. PostgreSQL counts matches and applies SQL LIMIT/OFFSET, answering completion filters with at most two range scans over its completion index (a count and a window), each stopping at 5,001 rows, and refusing a state and range over 5,000 tickets; the remote hosted client forwards pages over the `list-page` ticket operation; other sources retain exhaustive-read slicing. CLI and dispatcher reads stay exhaustive. The optional `search(query)` serves `tickets.search` and `ab ticket search`; PostgreSQL answers it with one keyset-paged bounded statement, the remote hosted client forwards it over the `search` ticket operation, and the Linear source answers it with one team-filtered GraphQL `issues` request per page; the GitHub source answers it with one GitHub issue-search request per page on GitHub's separate search quota; `ports/tickets/search.ts` holds the shared matcher and cursor pager, the `TicketSearchUnsupported` refusal for sources without it, and `searchTickets`, the caller entry point. See [ticket source contract](ticket-sources.md#writing-your-own).

The `github` source spans four modules. `ports/tickets/github.ts` is the
adapter: REST over the forge's `GitHubRequest` transport and credential order,
plus display-only state counts (one GraphQL request, and one more per
further page of 100 `autobuild:` labels) and the bounded
`last: 100` timeline read that decides whether a reopened issue's state label
is stale. `ports/tickets/github-issues.ts` holds the pure mapping: issue to
state through `autobuild:` labels and closing reasons, state to write, issue
ids, the creation-key body marker, `autobuild-link:` link labels, and kind
and target through the exact `node` label and `parent_issue_url`. The adapter
resolves a target from the child's local parent, reading that parent's label
from the listing batch or one conditional read, and implements
`listTargeting` from the node's side through its paginated sub-issue list.
`ports/tickets/github-validators.ts` keeps conditional-request validators and
reopen verdicts, one atomically written file per entry under
`<localStateRoot>/github-tickets/<owner>/<repo>/validators/`, evicted after 7
days unused; without a local state root it uses the in-memory store.
`ports/tickets/github-fake.ts` is the in-memory GitHub API that the shared
contract suite and the budget tests run against. The source holds no BuildStore
handle; assets use the generic BuildStore path.

**Workspace, execution, and review base selection.**
`packages/core/src/ports/workspace/create.ts` resolves `[workspace].provider` against the
builtin-plus-plugin registry once during production wiring and pairs it with a
`BuildExecution` capability. A provider-supplied capability substitutes at
that seam; otherwise the shipped local subprocess capability is used. The builtin stays
store-root-aware; selected plugin factories receive their nested config,
environment, and absolute repository root. `WorkspaceHandle.ref` remains a
provider identifier, `path` is absolute inside the execution environment, and
optional `localPath` explicitly identifies dispatcher reachability. Local Forge
operations fall back to the main checkout when `localPath` is absent.
`packages/core/src/ports/workspace/git-worktree.ts` chooses between those
candidates on canonical paths, so build worktrees never sit inside the
checkout's package ancestry, validates the choice before each fresh provision
(`WorktreeIsolationError` otherwise), and adopts legacy in-checkout
registrations in place. It selects the branch-cut base once
at first creation, fetching into a build-scoped private ref; re-provisioning
resumes at the branch tip, so the first provisioning fact remains immutable
original provenance. Both providers record the verified checked-out commit as
that base: the worktree's HEAD after creation, and for `vercel-sandbox.ts` the
guest's HEAD and build branch read back after a fresh checkout or a reuse of a
completed sandbox. A remote workspace lost before its branch is published
can be freshly cut again; the latest `remote` or `local` provisioning base is
the fallback review boundary, while `existing` facts only describe resumes.
Each implementation terminal in `packages/core/src/cli/terminals.ts` records
its proven contribution boundary verbatim: the projected implementation/replay
base, falling back to the latest fresh cut. Branch-cut target sampling remains
separate from review provenance. The immutable boundary must belong to HEAD's
history; missing or invalid provenance fails before publication or notes deposit.
A HEAD equal to that base is an empty contribution: the terminal records an
agent `implement` escalation naming both SHAs as the session's terminal, with no
push, notes deposit, completion or publication request.
There is no review-time target fetch or destination merge-base. Successful leaf
rewrite facts project `targetBase..headSha` for context, review and agent verify
steps without changing historical ranges. Node cycles retain separate semantics.
Reconcile's execution-time target refresh remains a separate boundary.

The builtin `vercel-sandbox` adapter provisions an exact GitHub revision into a
fixed guest path. Fresh-environment bootstrap scrubs clone authority, installs
and verifies pinned Bun, serially runs repository-declared named system
provisioning through `sh -c` with provider root authority, installs the running
Autobuild distribution and repository dependencies, and only then writes the
readiness marker. Thus marked environments run the list once, while every new
replacement generation reproduces it before `[commands].setup` or any phase.
Step failures retain command/status/stdout/stderr, leave no marker, and flow
through durable `infrastructure.failed`, its bounded retry budget, shared status
and dashboard projection, and setup-targeted escalation; nested cleanup failure
does not erase the original diagnostic. Readiness uses the same bootstrap helper
in an always-deleted temporary sandbox and reports declared step names before
guest setup checks. The adapter then starts the same private build child with
environment supervision. Local children carry a positive parent PID and retain their
watchdog/process-group reaper; remote children cannot see a meaningful host PID,
so the detached SDK command plus VM stop owns full teardown. Scoped Store facts
are the only state channel. Remote terminals append `publication.requested` and
park. Only confirmed VM teardown plus execution-lease release permits the local
supervisor to use the provider's exact SHA/branch publication capability; a
rejected/uncertain executor completion leaves the request pending. Recovery from
supervisor loss applies the same gate: observing guest exit must stop the entire
sandbox before returning terminal evidence. Stop failure retains the open
execution and its lease for retry. The supervisor
verifies the remote head and records the ordinary completion; PR API operations
remain on the dispatcher. A failed finalize post-step publication records the
ordinary failure-tolerant step outcome and follow-up observation rather than
wedging the green build. Every guest launch first reasserts the normal
receive-pack-free network policy, so even a failed publication-policy restore
fails closed before setup or plugin code runs. Normal VM sessions never receive
Forge credentials.

**Forge readiness.** `ports/forge/readiness.ts` owns the portable check inventory,
classification, plugin fallback, and formatting; `github-readiness.ts` performs
read-only settings/policy inspection, keeping incomplete evidence unknown. Host
init validation invokes the configured registry forge outside guest probes.
Dispatch inspects after acquiring its repository lease and writes validated
`dispatcher.forge-readiness-failed` facts once per run/check for known hard
failures. `archive-refs` is a recommendation; historical facts naming it still
decode. `kernel/dispatch-status.ts` retains their typed collection across ticks
and reloads; the independent frontend and operator query project the same warnings.
`ab watch` follows these repository attention events for external orchestrators.
See [setup](setup.md#forge-readiness) for requirements and access guidance.

**Forge credentials.** `packages/core/src/ports/forge/github-transport.ts` owns the
REST transport seam and credential resolution for the builtin GitHub forge:
`GITHUB_TOKEN`, then `GH_TOKEN`, then the gh CLI's stored login read through
`gh auth token --hostname github.com` under a bounded deadline. A transport resolves
lazily on its first request and asks its resolver again at most once per bounded
interval — after a miss, or after a `401` past that interval (a rotated login) — so a
miss is never frozen into anonymous access and nothing is re-probed per request. Nothing is probed at construction time; a request that had to
go out anonymously carries the miss reason (gh missing, not logged in to github.com,
timed out) in its error, in every process that holds a forge. Origin-mode dispatch — and therefore the hosted
dispatcher — requires an exported token before any side effect and never consults gh:
a checkout-less host has neither gh nor a keyring, and `vercel-sandbox` publication
injects that same token.

**Vercel operator sandbox lifecycle (#1246).** `vercel-sandbox.ts` implements
`open`/`status`/`close`/`refresh` with provisioning state in the guest under
`VERCEL_OPERATOR_PROVISION_DIR` (`host` heartbeat, stage scripts, `tail.sh`,
`pid`, `log`, `failed`), classified by one read-only probe in which a `failed`
record outranks the marker. The host phase runs as a background attempt that
the hosted service keeps alive through its `background` seam (Next's
`after()` in `web/runtime.ts`); the tail runs detached. Sandboxes use the
`idleMinutes` provider timeout and `sandboxHandle` extends it per tool call.
The service (`operator/sandbox.ts`) settles outcomes through `settleOnce` and
`recordFailure`, both bounded loops over the store's `appendRepoIfCurrent`.

**Hosted sandbox lifetime.** `createHostedOperatorSandboxService` owns its default
local scratch root and removes it on construction failure or asynchronous,
idempotent `dispose()`. Explicit caller scratch remains caller-owned. Disposal
cleans local composition resources, independently of durable remote sandbox
`release`. The hosted service's `OperatorSandboxResolver`
(`packages/core/src/operator/sandbox-resolver.ts`) owns every backend it
composes: it caches one per repository, effective-config revision and
credential key, and disposes a superseded one on replacement. The operator
archive handler reuses that cached backend and no longer disposes per request;
a static backend retains its caller's lifetime. Distribution packing likewise protects both temporary roots
from allocation onward and awaits both cleanup attempts before returning bytes
or reporting failure.

**Stable build identity.** The forge merge seam accepts optional build identity at operation time. Both
built-in adapters preserve their squash message and normalize a final
`Autobuild-Build: <slug>` trailer through `packages/core/src/kernel/build-identity.ts`. The GitHub
adapter derives the squash headline/body from the PR and the repository's
`squash_merge_commit_title` and `squash_merge_commit_message` settings
(`packages/core/src/ports/forge/github-squash-message.ts`), all read over REST;
GraphQL carries only the native enable and disable mutations. The transport
wrapper classifies a GraphQL 403 that says GraphQL is unavailable (Claude Code's
GitHub proxy) as `GitHubGraphQLUnavailable`, after the shared rate-limit and
transient classification and never as a `ForgeFailure`. Each `GitHubForge`
instance memoizes availability: one read-only `rateLimit` probe decides it, and
a refusal suppresses GraphQL for `GITHUB_GRAPHQL_RECHECK_MS` (30 minutes). With
GraphQL unavailable, `setAutoMerge` routes a gated root leaf to `polling` or,
when GitHub exposes a merge queue over REST, `human-merge`; the dispatcher
records `landing.polling-selected` or `landing.human-merge-required`, squashes a
clear PR through `squashMerge` with `requireClearState`, and settles when GitHub
refuses that merge. A current polling fact lets a quiet tick answer from the
poll's PR read alone. The janitor
maintains native request message freshness after acknowledgement. A matching
request costs the PR representation the poll already read plus one conditional
repository read shared by every build in the tick; a PR's commit messages are
read once per commit set. It needs no extra consent or pipeline read and no
merge-queue read; full gate inspection, including the queue check, and
refreshed durable consent/engine eligibility precede any repair. Comparison
normalizes line endings and tolerates provider trimming of surrounding
headline whitespace and trailing body whitespace while preserving the
headline, body content, and squash method.
On the same poll of a finished, open leaf, `checkPr` reads forge CI at the PR's
live head through the optional `inspectHeadChecks` capability (GitHub: two
ETag-conditional REST reads) and compares it with the reduced `ciFailure`
already in hand, appending advisory `pr.checks-failed` or `pr.checks-cleared`
only on a transition; an unchanged head reads no store rows. A read failure is
unknown CI, never a janitor failure. `packages/core/src/kernel/forge-checks.ts`
holds the pure classification, the failing-set digest and `currentCiFailure`,
the selector every status surface and the attention predicates read.
`packages/core/src/kernel/issue-keywords.ts` composes a build's sealed issue
links into `Closes #N` / `Refs #N` lines, neutralizes closing keywords aimed at
`refs` issues, and places the keyword paragraph before the trailer block; a
`closesIssues` adapter uses it for the PR title and body, the landing writes and
the freshness comparison alike.
`packages/core/src/kernel/node-issue-links.ts` owns a node's issue-link set:
the dispatcher records each landed child's contribution on its node as
`node.issue-links-recorded` before the child completes, the build reducer folds
them per issue into a union, and the node's set merges its own effective links
with that union. A node's PR body is synced to the set (refs-only into a parent
node) through the optional `Forge.updatePrIssueLinks` when its
`node.issue-links-published` readback differs, and a root node's is refreshed
again by `landIntegrationRoot` before any merge request. A leaf aimed at a node
opens its PR with refs-only lines (`prIssueLinksForForge`) and lands with none.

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

Optional `Forge.readCommitMessage` and `Forge.containsBuild` capabilities expose
actual merged messages and exact trailer presence in reachable branch history.
The janitor records optional `pr.merged.buildTrailerPresent` for normal and abort
cleanup observations. Unsupported or failed inspection leaves evidence unknown;
a read failure also records an observation without preventing completion. Old
logs need no migration and keep the same status and presentation.

GitHub merge queues ignore squash-message overrides. Native enable, repair and
the guarded direct squash read the base's effective branch rules over REST
(`rules/branches/{branch}`, including organization rules) and treat a
`merge_queue` rule as a queue; a quiet poll of an already matching request reads
no rules. The base comes from the REST PR representation and must equal the
build's base branch: a retargeted PR defers native enable and refuses the
direct squash rather than following the new base.
Kernel auto-merge therefore
returns an actionable `unproven-gate-state` deferral for queue-protected bases,
or, with GraphQL unavailable, settles the landing as awaiting a human merge; it
never bypasses the queue. Human queue merges still settle normally with
inspected trailer evidence when available. Expected-head guards and recurring
polls bound native message freshness, but cannot prevent a push and automatic
merge from both completing between polls.

**Agent runtimes.** `packages/core/src/ports/runner/`: `runtime.ts` (capability-carrying
registry plus boundary validation), `routing.ts` (eager role resolver),
`production.ts` (shipped Claude/Codex/Pi/Antigravity registrations), `codex.ts` (direct
Codex `exec --json` subprocess protocol with native thread resume), `antigravity.ts`
(direct `agy` stream-json subprocess, `--conversation` native resume, no
one-shot), `pi.ts` and
`pi-rpc.ts` (the local pi CLI prerequisite/auth probe and long-lived headless
RPC protocol, minimum version 0.84.3), `one-shot.ts` (optional tool-free
non-phase completions — slug naming via `packages/core/src/cli/dispatch.ts`, skill-conflict
proposals via `packages/core/src/cli/upgrade-agent.ts`), `provider-error.ts` (positive-only
permanent-failure classifier), and `session-env.ts` (per-turn environment merge
that fronts `bin/agent/ab` on `PATH`). The pi CLI owns its login and model
catalog; the shipped bridge limits tools and refreshes each turn's subprocess
environment without writing session state into the workspace. Adapters own
native error extraction; processes own durable failure policy — transcript
deposition is attempted, and a turn's typed terminal always beats a late failure
signal. An oversized transcript deposition after a successful durable terminal
preserves that terminal without failing or retrying the completed phase; without
a terminal, the oversized write parks the phase as described below.

**Plugin bootstrap and CLI composition.** `packages/core/src/plugins/load.ts` resolves
repository-path modules from the config-bearing root and bare packages from an
explicit package root (defaulting to that same root), validates each default
manifest/API range, and atomically registers normalized factories, provenance,
ticket credential metadata, and optional contract descriptors before production
wiring or the first dispatch tick. Its structured single-module attempt feeds
two policies: `loadPlugins` remains fail-fast for dispatch, while
`diagnosePlugins` collects ordered failures and retains later healthy
registrations for `ab plugin doctor`. `packages/core/src/cli/plugin.ts` owns the sessionless
list/doctor/test grammar and live gate; `packages/core/src/plugins/contract-entry.ts` reloads
one selected registration inside a real `bun test` process and registers exactly
one unchanged port suite.

`packages/core/src/ports/forge/create.ts` resolves the root `forge` selector, constructs the
shipped GitHub or local-git adapter, or lazily invokes a registered plugin
factory, and preserves the returned adapter's optional capabilities. The
local-git adapter in `packages/core/src/ports/forge/local-git.ts` stores versioned JSON PR
records as blobs behind private `refs/autobuild/local-git/` refs in the shared
Git database. It computes mergeability with `git merge-tree`, leaves the build
branch reachable, and merges a guarded single-parent squash locally. Immediately
before offering an ungated merge candidate, `git var GIT_AUTHOR_IDENT` and
`git var GIT_COMMITTER_IDENT` prove that ordinary Git identity resolution can
succeed; a failure becomes a reason-bearing, retryable consent deferral. The
`git commit-tree` seam inherits that resolved identity without injecting an
Autobuild author or committer, while `-c commit.gpgSign=false` keeps the merge
unsigned. For a checked-out base, dry-run and real
`git read-tree -m -u <old> <merged>` calls
let Git carry forward non-overlapping operator changes and report colliding
paths. The pending merge precedes the guarded ref update; a later poll retries
the same two-tree checkout transition across the crash window and observes the
PR as merged only after synchronization succeeds. Forge-native base snapshotting lets
it pin the current local base without `origin`, while capability-less adapters
retain the legacy private-ref fetch path. Dispatch constructs one
selected adapter before opening the store and threads it through runners,
epilogue, and janitor work. Scoped `packages/core/src/cli/binary.ts` processes independently
load immutable config and repository-path plugins from the build worktree, use
`resolveMainRepo` to locate the consuming checkout only for bare-package lookup,
and resolve the same adapter name for phase terminal plumbing. This keeps
package availability independent of local-store/worktree placement without
redirecting branch-owned plugin source or factory `repoRoot` away from the
worktree. `packages/core/src/ports/workspace/create.ts` similarly resolves
`[workspace].provider`, retaining host-owned git-worktree construction while
passing plugin config, environment, and repository root to registered
factories. Ticket-source selection is registry-backed in
`packages/core/src/ports/tickets/create.ts`; dispatch and sessionless `ab ticket` commands
load plugins before constructing it.

`packages/core/src/plugins/runtimes.ts` invokes plugin runtime factories in registration
order, validates their capability-bearing registrations, and returns one fresh
registry containing builtins and plugins. Dispatch performs that composition
before eager role resolution and shares the result with build, harvest, and
slug routing. Upgrade performs the same composition lazily at its first merge
conflict.

`packages/core/src/cli/repo-state.ts` owns repository identity and store precedence
(`--store` > `AB_STORE` > `[store] url` > `.autobuild/`), and supplies the two
build worktree candidates: the state tree's `worktrees/` and a per-checkout
root under the host state home; `packages/core/src/cli/store-opening.ts` is the
production store composition boundary shared by finite sessionless queries and
phase sessions. Its shared scoping primitive preserves remote token composition
and adds local ambient authority only for filesystem stores. The dedicated
ambient-read opener classifies identity before repository or Store opening and
is adopted only by `ab builds`, `ab build status`, and `ab artifact download`;
all other sessionless commands keep the generic unwrapped opener.
`packages/core/src/cli/repository-status.ts` consumes that boundary and the kernel's
`reduceDispatchSettings` projection to report journal-backed dispatcher
controls without ensuring a repository stream or starting dispatcher work.
`packages/core/src/cli/args.ts` parses command-scoped flag contracts; `packages/core/src/cli/binary.ts`
classifies build/harvest session tuples and routes sessionless invocations, so
phase-only commands report their complete runner context when run by hand.

**PR attachments.** `packages/core/src/cli/artifact.ts` atomically turns an explicit
`artifact put --attach` into an exact artifact plus designation fact.
`packages/core/src/kernel/pr-attachments.ts` selects current designations, hosted
correlations, and pending cleanup without coupling to a producer or verify-step
name. `packages/core/src/cli/pr-attachments.ts` performs optional image hosting through the
narrow Forge capability, while `packages/core/src/cli/pr-summary.ts` renders the same complete
text projection for finalize and late designations. `cli/pr-summary-publication.ts`
coalesces these at completed phase boundaries with durable attempt, result,
cooldown, request, and disposition facts. Built-in forges upsert one hidden
per-build marker; legacy plugins keep the existing bounded `commentOnPr` API.
Oversized bodies become a compact pinned download of a full `pr-summary`
store artifact. Local runners publish under their lease at every boundary;
remote guests request and yield, coalescing a verify cycle into one request at
its end (`continuesVerifyCycle` in `kernel/pr-summary.ts`). The dispatcher
records a guest exit caused only by a request that execution wrote as a
routine `dispatcher.summary-handoff`, not a parked runner, and dispatcher
settlement fences ended execution and owns the publication lease before
launching replacement work. Summary failure never
changes phase outcomes. The GitHub release transport
lives in `packages/core/src/ports/forge/github-pr-attachments.ts`; terminal-build reclamation
and retry facts remain dispatcher janitor duty.

**Abort control and cleanup.** CLI and dashboard call the same
`packages/core/src/cli/build-control.ts` service. A confirmed dashboard `a` action appends only
the durable abort request. After claiming the build lease, `build-runner.ts`
acknowledges an already-pending pause or abort before workspace setup, without
appending `runner.attached`; resume and workspace-using decisions stay behind
successful setup. For a request arriving during an AgentRunner turn, the runner
observes the BuildStore subscription, forwards an `AbortSignal`, deposits/ends
the session without a phase failure, and acknowledges abort. The execution
supervisor keeps the lease until every local descendant is reaped. A leaf with
no runner to hear the request is acknowledged by the dispatcher instead:
`dispatcherAcknowledgesAbort` (`kernel/janitor-failure.ts`) selects a queued,
paused or blocked leaf with a pending abort, and with no live execution lease the
janitor appends `build.aborted` itself. The lease sweep, startup resume and
dispatch recovery stand aside on the same predicate, so no workspace is
provisioned and no runner launched only to acknowledge abort. `dispatcher.ts`
defers destructive abort, discard, and terminal-PR cleanup while that lease is
live, then resumes the event-checkpointed janitor saga that closes an unmerged PR,
releases the workspace, deletes exact remote/local branch
refs, unions `autobuild:aborted` into current ticket labels, returns the ticket to
its destination, and appends abandoned completion last. The destination is
`tickets.triageState` by default (and always for dashboard aborts); an abort
requested with `--to ready` selects `tickets.readyState`, keeping `blockedBy`,
unless the current ticket body fails the spec standard, in which case it falls
back to triage and records the requested role and missing parts. The
`abort.ticket-returned` checkpoint commits the move and comment, then the
repository `ticket.handed-back` report is appended before abandoned completion;
once that report exists the dispatcher writes nothing more to the ticket, so it
is the safe boundary for a subsequent ticket move. Abort's workspace release
makes one best-effort preservation attempt (`preserveBeforeAbortRelease`):
any failure but lost authority, a mixed-version deferral or a live lease
(`WorkspaceLeaseLive`), forge deferrals included, records
`workspace.commits-lost` and the release proceeds; an uncompleted publication is
recorded lost without settlement (`recordPublicationLossBeforeRelease`). A
failed provider reap stays due on the next tick. An optimization attempt
is the exception: cleanup settles it `aborted` on the node's log (or settles a
merged attempt as a merge), skips the label, ticket move, comment,
`abort.ticket-returned` checkpoint and `ticket.handed-back` report whatever
the requested destination, and appends abandoned completion. The node's
rejection sweep later moves the ticket to `tickets.rejectedState` and records
`attempt.ticket-rejected` ([landing and
settlement](optimization-nodes.md#landing-and-settlement)). Forge close/delete operations are
optional API 1.2 capabilities so older plugins load but leave cleanup visibly due.
AgentRunner failure causes and the exhaustion contract fixture are additive
plugin API 1.3 surfaces; legacy failures without a cause retain permanent-bit
behavior.

**Dashboard.** `packages/core/src/cli/dispatch-frontend.ts` is a Store-first terminal adapter:
it has no forge, workspace-provider, LiveConfig, or runtime dependency, and
holds only a lazy ticket-source opener for build actions and the viewer's
triage count.
It follows one dispatch run's repository facts incrementally through
`packages/core/src/kernel/dispatch-status.ts`, retaining only low-volume settings/Harvest
facts for their replay reducers, validates/caches its effective-config artifact,
and polls build streams independently while elapsed paints continue from cached
intervals. In local execution mode the header's triage count comes from the
reduced `DispatchStatus` (`status.triage`); viewer mode differs, as described
below. The queue depth in every mode comes from the reduced repository facts'
latest ticket scan (`facts.scan.queued`, via `repositoryQueueDepth` in
`packages/core/src/cli/dashboard/header.ts`), whichever run recorded it, so a
run that starts and yields cannot displace it. In both cases a frontend
refresh reads neither the ticket source nor any extra store value. The supervised
kernel child (`frontendStatus`) samples the count through
`TriageCountSampler` (`packages/core/src/cli/triage-count-sampler.ts`): the
watch loop pokes it at startup and after each tick returns, so it reads at
most once per 60 s (`TRIAGE_COUNT_REFRESH_MS`), outside dispatcher ticks, with
one read in flight. It uses the source's bounded `countStates([triage])`, never a listing. Each tick carries the last
successful count on `dispatcher.tick-completed`, and the tick itself never
reads the ticket source for counts; a changed count is a
standing-state change for publication suppression. Hosted, plain and
non-TTY dispatchers never sample it. A source without `countStates` makes no
request and stays unknown (`–`); a failed read or unmatched state keeps the
previous value (initially unknown, shown as `–`).
A viewer (`opts.viewer`) whose repository is dispatched elsewhere ignores
`status.triage` and shows only its own count: on a refreshed frame it asks
the source's optional `countStates([triage])` at most once per 60 s, in the
background with one request in flight, while presentation is live and not in
`--once`. It keeps the last good value through failures and shows `–` until
the first success or for a source without `countStates`. The hosted
`state-counts` operation answers that read with per-state totals only. The
Postgres source reads them from `ab_ticket_state_counts`, which a row trigger
on `ab_tickets` keeps exact in each ticket write's transaction, so the read
never touches ticket rows. Like `REPO_CHANGE_DDL`, that table and trigger sit
outside the ticket marker. Migration backfills them once when it creates the
table, and project deletion removes the project's rows. A
journal record that does not yet exist reads as an empty journal: the
dispatcher's repository-wide journal reads (controls, settlement stages, and
ready scans) and the operator sandbox service's journal reads go through
the same shared missing-record journal read (the AUT-524 helper in
`packages/core/src/processes/harvest.ts`), which writes nothing (no
`ensureRepo` from a display path). Navigation is
synchronous presentation state; only Store reads and writes enter its UI action
queue. The supervised kernel child owns every slow
adapter operation, so slug naming, provisioning, runners, and Harvest cannot
block input.

Startup restores a validated `dispatchFrontend` checkpoint incrementally only
when its cursor is within the 1,000-event repository tail window. When no
current (reducer version 5) checkpoint exists, startup reads a legacy version-4
row once: it discards that row's dashboard-event cache, keeps its identities and
holder, and the next save replaces the row with version 5 at the same cursor. A missing,
invalid, unreadable or stale checkpoint, and cursor expiry, instead reseed from
the canonical `repositoryReadFacts` value: its latest run start and the sampled
holder's start become the retained identities, and its cursor starts one
windowed tail. That value is the store's saved reduction, advanced
incrementally on the server, so transfer is a fixed number of requests
independent of journal and current-run length. Startup never falls back to
`getRepoStateEvents` or a journal read from zero; a failed canonical read
leaves the feed unready, and the next poll retries the same bounded read.
Startup catch-up and prelaunch boundary reads enforce the tail window at
selection, including concurrent appends; cursor expiry permits one additional
canonical reseed, never historical gap replay. Steady-state reads and save
cadence are unchanged.

The frontend's `dispatchFrontend` checkpoint (reducer version 5) retains
identities only: the latest run-started fact and the sampled lease holder's
start (deduplicated), plus the holder name. It holds no dashboard-event cache,
so its size is fixed by those identities however much Harvest, settings,
handoff or migration history accumulates. Settings, Harvest, handoffs and
upgrades, ticket migrations and missing accounts all render from canonical
repository facts. Identity history is always partial, including normalized
legacy version-4 caches; a missing holder is resolved through the bounded
per-run reduced read. An older client ignores a version-5 row and reseeds
canonically, and the store refuses its version-4 writes over that row, which
settles them.
Successful lease samples select or clear the retained holder; failed metadata
reads preserve the last selection. Snapshot saves track cursor and effective
retained-state changes locally: written, refused and unsupported attempts settle
that projection and are never repeated unchanged. Ordinary dirty saves are at
least 30 seconds apart. Transport/store failures retry without new events after
30, 60, 120, 240, then 300 seconds (capped). Concurrent saves share one request;
only its captured projection is acknowledged. Teardown forces a dirty save past
the time gate, while settled state stays quiet. Equal-cursor refusal does not
make correlation durable: restart reconstructs it through bounded holder lookup,
and the next advancing-cursor checkpoint carries it without relaxing snapshot
ordering. A validated version-5 checkpoint whose identities are already
normalized starts clean; a normalized legacy version-4 row starts dirty.

`packages/core/src/cli/dashboard/refresh.ts` owns the shared presentation read
scheduler for both terminal paths: focused by default, independent of focus for
local stores, and 5-second polling when unfocused for network stores,
immediate on focus-in or keys, 500 ms with retained builds or during a 30-second
interaction hold, and 5 seconds when idle. The optional BuildStore.networkReads
capability identifies remote HTTP and Postgres adapters, including wrapped stores.
Session feeds and automatic recovery follow the same cadence; unchanged network
polls retain the change-position savings and bounded enrichment exception. Presentation store facades check
admission at every asynchronous read stage; the kernel uses its original store
and independent tick timers. Cached clock paints perform no reads. The mode
ledger owns focus reporting through teardown and catchable faults; job-control
suspension restores modes and input before stopping and reactivates with assumed
focus on resume. Plain, non-TTY, and once runs never enable focus reporting. The active
`processTerminalInput` subscription synchronously reasserts raw mode on activation
and every 100 ms with adjacent false/true calls, bypassing Bun's cached `isRaw`
after a retired generation restores shared termios at exit. Its unreferenced
timer is disarmed before cleanup restores prior raw/flow state; release,
suspension and shutdown therefore leave no raw-mode maintenance behind. Timer
failures tear down the subscription best-effort; activation failures propagate.

`packages/core/src/cli/build-progress.ts` projects the exact last-event, heartbeat, and lease
inputs shared by the diagnostic `ab builds` and `ab build status` surfaces. Its
one-hour `diverged` predicate is presentation-only: reducer status, engine
routing, and lease health remain independent. `packages/core/src/cli/dashboard/model.ts` is
the event-derived build-row projection; `poll.ts` reprojects rows for event or
effective-config changes and bounded enrichment refreshes while retaining the
cached log and reduction. `repository-poll.ts` serializes the complete presentation
snapshot in both terminal paths. It samples `getRepoChangePosition` before reads,
acknowledges it only after complete admitted reads, and reuses unchanged snapshots
for up to ten seconds. Discovery never lists builds: the poll cache cold-starts
from `listOpenBuilds` and the `doneEscalations` rollup, then advances by
`listBuildsChangedSince`; unchanged focused frames make one counter request. Session feeds remain independent.

Both dashboard frontends render one vocabulary. `cli/dashboard/vocabulary.ts`
holds the browser-safe terms: status words and tones, step marks, and the
clock-dependent step timers. Its only value import is `cells.ts`.
`cli/dashboard/row-text.ts` projects the model into plain-data row, harvest,
header, dispatcher-mode, attention-list, finished-row and overview text. The
terminal renderer paints those values, and `web/protocol.ts` aliases the same
types for the web frame, so a term changes in one place.
`web/overview-source.ts` builds `ab web`'s overview from `buildRoster`,
`doneEscalations` and the changed-builds feed, through the poll cache's shared row and header helpers
(`readRowEnrichment`, `projectRowWithEnrichment`, `repositoryDashboardHeader`
in `cli/dashboard/poll.ts`), so the terminal and the web project rows the same
way.
`cli/web-runtime.ts` owns local web discovery: the `<localStateRoot>/web/<pid>.json`
record that `ab web` and `ab dispatch --web` (`cli/dispatch-web.ts`) publish
while serving, and `ab web status`, which reads those records and derives the
hosted operator URL without opening a store.
`web/analytics-source.ts` answers the `/api/analytics` and
`/api/builds/<slug>/timeline` routes in `web/http.ts` from the `stepDurations`
rollup, one filtered `listBuildsPage` page and saved `buildTimeline` values,
evicting its in-memory timelines by the changed-builds feed.
The `ab web` pages in
`packages/ui/src/app/` render the frame's projection values, import browser-safe
values from `vocabulary.ts` (step timers and the verified progress label) so
both frontends share those terms, use the page's embedded frame as
a masked skeleton, and apply each frame through `StableFlow`'s layout
transactions. `packages/ui/src/app/analytics.tsx` is the analytics page; it and
the build page's timeline fetch the JSON routes when the frame's change
position moves.

The memory adapter maintains independent bigint counters; SQLite and PostgreSQL
increment `repo_change_positions` transactionally through triggers on build,
build-event, repository-event insertion and null-safe repository lease holder
changes. Reads return decimal text (unknown repos: `"0"`) without journal creation.
The hosted counter route returns only that position; scoped build discovery has
its own repository-authorized route before the journal-existence gate. PostgreSQL
counter DDL is additive, outside the guarded core schema/checksum, and must be
explicitly migrated before the service rollout. Existing writers use the same
triggers; rerunning migration preserves positions without replaying old events.

`listOpenBuilds` is served the same way. The memory adapter keeps a per-repository
set at each build-event write; SQLite and PostgreSQL keep an additive
`open_builds` table maintained by triggers on build insertion and on
`build.completed`, `build.aborted` and `build.reopened` appends. Each SQL adapter
backfills the table once, when its bootstrap or migration creates it. Like the
counter DDL, it sits outside the guarded core schema and must be migrated before
a hosted rollout serves `open-builds`; until then the route fails rather than
listing every build.

Positions are ordered. `packages/core/src/store/build-feed.ts` holds the shared
changed-builds feed and paged-listing vocabulary (`listBuildsChangedSince`,
`listBuildsPage`, `listMergedBuildsPage`, windows, cursor and position codecs). Each build's latest position
lives in `build_change_positions`, written by the same trigger that advances
the counter (memory: a one-node-per-build linked list); its first creation
backfills existing builds once at a bumped head. The paged listing's filters
read `build_listing_facts`: one row per build holding `created_at`, a mirror of
`updated_at`, `node` and `merged`, kept by triggers in the writing transaction
(a build insert seeds it, `build.created` sets `node`, `build.completed` sets
`merged`, `build.reopened` clears it, and each `builds.updated_at` change is
copied). Seven indexes, one per filter class (kind, merged, kind and merged,
plus all builds for update order) and order (creation or update), make every
filtered page one backward range scan of its own index. SQLite names that
index with `INDEXED BY`. PostgreSQL has no hints, so each index leads with its
class's columns and the statement bounds and orders by the row `(class
columns, key, slug)`; any other index would need a full sort, so no plan can
walk a wider index and discard rows when classes cluster in time. The memory
adapter keeps the same classes as sorted slug lists, moved in the step that
writes the fact or `updatedAt`. Its first creation backfills existing builds
once from their latest relevant events. The PostgreSQL DDL is additive, like
the counter's, and must be migrated before the service rollout.
The merged listing (`listMergedBuildsPage`, behind `builds.list` scope
`merged`) reads four more `build_listing_facts` columns added by guarded
`ALTER`s: `merged_at` (the merging `build.completed`'s `ts`), `pr_number`,
`pr_url` and `target`, kept by their own separately named triggers so an older
release's migrate never strips them. One partial index on `(repo, merged_at,
slug)` makes a page one backward range scan in merge-time order; the memory
adapter keeps a sorted merged-slug list. Adding the columns backfills every row
once. `operator/merged-builds.ts` maps one page into the tool answer with no
further read, and `operator/repo-argument.ts` holds the `repo` argument
contract every operator binding reports.

The wake index (SPEC §7.2) is the dispatcher's view of which builds need
attention. `events/wake.ts` classifies every build and repository event type
as wake or quiet; `store/wake-index.ts` holds the `WorkBuild` answer shape and
query codec; `store/dispatch-facts.ts` is the pure per-build fold (duties, due
components, node-poll observations, forge mapping) that the memory adapter
runs at each write (`store/memory-wake-index.ts`) and the SQL backfills run
once; `store/dispatch-optimization.ts` plans and applies the persisted
`OptimizationState` fold. SQLite (`store/local/wake-index.ts`) and PostgreSQL
(`packages/postgres-store/src/wake-index.ts`) keep `build_dispatch_facts` (one
row per build with derived `work` and `due_at` columns and partial indexes over
work builds), the keyed `build_pending_attachments` and
`build_pending_rejections`, `node_poll_observations` and `repo_wake_positions`
with generated triggers whose type lists come from the classification. The
webhook lookups add the build's own branch and source-qualified ticket to that
row, and `build_published_shas` keeps every SHA the kernel published per build
with a `work` flag a trigger keeps equal to the build's membership. The
same row carries the duty-filter facts (ticket wait, live PR, node target,
ticket id) behind partial indexes, and `build_node_targets` keeps every node a
build has named for `listRelatedBuilds`. `build_dispatch_ticket` indexes work
tickets by source and id; `build_dispatch_related_ticket` separately indexes
all generations by ticket id. The `slot_idle_rules` column caches a
dispatcher's idle slot verdict (`recordSlotIdle`); a trigger on
`build_change_positions` erases it whenever the build's change position
moves. On PostgreSQL every event write locks the build's facts row in its
first trigger before it moves the change position, and `recordSlotIdle` takes
only that lock before comparing positions, so the two never deadlock. The landing index answers
`listLandings` and `getRepoLandingRevision`: `store/landing-facts.ts` is the
pure per-build landing fold and confirmed-landing rule, `store/landing-index.ts`
the browser-safe query codec, and the SQL adapters keep `build_landing_facts`,
`build_landing_transports` and `repo_landing_revisions` by trigger. The kernel
reads them through `LandingSource` (`kernel/change-presence.ts`), a
per-operation keyed source that node availability, node transactions and
contribution recovery and claim dependency preflight share. The
triggers carry a version suffix (`ab_dispatch_*_v5`): an open or migration
replaces lower versions and leaves higher ones to the newer binary that
installed them. Fresh tables backfill everything; upgrades from v1 fill the
upstream v2 facts and new v3 facts, upgrades from v2 preserve its facts and
backfill only v3 facts, and any store without the landing tables backfills
them once. The v4 → v5 upgrade adds `repo_readiness`, backfilled once when
absent. `store/readiness.ts` defines the shared readiness fact list and
`getRepoReadiness` answers its head and ever-node flag in one keyed read,
without event rows. Claim preflight uses `everNode` independently of compatibility,
then queries `listRelatedBuilds({ticketId})` for direct blockers, candidate targets
and visited dependency frontiers, including migration pre-images. Only matching
generations are loaded and normalized; source identity, ambiguity and compatibility
still govern blocker selection. Presence reads named destination ancestry and the
indexed reverse transport closure of current and retained probe questions, plus
forward expansion of positive proofs. Contribution recovery precedes a reload of
named evidence and a fresh landing source. Cost follows visited tickets, matching
generations and proof closure, never unrelated historical builds or landings.
`RepoViewStore.refresh` performs no build listing; discovery resolves indexed names.
Postgres updates the readiness row last in the event function.
These are one-time migrations. The append transaction
(`appendInTx` in SQLite, `appendLocked` in PostgreSQL) reads the node's facts
row by key and folds only an older writer's gap into the persisted state.
Like the other additive DDL, the PostgreSQL index must be migrated before a
hosted rollout serves `wake-head` or `work-builds`. `cli/dispatch-wake.ts`
is the local watch loop's sleep: on a local store it rereads the wake head
once a second and ends the sleep early when the head moves.

GitHub webhook signals (SPEC §8.10) enter through
`packages/core/src/forge-signals/github.ts` (`@defrex/autobuild/forge-signals`):
signature verification, the delivery-to-lookup plan, and
`signalGitHubDelivery`, which appends `forge.signaled` per mapped work build
and one `forge.webhook-received`. `packages/postgres-store/src/webhook-keys.ts`
holds the encrypted per-project signing keys (`project_webhook_keys`, created by
`webhook-keys-schema.ts` in the migration) with the reveal-once and rotation
contract. `packages/hosted-store-service/src/webhooks.ts` serves the
owner-authenticated key route and the signature-authenticated delivery route,
both routed ahead of the client-identity gate in `service.ts`; when a verified
delivery signals at least one build for a hosted project whose lease is free,
it claims the durable 10-second `triggered_at` window on `project_webhook_keys`
and uses `packages/hosted-store-service/src/dispatch-trigger.ts` inside
`after()` to start that project's single-repository pass at
`GET /api/dispatch?repository=…`.
Delivery health (SPEC §12) lives in `packages/core/src/kernel/webhook-delivery.ts`
(pure): `webhookDeliveryReducer`, a part of `repositoryReadFacts`, folds the
latest `forge.webhook-received`, the unannounced changes and the degraded
condition; `webhookDeliveryHealth` answers verified, unverified, degraded
(with its recovering delivery) or unavailable; `forgeSafetyIntervalMs` turns
that into the janitor's safety-poll interval; and `signalAnnounces` is the one
change-to-signal matching table. `Dispatcher.webhookPassHealth` computes it
once per pass before planning and records a recovery. The observation sites
(PR settlement, CI transitions, `observeTarget`'s `onObservedChange`, ticket
target rejections and accepted source edits) report each change to
`noteForgeChange`, and `checkUnannounced` reads one tail from the build's
previous-visit `seq` in `safetyPolls` after a safety-only visit that found one.
`packages/core/src/cli/forge-webhook.ts` is `ab forge webhook`, the key
route's client: `registerWebhook` holds its decisions over the forge's
`inspectWebhooks`/`ensureWebhook`/`pingWebhook` capabilities
(`ports/forge/github-webhooks.ts` for GitHub). The dispatcher's
`pingWebhookIfDue` appends `dispatcher.webhook-ping-reserved` before the
daily ping, and the reduced repository facts carry its time.
`detail.ts` projects chronological session history from the same retained log,
including a distinct transcriptless `reclaimed` ending, and `transcript.ts`
heuristically presents ordinary opaque transcript artifacts with a raw
fallback. `render.ts` composes the list, build-detail, and transcript as
cell-honest Unicode frames; `keyboard.ts` owns Kitty keyboard-protocol
negotiation and CSI-u decoding, while `live.ts` owns normal teardown and
sequences its push and pop with the alternate-screen region because the
terminal's keyboard flag stack is per-screen. Every mode enters and leaves through
the declarations and active ledger in `terminal-restore.ts`; `binary.ts` installs a dispatch-only synchronous
process-boundary fallback over that same ledger for faults and terminating
signals that bypass normal teardown. `poll.ts` is a display-only incremental
cache (the logs remain authoritative — cache loss just
rehydrates); `frame-image.ts` renders a deterministic PNG with pinned fonts.
`composer.ts` owns the text geometry the blocked-resume panel edits against —
display-cell wrapping and caret layout, plus cursor motions expressed as UTF-16
string offsets normalized to extended-grapheme boundaries — as pure, ANSI-free
arithmetic shared by `render.ts` and `dispatch.ts`.
Nested navigation, session selection, and pinned artifact retrieval are
read-only process-local UI concerns. Build actions still use the shared control
service and append human facts; the header shows acknowledged durable state,
never optimistic intent. Forge mutation stays in dispatcher plumbing.

**Agent tool registry.** `packages/core/src/operator/registry.ts` is the agent-facing
face of the operator services: one closed table of typed tools whose handlers call
the same control, query, ticket, and artifact services the operator API routes call
(`operator/control.ts`, `operator/query.ts`, `operator/tickets.ts`), with the
route-level glue re-derived beside it in `operator/requests.ts` and tool/route parity
proven per tool by `operator/registry.contract.test.ts`. Every binding is generated
from the table and never widens beyond the operator services: the shipped one is
`packages/core/src/cli/mcp.ts` (`ab mcp`, a stdio MCP server over the registry that
fails closed inside a phase, exactly as repository-wide `ab builds` does); the
hosted HTTP and MCP transports register from the same table. The hosted MCP
binding registers the service's `operatorTools`, computed by the same
`operatorToolTable` the operator server dispatches through, so advertisement
equals dispatch. Its per-repository mode (`/mcp/<host><path>`, in
`web/mcp.ts`) serves the same table for one repository, converting each
schema exactly as the SDK's `McpServer` does and then removing `repo`; both
modes share one per-call closure. Checked-in risk classes live in
`operator/annotations.ts` (SPEC §8.9).

**Init and upgrade.** `packages/core/src/cli/init.ts` owns deterministic skill vendoring,
ignore maintenance, runtime probes, and the stack-neutral first config. It then
launches an interactive agent CLI, or prints the identical short prompt, telling
the setup agent to read the installed
`.agents/skills/ab-guide/references/setup.md`; this bypasses all build and
BuildStore session plumbing. Existing config is never reconciled, even with
`--force`. `packages/core/src/cli/upgrade.ts` owns the pristine × local × incoming skill merge,
the provenance-safe fixed retirement of obsolete defaults, and all writes:
agent output is an untrusted proposal validated before anything touches disk,
and every failure path leaves live and pristine byte-untouched.

## Development

```sh
bun install
bun run check             # Biome lint + format, zero diagnostics
bun run test              # in-memory unit tests, colocated *.test.ts, IO-guarded
bun run test:integration  # IO tests, colocated *.integration.test.ts
bun typecheck             # tsc --noEmit
```

A unit test touches no filesystem, subprocess, network socket, or real clock
wait; `bun run test` preloads a guard that fails any test that does, naming the
call. Any test that does IO is an integration test named
`*.integration.test.ts`, whether or not it needs a database. Run the suites
through these scripts rather than bare `bun test`, which skips the guard and
also picks up integration files. Database-backed integration tests skip
without `AB_POSTGRES_TEST_URL`; every other integration test runs without it.

For dashboard presentation work, run the repository-only hot CLI:

```sh
bun run dev:cli -- dispatch
# Generic form: bun run dev:cli -- <ab arguments>
```

Bun keeps the original CLI promise and its `DispatchLoop` alive while hot
module evaluation replaces only the renderer used by the next repaint. Edits
to `packages/core/src/cli/dashboard/render.ts` and presentation-only dependencies imported
by it appear without restarting runners, releasing leases, or stacking input
handlers. Changes to dispatcher logic, dashboard model/controller logic,
keyboard handling, or build-runner code still require a restart. The
installed `ab` binary remains the non-watching production entry.

### Contract suites

The seams are the contract. Five reusable contract families run the same
behavioral assertions against every implementation:

- `packages/core/src/store/contract.ts` — `BuildStore` and `BlobStore`, including the streams block (§7.6) and the ticket-asset block (§7.1.3) every adapter runs;
- `packages/core/src/ports/tickets/contract.ts` — `TicketSource`;
- `packages/core/src/ports/workspace/contract.ts` — `WorkspaceProvider`;
- `packages/core/src/ports/forge/contract.ts` — `Forge`, including idempotent PR close and
  branch deletion with merged-race preservation;
- `packages/core/src/ports/runner/contract.ts` — `AgentRunner` session/continuation,
  transcript metadata and usage, typed failure permanence/cause, per-turn
  ambient environment refresh and cancellation, distribution-managed `ab`
  resolution, and the optional tool-free one-shot capability.

`packages/core/src/ports/runner/routing.ts` eagerly resolves every role's primary, ordered
alternate targets, and independently inherited build-session budget.
`build-runner.ts` and `harvest-runner.ts` own the deterministic
primary-first attempt loop: each substitution opens a new session bracket,
records provenance on its start, and only complete-chain exhaustion consumes an
existing phase/session attempt. A suspended harvest turn first tries its recorded
route, then the remaining targets in configured order; provider evidence retains
configured indexes, and only the primary stays live for producer revisions.
This keeps runtime availability routing out of
agent judgment while preserving transcript and artifact actor attribution.

A normal `bun test` runs the memory/fake/local registrations, including a fake
selected through the plugin ticket-source registry, the real filesystem and
local-git adapters, the injected Claude and Codex CLI subprocess contracts,
and the injected Pi CLI/RPC contract.
Ticket assets (SPEC §7.1.3) are files attached to a ticket and kept in the
ticket service for hosted tickets, independently of build storage, and in the
BuildStore for other sources. `packages/core/src/store/ticket-assets.ts`
holds the types, the limits, and the one validator every adapter calls;
`packages/core/src/cli/ticket-assets.ts` holds the filesystem walk, the download
writer, and the note builder; `ab ticket attach`, `asset get`, and `asset rm`
live in `packages/core/src/cli/ticket.ts`. `packages/core/src/operator/ticket-assets.ts`
is the operator half behind the `tickets.asset.*` registry tools, sharing the
listing projection and id keying in `operator/ticket-asset-list.ts` with the CLI.
The optional hosted source asset
capability reuses RemoteBuildStore transport with the ticket URL and credential.
Other sources retain the existing store path.
A claim freezes the ticket's current assets into the build (SPEC §6.3):
`build.created.assets` (and, when a spec is revised from the ticket,
`spec.revised.assets`) record the pinned revisions, `state.pinnedAssets` in the
reducer projects them, `getPinnedTicketAsset` reads them back by pinned revision,
and `ab context` writes them under `$AB_CONTEXT_DIR/assets/`.

`kernel/ticket-preparation.ts` projects unfinished `ticket-preparation.*` facts
through `repositoryReadFacts`; `processes/dispatcher.ts` retries them under the
existing repository ownership before intake. An attempt stamped with a passed
`workDeadlineAt` and no recorded failure or bounce was interrupted by its
bounded invocation's deadline: `recoverTicketPreparations` resumes it through
`resumeCarriedPreparation` instead of handing it back, unless the deferred
stage already did this tick. This pre-record recovery differs
from `dispatch.failed`, which completes an already established build.
`kernel/ticket-starts.ts` reduces operator single-ticket start requests
(`ticket.start-*`) and the durable canonical identities of hosted active builds
(`ticket.identity-recorded`) into `repositoryReadFacts`. `operator/ticket-start.ts`
is the one request/cancel seam behind `ab start` (`cli/ticket-start.ts`), the
`tickets.start` tool and the HTTP start routes. The dispatcher's
`honorStartRequests` stage runs for `manual` and `urgent` requests before
intake, and for `high`, `normal` and `low` requests inside intake, before the
first ready ticket at their level, or after intake and the deferred parked
admissions. The early pass reads at most `START_REQUESTS_PER_TICK` requests and
the late passes share as many. It admits pending requests through `dispatch()`
in its targeted mode, which skips the ready listing and scan checkpoint, budgets
each ticket by its request's tier, but keeps every admission gate. A request the
allowance leaves unread is the tick's start barrier (`startBarrier` in
`kernel/dispatch-capacity.ts`), sampled when the tick starts.
`admissionBarred` is the one guard that applies it: `slotAdmission` consults it
for parked leaves, nodes and proposers, intake for ordinary claims, and the
start passes for lower tiers. A bounded pass sets no barrier (#1460).
`boundedPassPlan` in `processes/pass-stages.ts` computes its admission and
intake floor, intake's reserve and the scan-completion cut that `placeHardStop`
and `placeCut` give each place. `startReadOrder` and `honorableStarts` in
`kernel/dispatch-capacity.ts` order pending requests (tier, then top-level
carried `starts` in `dispatcher.pass-state`, then sequence) and reserve only
those the pass has evaluated or can still evaluate; `slotAdmission` defers
waiting work that only those unevaluated reservations turn away, and
`admitDeferredParked` in Place 10 (`intake`) decides it again after intake (along
with any urgent waiting leaves skipped if a pre-floor overrun crossed `intakeAt`).
Place 7 (`early-starts`) looks up and claims each urgent/manual request in turn,
journals a claim whose preparation won't fit as a carried preparation (bounded by
`intakeAt − floorAt`) that the next pass's Place 7 resumes first, and carries the
requests it does not evaluate.
`processes/active-tickets.ts` answers whether a ticket already has an active
build without listing builds (#1520): `ActiveTicketLookup` queries
`listWorkBuilds({ ticket })` for each ref `candidateRefs` names (the ticket,
its migration pre-images from `ticketPreimageIndex`, and its projected hosted
aliases expanded the same way), then checks each open hit forward with
`resolveActiveRef` and `matchesTicket`. Start lookups, intake's and
`observeReady`'s ready-scan dedupe share it. For a hosted source the
dispatcher's `identityGate` (and `observeIdentityGate` outside a tick) makes
admission wait until coverage is earned and every owed open hosted build has
an identity.
Continuations (#1491, #1495) are classified by `continuationDue` (a held leaf),
non-observable expired-lease relaunches, and `nodeContinuationNeed` (an admitted
node's due janitor-owned work) in `kernel/dispatch-capacity.ts` and
`Dispatcher.classifyContinuation`. A bounded pass's `serviceContinuations`
discovers named candidates from wakes, due work (including cached lease-due
slugs), pending/retry and carried work, settled executions, and builds changed
in the current epoch. Owed full/backstop discovery expands candidates through
the work-build index, as described in the dispatcher discovery boundary above.
It checks each candidate's compatibility and facts once a pass, and launches
them in priority order in two places: Place 2 (`continuations`, before the floor,
with carried continuations/provisions/fences first and all time before `floorAt`)
and Place 8 (`floor-continuations`, inside the floor after `early-starts` and
before `admission`/`intake`, until `intakeAt`). `finalizeContinuationCarries`
carries what remains in `placePending.continuations` on `dispatcher.pass-state`,
and `carriedLaunchNeed` classifies each one again when the next pass serves it.
The place record counts them in `started`, `finished`, and `carried`.
`kernel/build-creation.ts` derives the keyed canonical slug that the dispatcher and
the hosted server share. The optional `BuildStore.buildCreationIdentity` port says
whether a store creates at the exact slug (method absent), at that derived slug for
a keyed request (`keyed`), or at an allocated slug a client may never learn
(`allocated`).

Before claiming, the dispatcher journals a repository-scoped preparation intent;
a won claim, the selected creation slug and, when the build store attests keyed
creation, the attempt's creation key are durable boundaries. Caught
asset-copy, spec-authoring, naming, and build-creation failures return the ticket
to configured Ready; a nonconforming spec goes to configured Triage. Recovery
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
default `ab watch` repository attention reports the same line once as it lands,
whether or not its tick failed; a fresh watch does not replay historical
abandonments.
Recovery failures are
reported without preventing janitor, lease sweep, or other dispatch recovery.
This is not general process
crash recovery. Confirmed Ready/Triage transitions settle idempotently, so a
failed bounce comment does not return an invalid ticket to Ready.

For hosted tickets, `store/ticket-asset-snapshots.ts` copies exact revisions
into chunked immutable repository artifacts in the build store before pinning.
Reads use explicit manifest/chunk revisions without a ticket connection. Old
pins retain ticket-row reads; existing service attachments need no migration,
and attachments in old local stores are not moved.

Node verification context is prepared, not discovered at hydration.
`packages/core/src/kernel/node-verification-context.ts` collects trailer-based
provenance (`collectNodeVerificationProvenance`) and builds the versioned
`node-verification-context` artifact (`prepareNodeVerificationContext`), which
`packages/core/src/processes/dispatcher.ts` deposits atomically with
`integration.prepared`. `packages/core/src/cli/context.ts` parses only that
cited artifact (`parseNodeVerificationContext`) and materializes
`nodeVerification`, the index and the contribution specs. The design contract
is SPEC §8.3; the agent-facing explanation is
[node verification context](integration-tree.md#node-verification-context).

Both `ab dispatch` and sessionless `ab ticket` load the repository's plugins
before selecting their TicketSource; dispatch passes that one adapter instance
through readiness, dependency, harvest, and completion paths. The Linear,
GitHub, and real-runtime AgentRunner registrations are present in the same run
but reported as skipped: live provider access requires credentials/resources
and an explicit opt-in. When
adding an adapter, start from its contract suite, not only the interface.

The two remote clients get client-only coverage in core itself, against an
injected `fetchFn` with responses built from the protocol's wire schemas. Both
send every request through `store/remote/retry.ts`, which retries transient
failures by safety class under one bounded retry window (SPEC "Transient remote
retries"); its seams (`sleep`, `timeout`, `now`, `random`) keep retry tests free
of real timers, and single-answer tests pass `retry: false`.
`HostedTicketSource` (`ports/tickets/remote.test.ts`) is in-memory unit
coverage that runs in `bun run test`. `RemoteBuildStore`
(`store/remote/client.test.ts`, which also pins scoped-token
minting/verification) is also in-memory unit coverage running in `bun run test`.
Its remaining timed subscription paging test lives in
`store/remote/client.integration.test.ts`. The full over-the-wire seam
suites (client → HTTP → server) live in `packages/hosted-store-service`
(`*.seam.integration.test.ts`) and run alongside that timed subscription test
in `bun run test:integration`.

To run the Linear contract manually against a destructive scratch target:

```sh
AB_RUN_LIVE_PORT_CONTRACTS=1 \
LINEAR_API_KEY=… \
AB_LINEAR_CONTRACT_TEAM_KEY=SCRATCH \
AB_LINEAR_CONTRACT_PROJECT_ID=… \
bun test packages/core/src/ports/tickets/linear.live.integration.test.ts
```

The token must be able to create, update, relate, and archive issues in the
configured project, and to create and delete issue labels in the configured
team. The team needs a claimable `unstarted` or `backlog` state, a `started`
state, a `completed` or `canceled` state, and at least one issue label the
contract can replace/clear. Every issue gets a reserved UUID and is attached to
that project. Cleanup archives those issues and deletes the fresh team labels
created by the unknown-label contract cases; failures are reported so leaked
fixtures can be removed manually. Use a project with no real work in it.

To run the GitHub contract manually:

```sh
AB_RUN_LIVE_PORT_CONTRACTS=1 \
GH_TOKEN=… \
AB_GITHUB_CONTRACT_REPO=owner/destructive-scratch-repo \
bun test packages/core/src/ports/forge/github.live.integration.test.ts
```

`GITHUB_TOKEN` may be used instead of `GH_TOKEN`. The repository must have
native auto-merge enabled, an initialized default branch, no inherited
merge-blocking rule that catches the UUID-namespaced contract branches, and a
token with repository admin, contents, pull-request, comment, and branch
protection permissions. The fixture creates and deletes temporary branches,
PRs, comments, and a required-check protection rule; it never pushes to or
merges into the default branch. Use a dedicated scratch repository only.

The deterministic Claude, Codex, Pi, and Antigravity adapter contracts run
offline in every normal test run. Their live registrations add real
transport/authentication smoke coverage for successful start, continue, end,
environment refresh, managed CLI execution, and one-shot completion where the
runtime declares it. Antigravity declares no one-shot, so its live run skips
that block:

```sh
AB_RUN_LIVE_PORT_CONTRACTS=1 \
AB_CLAUDE_CONTRACT_MODEL=claude-sonnet-4-… \
bun test packages/core/src/ports/runner/claude.live.integration.test.ts

AB_RUN_LIVE_PORT_CONTRACTS=1 \
AB_CODEX_CONTRACT_MODEL=gpt-… \
bun test packages/core/src/ports/runner/codex.live.integration.test.ts

AB_RUN_LIVE_PORT_CONTRACTS=1 \
AB_PI_CONTRACT_MODEL=openai/gpt-… \
bun test packages/core/src/ports/runner/pi.live.integration.test.ts

AB_RUN_LIVE_PORT_CONTRACTS=1 \
AB_ANTIGRAVITY_CONTRACT_MODEL=gemini-… \
bun test packages/core/src/ports/runner/antigravity.live.integration.test.ts
```

Claude uses the locally installed Claude Code CLI and its configured login; the
live command therefore requires an installed `claude` executable whose browser
login has already completed. Its offline suite injects a subprocess executor
and covers direct argv, native resume, stream-json parsing, usage, transcripts,
and failure classification without launching the CLI. The one-shot argument
set was checked against Claude Code 2.1.245 `--help` and [Anthropic's CLI
reference](https://code.claude.com/docs/en/cli-reference): `-p` produces one
non-interactive result, `--no-session-persistence` prevents resumable storage,
`--tools ""` disables built-in tools, and `--disallowedTools "mcp__*"` denies
MCP tools. This is compatibility evidence, not a repository-wide minimum
version. Codex similarly uses the locally installed `codex` executable after
`codex login`; its offline suite
pins direct argv, `$skill` invocation, JSONL parsing, native thread resume,
startup diagnostics, and tool-free one-shot rejection.

Pi requires a locally installed `pi` executable at version 0.84.3 or newer. The
full AgentRunner smoke uses that installation's login and model catalog for the
authenticated provider named in `AB_PI_CONTRACT_MODEL`. The same live file also
checks production extension gating against two packages installed and enabled
in the operator's user-visible Pi settings:

```sh
pi install npm:pi-subagents
pi install npm:pi-web-access
```

That package probe does not invoke a provider and can be selected without
`AB_PI_CONTRACT_MODEL`:

```sh
AB_RUN_LIVE_PORT_CONTRACTS=1 \
bun test packages/core/src/ports/runner/pi.live.integration.test.ts -t 'gates tools discovered'
```

Once opted in, the probe fails with the missing expected tool and its exact
`pi install` remediation if either package is not discoverable; it never skips
and implies package coverage ran. The live fixtures create isolated temporary
project skills, extensions, and probe files and remove them after each run;
provider failures remain in the deterministic injected adapter contracts
because they cannot be manufactured safely against a live account.

Provisioning or scheduling these credentials/resources in CI is deliberately
out of scope; live runs remain explicit.

## Hosted project registry

`packages/postgres-store/src/projects.ts` owns a narrow project registry port
beside BuildStore. Schema v10 adds an independent append-only project journal
and singleton mutation/bootstrap lock and marker, with no build/ticket foreign
keys. Active entries reduce the latest sequence per origin; timestamps are
metadata, not ordering. Runtime opens assert schema and never run DDL.
`ab-hosted-store projects` administers registrations using database authority.
The service exposes one lazy live reader to the operator server, web gateway,
MCP and server-rendered repository picker. Initialization failures clear the
cached promise for retry. The dispatcher opens its own shared pool and queries
membership each invocation. See [owner workflow](remote-store-protocol.md#7-authentication-and-project-authority).

## Delegated execution authority

`store/remote/credentials.ts` owns the credential exchange client independently
of the BuildStore persistence port. The hosted service's `delegated-authority.ts`
validates issuance, durable lifecycle bindings and the 60-second terminal grace;
`machine-auth.ts` authenticates these signed version-2 grants as delegated
principals. `remote-store-server.ts` enforces resource mutations before deposits,
including body-selected and addressed-stream resources. Operator routes reject
these principals. Build-runner and build-phase grants may append only the
kernel's `forge.credential-limited` and `dispatcher.forge-degraded` repository
facts, in their own project (the exact repository in the delegated claim,
enforced by the preceding `requireProject` check), so runner/CLI guards can
report a newly observed rate limit as attention. Current guards are
process-scoped (`kernel/guarded-forge.ts`) and record only
`forge.credential-limited`; the `dispatcher.forge-degraded` admission remains
for runners pinned to older releases. This exception grants no repository administration,
recovery, lease, or other journal writes. The agent-visible build-scoped Store
still denies repository writes. A build-judge grant, issued only by its
build's runner after `panel.judge-started`, is write-only: the request guard
refuses every read before any other route logic and admits one
`panel.preferred` for its exact panel, judge and session while that session is
open. Ticket routes deny build grants and allow harvest grants only the reads and
runner filing operations they require. Ticket sources and assets are partitioned
by the authenticated project.

Dispatch prepares harvest claims using `HarvestRunner.run(true)` before issuing
an execution grant. `harvest.execution.authorized` binds the selected run,
execution and adopted lease holder; the guest resumes only that prepared run.
Local completion records `harvest.execution.ended`; hosted completion retains
its provider release fact. While an observable hosted execution is open, the
dispatcher withholds harvest launch, so runner loss on its open session is
judged only after its release fact. The guest's authority is that
authorization, not the launching invocation's lease, which it never claims,
renews or releases: at durable boundaries it re-reads the constant-size
`hostedHarvestAuthority` value (`processes/harvest-execution-state.ts`) and
exits `held`, closing its open session bracket, once its execution was
released or replaced. Recovery controls remain trusted dispatcher work.
Execution launch auth is transient and separate from serialized identity. Runners
request exact phase grants after session-start facts and before runtime calls.
Workspace plugin factories receive an exchange callback and a scrubbed environment,
while local children and sandbox bootstrap/launch replace inherited authority.
Service requests reread durable state; detached executions need neither renewal
secrets nor their original dispatcher. Local stores retain their existing path.
Project onboarding uses `cli/connect.ts`, user-level `cli/project-credentials.ts`,
the shared `connection.ts` wire types, and Postgres `connections.ts`. Approval
commits registry membership, organization assignment, a credential digest, and
the outcome atomically. Assignment classification is independent of registry
history; every unassigned approval requires an explicit eligible organization.
The web connection routes authenticate the existing Better Auth session and
reuse the sign-in/consent layout. Valid code links look up approval immediately,
including on return from sign-in; the view shows selected destinations or the
read-only assigned organization. CLI polling uses a separate private capability.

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
Direct file edits and state-directory moves change revisions. File comments
change the body and revision; separate hosted comments do not. Hosted revisions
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
Hosted state initialization checks only the distinct configured role names through
an indexed project/name lookup; the optional backlog and rejected names match
case-insensitively within that same lookup. Already-present names require no state mutation
lock or writes. Missing names are rechecked under the project advisory lock and
inserted in the same transaction. Custom-state creation and policy publication
always take that lock; publication reads the previous policy under it and retains
former role names atomically. Ordinary service requests do not eagerly list state
counts; explicit state listings and legacy policy materialization still do.

Independent harvest uses revocable, expiring, service-bound ticket grants with
read/create runner authority and read-only child authority. Build state and harvest
journals remain exclusively in the selected BuildStore.

Hosted ticket detail reads expose complete, oldest-first structured comments in
`ticket.comments`, preserving exact bodies. Scans do not fetch comments. Hosted
HTTP clients opt in with `x-autobuild-ticket-comments: 1` so historical strict
decoders retain compatible responses. File comments remain embedded in the body;
Linear comment reads are unchanged. Issue links follow the same pattern with
`x-autobuild-ticket-issue-links: 1`, stored in the `ab_tickets.issue_links` jsonb
column that every listing already selects. Dependency states carry each blocker's
native `state` for clients that send `x-autobuild-ticket-dependency-state: 1`,
read from the row each lookup already loads; the dispatcher applies the
configured rejected role on top (`markRejected` in `processes/dispatcher.ts`).
Priority follows the issue-link pattern, stored in the `ab_tickets.priority`
column that every listing already selects. Clients sending
`x-autobuild-ticket-priority-levels: 1` see all four levels; clients sending
only the older `x-autobuild-ticket-priority: 1` see `urgent` or `normal`
(`high` and `low` downgrade to normal). The ready listing and default paged
order run urgent, high, normal, low, each in filing order.

Ticket integration metadata lives in `ports/tickets/tree.ts`: source compatibility
normalization, capability refusal, graph validation and the pure tree projection.
Ticket priority lives in `ports/tickets/priority.ts`: the four levels
(`TICKET_PRIORITIES`), the `priority` capability's typed refusal, the normal
no-op strip, `dispatchPriority` (urgent tickets claim urgent builds, every other
level normal) and `urgentFirst`, the stable partition the dispatcher applies to
its ready listing. `ports/tickets/priority-labels.ts` holds
`priorityLabelSource`, the label fallback the compatibility facade wraps around
a source without the capability (GitHub, plugins): one `priority:<level>` label
per ticket, read from labels already fetched. Normalized tickets omit normal;
the hosted service answers `priority` only to clients sending a priority
capability header, so published strict wire schemas never see the key. The
Linear adapter maps Urgent, High and Low to the matching levels and Medium or
No priority to normal; on `normal` it clears only Urgent, High or Low.
File/fake/Linear adapters validate metadata at write boundaries; `operations.ts`
and CLI/operator source opening wrap injected or plugin sources with the same
compatibility facade. Metadata is excluded from hosted persistence/protocols.


### Integration node dispatch

The product dispatcher owns the workspace-free node lifecycle:
spec → node.opening → node.opened → collecting → complete → verify:* → consent → merge.
An optimization node measures its starting value after opening and then
repeats propose → collecting: an `ab-propose` session deposits proposals and
the dispatcher files each as an attempt ticket targeting the node.
The ordinary work pipeline is unchanged. `build.created` freezes kind, target
ticket/build identity and resolved parent in `baseBranch`. Integration facts
are projected by the shared reducer and digests, including collecting/empty
state. Admission resolves same-source targets through repository read facts;
integration identities remain active for deduplication but consume no work slot.

Optional Forge node branch creation and comparison capabilities let GitHub
operate without a checkout and local-git operate directly on its shared refs.
Opening intent retains the sampled SHA across retries; adoption requires that
commit in the existing branch's history. Comparison uses reachability, so an
advanced parent never makes an empty node nonempty. The janitor opens PRs lazily
and reuses terminal cleanup without leaf reconcile or auto-merge.

If a leaf spec revision arrives during an unfinished reconcile, the same reconcile attempt resumes under the revised spec on its retained frozen target. Its replay and committed contribution remain owned by reconcile. Confirmed publication must settle before the fresh plan loop opens; prior approvals and verification remain invalidated.

### Leaf and reconcile restacking

The kernel prepares a detached replay of one net build change on the base frozen
by `reconcile.started`. The contribution baseline is the initial branch-cut base,
the latest successfully published restack/reconcile base, or the target a
`restack.advanced` fast-forward moved an unpublished branch onto, whichever is
newest (`leafRestackedBase` and `leafBaseInUse`). The resolver continues that one replay;
completion requires one parent at the frozen base and the build identity trailer.
Historical merge completions retain their original shape and semantics.

The optional grouped Forge rewrite capability owns authoritative head snapshots,
immutable `refs/autobuild/archive/<slug>/<sha>` publication and expected-head CAS.
Remote archives also publish commits present only on the remote: GitHub uses create-only
Git-reference REST creation when the workspace lacks the commit, retaining guarded Git
pushes for local objects. `gitRewrite` takes an optional refusal fallback: when a remote
archive push exits non-zero without a transient classification, GitHub creates the
identical ref through the same REST call, probing the commit only after a 422 to report a
local-only commit. Exact remote readback confirms publication, then a non-shallow
fetch of only that exact archive ref (without tags, configured refmap expansion or a
depth limit) restores missing commits and their missing ancestry, writes no shallow
boundary, leaves an already-shallow repository's existing boundaries unchanged, and
verifies the commits locally before returning.
`kernel/history-retention.ts` retains leaf history best effort: the archive ref
where the forge accepts it, else a `history-objects-<sha>` BuildStore thin pack
excluding the frozen target base (`kernel/replay-retention.ts`), else one
build-scoped `history-unretained` observation; `history.retained` records store,
target and unretained commits. Its readers restore from the local repository,
the archive ref, store copies, then the published branches, and a commit
retained nowhere redoes the work (`<id>-redo`, or candidate retirement). A
refusal is a plain error; `ArchiveConflictError` (an immutable ref naming a
different SHA) and classified transient failures never fall back. Node writes
use the same order and record `node.history-retained`; node recovery restores
reserved inputs before reading them and abandons a reservation whose inputs are
kept nowhere. Workspace preservation (`preserveRetained`, `retainPreservedCopy`)
is strict: archive ref, else store copy, else release is refused. Abort cleanup
is one exception: when preservation fails, `recordAbortPreservationFailure`
records `workspace.commits-lost` and the release proceeds. Merged completion is
the other: `releaseMergedWorkspace` runs after `build.completed` and never
fences, preserves or resumes, because the merged commit is on the target.
Its pre-release publication guard (`mergedHeadCovers`) treats a pending
`publication.requested` as covered when its commit equals the merged PR's head
or landing, or a host-side forge ancestry proof places it below either. A
covered request is recorded `publication.lost` without settlement; an uncovered
request, or one whose ancestry is unknown, is settled as every release settles
it. The guard runs before provider cleanup. Completion is already recorded, so
a cleanup the pass cannot finish leaves `releasePending` on the build's digest
and later janitor visits retry it. A reused copy
keeps its saved base, which preservation retains in turn and
`restoreRetainedHead` follows to a bounded depth.
GitHub uses explicit Git transport leases; local-git uses shared-database
`update-ref` CAS without network calls. Exact authoritative readback acknowledges
publication. Remote-backed local refs are caches refreshed without expected-old
CAS after confirmation, even if absent or recreated; checkout files are untouched. Trusted remote publication retains history before
replacement after guest teardown, through the kernel's `retain` callback over the
provider's Git transport; it never uses ordinary append-only publication
for restacks. Prepared, replayed, intended and rewritten facts support recovery.
A contended rewrite preserves the observed work and retries on the same base.

`kernel/leaf-restack-state.ts` projects target observations, frozen transactions
and cycle gates into the log index and persisted build facts. The engine selects
automatic kernel work before any verify action, after finalize post-steps when
the target moves, and, for an ended ticket wait whose accepted target differs
from the base in use, before the declaring phase resumes (`wait-resume`, ahead
of the plan and code loops). A wait-resume with no published work fast-forwards
the local branch and records `restack.advanced` instead of replaying, only when
that branch has no commits the target lacks and the workspace has no
uncommitted tracked changes; a wait
declared by an unintended reconcile occurrence on a moved target first abandons
that occurrence with `reconcile.superseded`, then replays onto the new target
(see Ticket waits above). `reconcile-restack.ts` shares collapse, detached replay,
retain-before-replacement and expected-head publication mechanics. Automatic
transactions emit `restack.*`; clean completion never starts a reconcile cycle.
Pre-PR conflicts adopt the prepared replay through ordinary reconcile. Initial
verification remains mandatory; waiting conflicts use post-reconcile policy.
A conflict confined to `[[generated]]` files is first regenerated in the runner:
`kernel/generated-files.ts` classifies conflicted paths by declaration,
`kernel/generated-regeneration.ts` runs the commands on the reproduced conflict
and commits or restores it, and `reconcile-restack.ts` (leaf) and the build
runner's node-conflict path (node items) record `restack.regenerated` and
`node.item-regenerated`. The engine reads only those facts.

The dispatcher observes targets without changing workspaces; execution ownership
and session settlement fence mutation. Transaction targets stay frozen while
later moves coalesce. `publication.requested` carries automatic transaction
identity through trusted remote teardown and publication. The runner settles
local resolver intent only after its session ends. Verification facts
cite the cycle's base/head (`leafVerifiedRestack` in `kernel/verify-stages.ts`).
A clean wait-resume `restack.completed` for a wait declared in `verify:*` or
`finalize` is a verify cycle boundary: the log index records it as
`waitResumeVerifyBoundary`, the reducer moves `verify.cycleSince`, and the
engine's stage selection and cycle boundary both read it through
`leafVerifyCycleInputs`. It is not a replay boundary, so the verify-entry
restack does not run again. A leaf `restack.completed` carrying a frozen
`cleanRestackPolicy` is the same kind of boundary, recorded as
`cleanRestackVerifyBoundary`. Otherwise clean awaiting-merge leaf rewrites
preserve completed verification when build-owned config is unchanged, even
when the old pin commit is no longer an ancestor. Changed config still supersedes while waiting.
Ancestry gates cycles that run further steps; those cycles capture fresh config.
Object packs retain newly introduced replay trees/blobs as well as commit bytes.
Replay retention stores thin Git packs in bounded binary chunks, with a fixed-size completion manifest written only after every chunk is acknowledged. Digest-keyed chunks make interrupted writes retryable; incomplete uploads are never restored. Recovery validates all chunk sizes and the pack digest before installation, and requires the base objects (restoring node prefixes in order). Existing single-artifact base64 packs remain readable. Retained replay artifacts are read only when the requested commit is missing locally, never by idle polling.


`kernel/head-paths.ts` records `head.paths-recorded` for every candidate head a
build produces (finalize, post-step pushes, restacks, reconciles, node rewrites
and integration cycles) before the write that establishes it, with the complete
path sets in a `head-paths` artifact; `kernel/head-paths-state.ts` folds bounded
summaries into build state and answers the current candidate's paths without Git.

GitHub archive push/fresh-fetch and rewrite contracts are manual opt-in cases in
`ports/forge/github.live.integration.test.ts`, using `AB_RUN_LIVE_PORT_CONTRACTS=1` and an
explicit disposable `AB_GITHUB_CONTRACT_REPO`. Offline transport tests are not
live provider evidence.

### Descendant node restacking

`kernel/node-restack-demand.ts` fingerprints semantic presence evidence for durable
`node.restack-availability-observed` facts. The dispatcher checks this reduced value
before repository preparation; transactions retain unavailable requests and explicitly
settle obsolete destinations. Landing and ancestry changes invalidate waiting results
even at unchanged Git heads. The dispatcher's availability check reads the repository
landing revision once per tick via `landingRevisionKey` (matching what
`runNodeTransaction` records from the store's landing index, including mixed-version
deferred builds without deciding for them) alongside the node's `presenceAncestry`,
without a pass-wide digest batch, so its fingerprint equals the one the node
transaction records. Targeting-leaf cancellation runs only at the actionable
replay boundary using `landing-publication.ts` receipts, including recovery.

`kernel/node-restack.ts` inventories the contribution above the durable previous
base, proves foreign merge safety against the sampled parent's full identity set,
and replays individual changes. `kernel/node-restack-state.ts` reduces writer
reservations, ordered receipts, conflicts, publication intent, confirmed effects,
and inventory. `kernel/node-restack-transaction.ts` retains replay objects and
archives before expected-head publication. The dispatcher polls all open nodes,
including empty nodes, to observe parent movement durably, but replays a node only
when it has demand: before a complete nonempty node verifies, before merge if its
parent moved, for queued dependency presence, on `ab restack <node>`, or after
accepted re-parenting. A clean replay needs no agent call. A restacked node does
not restack its descendants: each nested node needs its own demand. Only the
active conflicted item attaches a reconcile runner, using source-build artifacts
materialized by the dispatcher into the integration owner's store scope.

`kernel/node-parent.ts` coordinates lifecycle-aware target mutations for CLI
and operator requests. It canonicalizes source aliases, checks the latest build
generation and proposed/effective/pending ancestry, and reserves a durable
`node.parent-requested` before provider mutation. Claimed work targets stay frozen;
a changed target requires abort and re-dispatch before any mixed patch is written.
The dispatcher reads node tickets independently of readiness and activates a
confirmed, revalidated request with `node.parent-accepted`. Provider edits use
the same validation; refusals are deduplicated by revision, target and reason.
Uncertain writes recover by source readback rather than replaying a caller patch.
Tracker observation errors are contained within that observation, preserving
ordinary demand-driven restack and PR handling against durable ancestry. Already accepted moves
complete their PR effects without another tracker read. Rejection comparisons use
revision, target and reason fields so JSONB key ordering cannot defeat deduplication;
`node.parent-rejection-cleared` removes a current refusal after correction while
preserving its history.

Accepted parent facts update node target/base projections while creation facts
remain provenance. Pending requests and moves fence verification, child merge
and source merge, and count against both parents' completeness. Existing writer
reservations settle before activation. The existing replay transaction freezes the
new destination and retains the old contribution boundary until completion, even
for distinct parents at the same SHA. Afterwards the dispatcher retargets the same
PR through the optional `Forge.retargetPr` capability, inspects its acknowledged
base/head, records a receipt and completes the parent operation. GitHub uses the
[documented PR update endpoint](https://docs.github.com/en/rest/pulls/pulls#update-a-pull-request)
with a branch-name `base`. Publication and PR acknowledgement retry separately;
terminal human PR changes keep their ordinary handling. Children keep targeting
the moved node's identity and branch and observe its new head, but re-parenting a
node alone does not restack its descendants; each descendant catches up only
through its own demand, such as verification, merge, queued dependency presence,
or `ab restack <node>`.

In origin mode, node plumbing uses the forge's trusted `kernelExec` transport.
The GitHub adapter supplies its token through subprocess-only Git configuration,
scoped to the repository's HTTPS URL; credentials are absent from argv, saved
remote URLs, repository configuration and agent environments. Parent snapshots,
archives and expected-head writes use this same transport. The dispatcher checks
parent and node heads through the forge API before acquiring a repository: an
unchanged inventory needs no clone or Git commands. A required temporary clone
completes before the node writer lease is acquired, so download time cannot
expire writer authority. Build sandbox publication retains its separate trusted
receive-pack path.

`kernel/node-landing.ts` shares the node writer lease and reservation with
restacking. It cancels native auto-merge, refreshes actual PR refs, proves the
exact destination ungated and fast-forwards the canonical child commit under
CAS. Only exact authoritative readback of the destination showing the
candidate, or the durable receipt of an accepted write overtaken before
readback, records `node.rewritten` and the source build's `pr.merged`; another
observed head settles the writer `contended`, a failed readback records nothing
and is retried, and recovery of an interrupted merge uses the same exact
readback. Provider PR reconciliation is best-effort and never decides or
retries that merge. Root merge retains squash semantics. Store adapters expose node writer claim, renewal and holder-checked
release separately from execution leases; Postgres schema version 15 adds their
columns. Reservations live in the event stream and survive lease expiry.

The contribution boundary advances only on completed restacks. Reachable build
identities include inherited parent changes; foreign counts include only the
node's own contribution, preventing a parent rewrite from inflating descendants'
hand-pushed inventory (node-owned foreign commits). Status text and JSON expose
both inventory and active items, retaining original identities after rewrites.


Integration completion is sampled by `kernel/integration-completeness.ts` from
exhaustive source listings (a source's `listTargeting` per node, memoized for
the dispatcher pass, else one shared `listAll`), frozen claims and retained
contribution identities. The hosted source serves `listTargeting` through the
`list-targeting` ticket operation, which the PostgreSQL ticket store answers with
one statement on the `(repo, target_id)` index.
`integration.*` events retain observations, immutable cycle inputs, merge
intents, provenance and tree audits. The build reducer projects these facts and
`engine.ts` routes nodes directly through verification, without producer phases.
The shared `cli/dashboard/integration-detail.ts` projection supplies both
dashboards with all child titles/states, current verification outcomes, merge
rule explanations and restack files. Optional `integration.observed.children`
metadata stores source/id, title and contribution identity without changing the
authoritative membership arrays. Completed build records supply legacy title
fallbacks; missing historical titles remain explicit. Optional `files` on
`node.item-conflicted` and conflicted `restack.replayed` are captured as
NUL-delimited unmerged Git paths; historical missing filenames remain explicit.
Repository enrichment refreshes live child phases even without a parent delta.
Failed cycles park for repair children. The dispatcher temporarily provisions
verification resources and rechecks head, parent, controls and completeness
before publication. `integration-landing.ts` owns source-reserved root merge
and immutable result audits; nested nodes use the destination writer transaction
in `node-landing.ts`. GitHub uses guarded PR rebase; local-git validates
fast-forward shape against the frozen parent. Exact authoritative head readback
or a durable confirmed receipt establishes publication; ancestry alone cannot
acknowledge an unconfirmed candidate. Shared status vocabulary exposes provenance
and mismatch attention in both frontends. Human forge merges remain observable
escape hatches independent of completeness and verification. A recorded
`integration.landed` ends node verification: `integrationAdmissible` and
`decideNext` stop preparation and runner work, the session bracket and stage
loop cancel agent members through their existing subscriptions, and `checkPr`
withdraws a live verifier lease so the runner's next heartbeat aborts a running
check. Settlement waits for the open execution to end. Preparation also skips a
node whose comparison is empty.

### Merge authorization

The pure evaluator in `kernel/landing-policy.ts` chooses the first matching
`[[merge]]` rule. Its `paths` and `within` predicates read the candidate
head's recorded path facts (`kernel/head-paths-state.ts`), never git, and a
reached path rule without recorded paths returns a deferral.
`kernel/landing-state.ts` reduces immutable candidate decisions, deferrals and
persistent hold/merge commands, keeping the path-predicate rule a consent was
given under. `kernel/consent-revocation.ts` matches a reconcile's recorded
resolution against that rule and appends `landing.consent-revoked` at the two
places a resolution is recorded: leaf reconcile completion (`cli/terminals.ts`)
and the node rewrite (`kernel/node-restack-transaction.ts`). The dispatcher owns readiness,
ticket label sampling and native-state convergence. `kernel/landing-publication.ts`
confirms native cancellation at local and trusted remote head-publication seams.
Node merges retain the existing writer serialization and gate proof.

Build native session handles are kernel-authored `session.native-handle-recorded`
facts. The build reducer retains them by bracket session id after session end;
absence means no harness identity was reported. Adapters guard host/workspace
and resume only native persisted state with fresh execution options.

Operator pause immediately cancels live turns, records suspension with cause
`pause` (with or without a native handle, including remote workspaces), then
acknowledges the still-current request. A newer resume supersedes pause; abort
wins. Check-only steps and builds without a live agent retain boundary behavior.

Local git-worktree runners suspend an interrupted agent turn on dispatcher
SIGINT/SIGTERM. A conditional artifact deposit records `session.suspended`
with cause `shutdown`, the native handle, active milliseconds, partial transcript
and any known incremental usage. A terminal fact that lands first prevents
suspension and ends the bracket instead, `reclaimed` when no transcript is
available; a remote shutdown does the same for a finished occurrence.
Suspension fences the old session's terminal credentials permanently. A
dispatcher-settled suspension also carries the ended `execution`, and its
continuation cause is `runner-loss`. Graceful shutdown waits for provider cleanup and durable suspension without a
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
Unknown crash usage is not fabricated. Pause interrupts live turns and retains
the suspension cause through continuation.

### Failure budgets and own-build read deferrals

`policy.maxVerifyAttempts` counts distinct failed logical verify cycles after
the latest spec revision. Passing and skipped cycles, including target movement
through restack or reconcile, consume zero. Cycle identifiers remain monotonic;
pass, pass, pass, fail at cycle 4 spends one failure. Duplicate completion
evidence for a failed cycle does not charge it twice.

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
alternate provider. After a successful durable terminal, an oversized transcript
deposition during optional cleanup preserves that terminal without recording a
phase failure or retrying the completed phase. Without a terminal, the oversized
write follows the parking policy above. Other store statuses retain their
existing retry policy.

Ordinary silence, provider failures and session timeouts retain the runner's
phase failure limit (`BuildRunnerOpts.maxPhaseAttempts`, default 2). This is
an internal runner option, not an accepted `[policy]` TOML key. Reconcile
execution and unchanged-base progress budgets retain their existing accounting.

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

`kernel/publication-retry.ts` selects eligibility from the publication ledger
and shares the policy between `processes/build-runner.ts` and trusted
`cli/publication-settlement.ts`. The lease sweep skips ineligible retained intents;
`ForgeRequestDeferred` also prevents release from recording publication loss.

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

A forge that refuses a dispatcher-side finalize PR create with a client error
throws `ForgeRejection` (`ports/forge-failure.ts`), carrying the forge name, HTTP
status and the forge's message; GitHub's "No commits between" 422 is its
`NoCommitsBetweenBranchesError` subclass. Rate limits and transient failures
stay `ForgeFailure`s on their existing paths. `kernel/finalize-pr-rejection.ts`
raises one `finalize` escalation (`policy`, `non-retryable-phase-failure`) per
rejection, keyed by the publication request and the answer that authorized the
attempt, and throws `ForgeRequestDeferred`. Launch, ended-execution and release
settlement therefore record no `infrastructure.failed`. While the escalation is
open, `cli/publication-settlement.ts` defers on the facts it already read, with
no provider probe, description read or forge request. Each answer authorizes
one more PR create; an abort answer stops retrying so release can proceed.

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

For node cadence, durable wakes, restart behavior and CLI evidence, see
[node polling and status](integration-tree.md#polling-and-status).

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

Ticket-source continuity is reduced by `kernel/ticket-migrations.ts` from durable
repository `tickets.migration-recorded` facts. Import publishes only complete
mappings; current-operation resolvers leave build records and old events intact.

## Integration verification reporting

A failed node verification cycle records `integration.verification-failed` with its prepared cycle id, failed steps, exact head and parent, and guidance to file a repair child targeting the node. The kernel reports durable failed receipts; dispatcher housekeeping recovers missing reports for the current cycle using a per-cycle CAS guard. Superseded cycles are never backfilled with repair instructions: recovery requires the latest prepared cycle to match the node’s observed head and parent. This fact is decisive evidence and bookkeeping, and does not change verification or leaf routing.

Default `ab watch` includes this event. Watch cursors deliver each failed cycle once and baseline failures when first armed; reconcile build status after arming. `ab wait --for attention` also detects a current failed node cycle before the report is written. Historical facts remain queryable after repair without retaining current attention. Explicit event globs and existing stored wake choices are preserved.

`packages/core/src/kernel/integration-state.ts` retains reported cycle identities and selects missing failures from exact receipts. `kernel/integration-attention.ts` owns their CAS append; `processes/build-runner.ts` reports after verification and `processes/dispatcher.ts` recovers missing facts before per-build janitor gates. The shared `cli/dashboard/model.ts` projects current failure as blocked attention for both frontends.

## Operator node spec revisions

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

Verification stages are planned purely in `kernel/verify-stages.ts`, shared by
leaf and integration decisions in `kernel/engine.ts`. The build runner keeps
only live per-member handles and recovery contexts; durable starts, outcomes,
cancellations and failed-stage receipts drive every barrier and restart.
Normal stage transitions drain terminal-reached agent turns before stage-local
interruption, retaining session budgets and parent shutdown. This closes session
brackets and deposits trailing evidence before summary publication. A member
whose step has an outcome has its bracket ended before the stage returns, as
`reclaimed` when the adapter yields no transcript; the runner closes any
terminal-reached bracket it cannot end with a transcript the same way. Fail-fast
cancellation records facts before immediate whole-execution teardown and replacement.
Open sessions of an ended execution are settled in place by the dispatcher,
without a runner, at the lease sweep and at the janitor visit before landing
readiness, on running, paused, blocked and aborted builds alike. Whoever
records `execution.ended` for a done or aborted build (`settleOpenExecution`
and the local dispatch exit) first ends its open sessions through
`endTerminalBuildSessions`, so a crash in between leaves the execution open
and the build visited. The pure partition is
`kernel/session-settlement.ts`: a terminal build, or one with an abort pending,
ends every session; otherwise an unfinished occurrence with a native handle —
the engine's next one, or one whose terminal guard is still clear while a hold
keeps the engine waiting — is `session.suspended` (`shutdown`, with the ended
`execution`, retained by read decoder revision 13) and resumes as a runner
loss; every other session is ended `reclaimed`. Writes are cursor-conditional,
and the host's publication settlement then repairs any unrequested summary.
The lease sweep still treats eligible running orphaned open brackets with no
recorded execution as pending cleanup even on an engine wait. It excludes live
leases/executions, blocked or paused builds and idle collecting nodes, then uses
ordinary runner attachment/reclamation. Proved-ended pending work bypasses
first-claim grace; healthy ended workspaces are reused and lost environments
follow fenced recovery. Both paths use existing canonical reduced facts and add
no event-log reads. `kernel/verify-stage-state.ts` owns occurrence/session associations,
including escalation supersession and complete implement feedback references.

Human access uses `postgres-store/src/organizations.ts` and the shared hosted
`web/access.ts` policy. Auth schema v4 adds Better Auth organizations/member rows,
an authoritative normalized-email grant ledger and one project-to-org assignment.
Successful identity persistence materializes grants into member rows without
placeholder users or invitations. Mutations and connection decisions serialize
through the project registry singleton (after the connection row where relevant).
Admission and project filtering read durable state on each browser request and
MCP callback; session claims and activeOrganizationId confer no authority. Each
MCP callback also checks the token's RFC 8707 resource binding
(`web/mcp-resource-binding.ts`, one `verification` row read): a token bound to
one per-repository URL is refused everywhere else.

## Operator presence

A standing CLI operator operates the builds the repository's dispatcher dispatches.
`ab watch --operator` upserts mutable `(repo, id)` liveness rows in each BuildStore
adapter; a cursor carries the registration ID and original start time. Heartbeats
run independently of watch discovery and held reads. A final best-effort renewal
anchors orderly-exit grace; rows expire after 300,000ms. Neither registration,
renewal nor removal appends events, creates a repository journal or claims a lease.
SIGINT, SIGTERM, SIGHUP and stdout EPIPE cancel pending presence writes and attempt
one idempotent repository/ID removal within a shared two-second shutdown budget.
Failures retain TTL fallback (silently for an unsupported remote route); SIGKILL
remains TTL-only. Timeout/count completion retains presence for routine re-arming.
Reads on an unknown repository return an empty collection. Status loads presence separately
from fact reduction. Build/session/phase authority cannot register; remote routes
require repository operator authority. Concurrent advisory registrations coexist.
Unflagged watch and `ab wait` remain read-only; MCP and dashboards do not register.

Dashboard destination distance is projected from durable `target.distance`
(work) and `node.parent-distance` (integration) observations. Shared suffixes
are `+N`, empty when current, and `+?` when unknown, suppressed after merge or
close. Terminal headers reserve space for the destination before the slug;
web views keep their own layout and share the wording.


## Project-secret boundary

`packages/core/src/project-secrets.ts` owns the write-only DTO; browser-safe reserved-name
rules and the shared public explanation live in `packages/core/src/secret-name.ts`. `packages/postgres-store/src/project-secrets.ts` stores authenticated encrypted
payloads outside the BuildStore namespace, with metadata, mutation audit, a deployment
key verifier and generation/revision fences. Short transactions implement refresh
claim/completion CAS; provider HTTP occurs after the claim commits, with no backend
session affinity. An expired pending rotation fails without token reuse.

The separate `packages/hosted-store-service/src/web/project-secrets.ts` handler
uses fresh cookie-session organization membership or super-user authority for
Settings metadata and static writes. Its durable effective-config projection
returns only account names, kinds, credential slots and readiness. Browser writes
use the same transaction and project lock through `setStaticOnly`, refusing an
existing refreshing kind atomically. The Settings client fences stale polls and
keeps write acknowledgments separate from failed metadata rereads.

`packages/hosted-store-service/src/project-secrets.ts` authenticates owner-purpose
credentials and fresh membership before reading write bodies. It returns metadata
or acknowledgments and fixed safe errors. `ab secrets` uses saved connection
credentials directly and hidden input. The hosted dispatcher internally resolves
the complete set per tick, validates the handoff under the mutation lock, overlays
a fresh project environment, strips the encryption key, and redacts supplied
values in output/errors. Effective-config artifacts serialize declarative config,
not the process environment. Empty snapshots bypass decryption/key validation only
after reading and validating the complete version set under the project lock;
new secrets invalidate an earlier empty handoff. Writes always validate the key.
No operator/MCP/raw-store accessor resolves plaintext.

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
Hosted validation uses write-only metadata for ChatGPT refreshing secrets and
Claude/Kimi static project secrets, and states that the first hosted build is
the live check; local validation makes a minimal runtime request.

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
See [project deletion protocol](operator-api.md#permanent-project-deletion).

### Hosted event reads

Hosted event reads use the bounded capabilities in `store/event-reads.ts`:
repository cursors must be at least `max(0, head - 1000)`, and build pages
contain at most 256 events with `cursor` and `hasMore`. PostgreSQL seeks and
limits at the database boundary, including held reads; remote complete-array
reads reject partial suffixes. Protocol 7 is next-minor preparation for 1.4;
supported published protocol-6 clients retain complete bounded arrays and
legacy `conflict` refusals. Same-line runtime and published identities are
admitted together, and both health surfaces use the shared validated identity
projection without store reads. See [wire compatibility](remote-store-protocol.md).
Exact historical watch/wait seeds come from
rolling server-owned checkpoints in `postgres-store/src/stream-seeds.ts`.
The canonical reducer fold publishes its cache and trailing checkpoints
atomically under a reader-only lock. Initial adoption is an explicit resumable
migration; later new identities rebuild once, then advance durably with deltas.
Two live generations and permanent indexed retirement tombstones support
adjacent runtimes without letting old processes evict newer ones. Watch/wait
propagate expiry and integrity errors, preserving valid cursors across reducer
upgrades. Expired cursors require re-arming without `--since` and status
reconciliation. Harvest completion uses reduced session terminal receipts;
explicit harvest history uses reverse indexed pages.
