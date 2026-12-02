# RFC 0008 — Event-driven dispatch

**Status:** proposed, 2026-12-02. This is not decided design: `SPEC.md` describes the running system until a ticket that builds a section of this RFC amends it. Every design question has a proposed answer; §12 lists the measurements that confirm the defaults once tickets ship.

**Hat:** product. Wake events, the due index, dispatcher state, the work queue, webhook ingestion and the safety poll ship to every user. How a particular deployment registers its webhook is deployment configuration.

---

## 1. Problem

The dispatcher learns about the world by sweeping. Each pass walks fixed stages in a fixed order: deferred → settlement → preparations → janitor → recovery → sweep → admission → intake. The janitor visits every build with work, and each visit re-asks the forge, the ticket source, git and the provider whether anything changed. Cost scales with the number of builds, not the number of changes, and stage order, not urgency, decides what waits.

Evidence from defrex/flint's hosted service, 2026-12-01/02:

- **Cost.** A janitor visit took about 25–35 s for a leaf and 100–120 s for an integration node. Caller-attributed store logs put the store at about 13 s of a 100 s janitor stage; the rest is forge, kernel git and provider calls.
- **Starvation (#1404).** With 8–10 builds the janitor filled the whole pass. Intake, relaunches and admission never ran, and builds stalled for hours.
- **Lag (1.15.0–1.23.0).** Stage shares (#1409), rotation and a reserved admission/intake floor (#1460) turned the stall into lag. Each build was visited every 4–5 passes, about 20–25 minutes, so a merged PR, a moved target or a finished CI run waited that long to be noticed.
- **Inversion (#1488).** The floor protects new work, not work in flight. Recovery, which launches a running build's next phase, runs fifth and gets a quarter of what the first four stages leave. In one pass deferred (54 s) and settlement (49 s) left recovery about 4 s: 1 of 16 waiting builds launched while admission and intake ran in full. Five of eight active builds sat between phases.
- **Cadence.** Even unstarved, the once-a-minute cron, or the local loop's 10 s sleep that no store write can interrupt, sets the minimum latency.

Most visits find nothing new. Lag, cost and starvation come from sweeping and asking instead of being told and prioritizing.

## 2. Goals

- **Act on change.** A build is visited because something relevant to it changed or a time it depends on came due, not because a rotation reached it.
- **Work in flight first.** A running build's next step outranks starting new work.
- **Seconds of latency for forge events** where webhooks are configured.
- **Constant idle cost.** With nothing changed and nothing due, a pass makes a constant number of store reads, zero event-row reads, zero store writes, and zero forge, git or provider calls for parked builds, however many builds exist.
- **Delivery is an optimization, not a dependency.** A lost webhook delays work but never loses it. Durable state stays the only channel between processes.
- **Local dispatchers keep working** without a public endpoint.

## 3. Non-goals

- **Changing what the janitor decides.** Its rules stay; this RFC changes when each check runs.
- **Monitoring inside sandboxes.** Running builds already report through the event log. Parked builds, most of the janitor's work, have stopped sandboxes, and what they wait on happens on the forge or in the store. A sandbox kept alive to watch GitHub is the same poll with a compute bill.
- **Replacing the event log or the reducers.**
- **Ticket-source change notification.** Ticket waits and intake stay on the ticket scan cadence (§11).
- **A GitHub App.** Repository webhooks first (§6.2).

## 4. What exists today

Facts from the code at 1.24.0 the design builds on:

| Fact | Where | Consequence |
|---|---|---|
| `listBuildsChangedSince(repo, position)` returns builds whose change position passed `position`, each once at its latest position, plus the head read in the same snapshot. Positions are assigned under a row lock in commit order; it reads no event rows | `store/types.ts`, `store/build-feed.ts`, `postgres-store/src/schema.ts` | A safe, bounded "what changed" read exists. Only carried parked admissions use it; every pass still lists every build (`RepoViewStore.refresh`) |
| The change position also moves on repository events, lease-holder changes and every dispatcher write | `postgres-store/src/schema.ts` | The raw head cannot serve as a wake signal (§5.1) |
| Events are typed, with an exhaustive per-type policy table | `events/policy.ts` (`buildEventPolicy`) | A per-type wake classification has a precedent |
| `dispatcher.pass-cursors` and `dispatcher.work-deferred` (up to 64 items) are best-effort carries; the sweep covers their loss | `events/repository.ts`, `dispatcher.ts` (`writeHint`, `persistPassCursors`) | This design keeps carried state best-effort (§5.4) |
| Failure backoff (`janitorDue`) and node idle polling (600 s idle, then every 120 s) gate some visits; leaf visits are never gated | `kernel/janitor-failure.ts`, `dispatcher.ts` | Clock-driven checks exist, derived from facts |
| `BuildDigest` carries no PR number, head SHA or target branch | `store/types.ts` | Webhook mapping needs new indexed fields (§6.1) |
| The GitHub forge sends `If-None-Match`, but its ETag cache is in process memory, rebuilt per dispatch run and cleared by any write | `ports/forge/github.ts` | No ETag survives a hosted invocation |
| The hosted cron route is GET only, `maxDuration = 300`, generated, and runs every selected repository in sequence. A losing invocation records `dispatcher.tick-yielded` | `hosted-store-service/app/api/dispatch/route.ts`, `hosted-dispatcher/src/dispatcher.ts`, `cli/dispatch.ts` | No per-project trigger; a burst of triggers is a burst of invocations and writes |
| Secret names starting `AB_`, `GITHUB_` or `GH_` are reserved, and every project secret is injected into the hosted kernel's environment | `secret-name.ts`, `hosted-dispatcher/src/dispatcher.ts` | A webhook signing key must not be a project secret (§6.2) |
| Every janitor visit calls `tickets.get` for target observation | `dispatcher.ts` | A ticket-source read per build per visit |
| #1481 meters every janitor operation: time, calls by kind, and whether it changed state | `processes/janitor-meter.ts` | The baseline and the acceptance measure |

## 5. What makes a build need attention

### 5.1 Wake events, by type

Whether a build needs attention depends on what happened, not on who wrote it. Many events that move a build forward are written only by the dispatcher (`pr.opened`, `pr.merged`, `pr.conflicted`, `execution.ended`, `build.completed`, and phase completions it records when settling a publication). Kernel modules the dispatcher calls append as `kernel`. So the actor is no guide.

- **Classification.** Every build event type is classified `wake` or `quiet` in an exhaustive table beside `buildEventPolicy`, checked at compile time so a new type cannot be added unclassified.
  - **Wake:** a fact that can change what the dispatcher should do next. Phase completions and verdicts, `execution.ended`, `pr.*`, `build.completed`, answers, consent, holds, aborts, restack outcomes, `forge.signaled` (§6.1), and settlement facts.
  - **Quiet:** bookkeeping that records a visit's own observation and needs no follow-up: `target.distance`, `node.poll-checked`, janitor episode and attempt records, observations, `session.ended`.
- **Wake position.** Each build gains a wake position: the change position of its latest wake event, set in the same transaction as the event. The repository gains a wake head: the greatest wake position, also moved by repository wake events (pause and resume, configuration reload, a project secret set, a runtime change from a dispatcher upgrade, a held condition cleared).
- **Feed.** `listBuildsChangedSince` gains a `wake` option that compares wake positions. It is additive, so existing callers are unaffected.
- **No loops.** A wake event records a transition, and transitions do not repeat without new input. Proof: visiting an unchanged build twice writes no wake event.
- **No gaps.** Proof: every event type that today leads a later visit to act is classified `wake`.

### 5.2 Fan-out to nodes

A child's `pr.merged`, `build.completed` or restack outcome wakes the integration nodes it targets. The pass reads them from the child's digest (`nodeTargets`), so fan-out costs nothing beyond the child's digest.

### 5.3 Due times, derived from facts

Clock-driven checks become a due time the reducer computes from facts already in the log, stored as an indexed column on the open-build index and kept in the same transaction as the events:

| Due time | Derived from |
|---|---|
| Janitor failure backoff | Janitor attempt facts (today's `janitorDue`) |
| Node idle poll | Node activity and `node.poll-checked` (today's rule) |
| Execution lease expiry | The execution's lease facts |
| Optimization hours budget | The node's objective and start |

A pass asks the store for open builds due by now: a bounded, indexed read proportional to the answer. Nothing is stored as dispatcher state that the log can recompute, so losing dispatcher state never loses a due check.

### 5.4 Dispatcher state, best-effort

One repository fact carries what a pass hands to the next, replacing `dispatcher.pass-cursors` and `dispatcher.work-deferred`. As today, it is best-effort: losing it costs one full pass, never work.

| Field | Meaning |
|---|---|
| `watermark` | Wake head handled through |
| `pending` | Builds read from the feed but not finished: cut by the deadline, or failed transiently |
| `safetyPolls` | Next safety-poll time per forge-waiting build (§6.3) |
| `tickets` | Cut ticket preparations and start requests, as today's carry |

- A pass reads it once and writes it once, only when something changed. An idle pass writes nothing.
- The watermark advances to the wake head read at pass start. A build read but not finished goes into `pending`, so advancing never drops work.
- **Cold start and reset.** Missing state, or a wake head below the watermark (the store was reset or the project reconnected), runs one full pass over `listOpenBuilds`, as every pass does today, then records the head.
- **Repository wake.** A repository wake event also runs one full pass: it can release builds held by a repository-level condition, and it is rare.

### 5.5 Coverage

Every check the dispatcher makes today, and what triggers it under this design:

| Check today | Trigger |
|---|---|
| PR check, merge settlement, auto-merge cancellation, attachment reclaim | Forge signal (§6.1) or safety poll |
| Target observation and distance; node cascade and integration | `push` signal, child wake via fan-out, or safety poll |
| Ticket target observation | GitHub `issues` signal, otherwise the ticket scan cadence |
| Workspace release, cleanup, control commands, session settlement, receipt and landing audits, publication settlement, attempt rejection | Wake events on the build |
| Janitor failure retries, node idle polls, optimization budgets | Due times (§5.3) |
| Liveness of open executions | Every pass, over open executions only: bounded by the slot limit, not by builds |
| Expired execution leases (lease sweep) | Lease-expiry due time |
| Ticket waits | Every ticket scan, over waiting builds only |
| Mixed-version deferrals | Repository wake on a runtime change |
| Harvest executions, orchestrator-sandbox idle stops | Every pass, bounded by the harvest and sandbox counts |
| Repository conditions (pause, configuration, missing secrets) | Repository wake |

## 6. Forge signals

### 6.1 Signal facts and mapping

A webhook delivery becomes a `forge.signaled` wake fact on each affected build, with the delivery id, event kind and subject. It records what the forge said, not what it means. Every decision still re-reads current forge state, as visits do today.

- **Always append.** Each delivery appends; there is no coalescing at the endpoint. The feed already returns each build once at its latest position, so a burst costs one visit. Volume stays low by subscribing to completed suites rather than individual check runs.
- **Mapping.** The open-build index gains indexed PR number, head SHA and target branch columns (a reducer revision through `tools/reducer-revision.ts`). A delivery maps to builds with an indexed lookup proportional to the matches.
- **Own pushes.** A `push` or `synchronize` whose SHA the kernel itself published for that build is dropped, so the dispatcher's own pushes never re-queue their build.

| Forge event | Builds signaled | Checks it triggers |
|---|---|---|
| `pull_request` (closed, reopened, edited, synchronize, ready_for_review, converted_to_draft, auto_merge_enabled, auto_merge_disabled) | The build owning the PR | PR check, merge settlement, auto-merge cancellation, attachment reclaim |
| `pull_request_review` (submitted, dismissed) | The build owning the PR | PR check (landing decision) |
| `check_suite` (completed), `status` | The build whose head SHA matches | PR check (CI and landing decision) |
| `merge_group` | Builds whose PR is in the group | PR check |
| `push` | Builds targeting the pushed branch, and the node whose branch it is | Target observation and distance, node cascade and integration, PR check (mergeability) |
| `issues` (edited, labeled, unlabeled) | The build claiming that ticket | Ticket target observation |

### 6.2 Endpoint and registration

- **Endpoint.** A route in the hosted service, per project. It verifies `X-Hub-Signature-256`, maps the payload (§6.1), appends signals, records the delivery for health (§6.3), triggers a pass (§7.1) and returns. It does no forge, git or provider work. Refused deliveries are counted.
- **Signing key.** Generated and held by the service in the project's record, never as a project secret. Project secrets are injected into the kernel's environment and the `AB_` prefix is reserved; the signing key needs neither.
- **Registration.** A repository webhook per repository. `ab forge webhook` creates or verifies it through the forge API when the token may manage webhooks (classic `admin:repo_hook`, or the fine-grained Webhooks permission). It fetches the signing key from the service and sends a `ping`. Without that permission it prints the URL, content type, event list and a one-time view of the key to configure by hand.

### 6.3 Safety poll and delivery health

- Every build that waits on the forge (an open PR, or a target that can move) has a safety-poll time in dispatcher state, so it is visited at least once per interval without a signal. If the state is lost, the cold-start full pass polls everything once.
- **Interval.** Every pass while delivery is unverified, which is today's behavior. `policy.forgeSafetyPollSeconds`, default 600, once verified.
- **Verified** means the endpoint has recorded a delivery or `ping`, and no recent safety poll found an unannounced change. When the token allows it, the dispatcher requests a webhook `ping` once a day, so quiet repositories stay verified.
- **Unannounced change.** A safety poll whose PR check, target observation or merge settlement changes state, with no matching signal since the build's previous visit. Two cases are excluded because no webhook announces them: mergeability-only changes (GitHub computes mergeability after the fact) and ticket-target changes on sources other than GitHub Issues.
- **Degraded.** Three unannounced changes within a day raise one repository attention condition ("forge webhook delivery degraded") and return the interval to every pass until delivery is verified again.
- Safety polls keep today's in-process ETags. Durable validators for hosted are a conditional follow-up (§12).

## 7. Triggering a pass

### 7.1 Hosted fast path

- The cron route gains a single-repository mode.
- After appending, the endpoint triggers that mode for its project through `after()` (or `waitUntil`), so the request survives the response.
- It triggers only when the project has no live lease holder, and at most once per 10 s per project. A pass that already holds the lease picks the signal up through its mid-pass check (§8). Repeated deliveries therefore never become a burst of invocations or `tick-yielded` writes.
- Cron stays at once a minute, as the heartbeat for due times, safety polls and unverified repositories.

### 7.2 Local wake

- Against a local store, the loop's sleep checks the repository wake head every second, a constant read of one value. A runner finishing a phase wakes the dispatcher within about a second.
- Against a remote store, the loop keeps today's tick interval. A per-second read held open by every local dispatcher, multiplied across projects, is the cost pattern the store rules forbid.
- Local dispatchers have no endpoint, so forge-waiting builds stay on the every-pass safety poll. Their in-memory ETags already survive between ticks.

## 8. One prioritized work queue

Fixed stages and per-stage shares give way to one queue, worked in priority order. The #1460 floor stays, so admission and intake keep time sized by the preparation estimate, but continuations join it ahead of admission.

**Before the floor**, items start in this order:

| Order | Work | Limit |
|---|---|---|
| 1 | **Continuations:** a running build's next phase or relaunch, and relaunches after an expired lease | First |
| 2 | Settlement of ended executions, and liveness of open executions | Store work unlimited; provider and forge cleanup until half the time left |
| 3 | Signaled builds and repository-scoped wake work, by build priority | Until half the time left |
| 4 | Due builds and safety polls | Until half the time left |

**Inside the floor**, items start in this order:

1. continuations not yet served;
2. admission (start-request tiers, node admission, waiting builds) until `intakeAt`;
3. intake until `intakeCut`, as #1460 defines.

**Every loop has a place:**

| Loop today | Place in the queue |
|---|---|
| Hand-backs | Settlement |
| Ticket preparations | Inside the floor, with admission |
| Ticket waits | Evaluated on the ticket scan, inside intake |
| Harvest settlement | Settlement |
| Harvest triggers | Intake |

**Mechanics:**

- **Classification is bounded.** The pass reads digests only for builds in the wake feed, `pending`, due by now, or with open executions. It derives each one's place from status, phase and lease, and reads no event rows.
- **Mid-pass signals.** Between items the pass re-reads the wake head (one constant read). If it moved, the pass reads the feed past its watermark and inserts the new builds in their place.
- **Cut work.** An item the deadline cuts goes to `pending` and is served first in its place next pass.
- **Overrun.** A started visit is not preempted, as today. A 100–120 s node visit can still overrun its place. Fewer, change-driven node visits are the remedy here, and §12 names the follow-up if that's not enough.

**Tests:** the behavioral assertions of the scenario tests for #1404, #1409, #1460 and #1488 carry over: what launches, within how many passes, and what is never starved. Assertions about stage mechanics are rewritten: stage records, `stopped: 'share'`, pass-cursor and deferred-work events.

## 9. Store read cost

Every recurring read the design adds or changes:

| Read | When | Cost per occurrence |
|---|---|---|
| Dispatcher state | Pass start | One reduced value, bounded by active builds |
| Wake head | Pass start, between queue items; every second while a local-store loop sleeps | Constant; one value |
| Wake feed past the watermark | When the wake head moved | Proportional to builds woken; no event rows |
| Due by now | Pass start | Indexed; proportional to builds due |
| Digests for queued builds | Pass start and on feed growth | Proportional to queued builds |
| Webhook mapping | Per delivery | Indexed lookup proportional to matches; no event rows |
| Open executions | Every pass | Bounded by the slot limit |

Removed from every pass: the listing of every build in `RepoViewStore.refresh` (kept for cold start and repository wakes), the janitor's rotation over all builds, and `tickets.get` for builds no `issues` signal names.

Proofs extend the in-memory read-budget harnesses in `packages/core/src/testing/`:
- An idle pass at 10 and at 1,000 builds performs the same reads and no writes.
- A pass with one woken build reads one build's digest.
- Quiet events never wake, and every progress event does.
- The dispatcher's own pushes never re-queue their build.

## 10. SPEC and documentation changes

| Document | Change |
|---|---|
| `SPEC.md` §7.2 | Wake classification, wake positions and head, the `wake` feed option, the due index, indexed PR, SHA and target fields |
| `SPEC.md` §12 | The work queue and floor, dispatcher state, cold start, safety poll and delivery health; retire stage shares, pass cursors and the deferred-work carry |
| `SPEC.md` §8.10 | Webhook endpoint, signing key, `ab forge webhook` |
| `docs/dispatcher-hosting.md` | Pass model, fast path, webhook setup, delivery health |
| `docs/configuration.md` | `policy.forgeSafetyPollSeconds` |
| Installed skills | `ab-guide` and `ab-operate` passages on passes, stages, deferral and the janitor, in all three copies |

## 11. Out of scope

- **Ready-ticket notification.** Intake and ticket waits keep the ticket scan; `issues` signals cover target observation for claimed GitHub tickets only.
- **Configurable route duration.** Letting a deployment raise the generated route's 300 s limit is independent and useful on its own.
- **Non-GitHub forges.** The local-git forge and plugin forges stay on the every-pass safety poll.

## 12. Measurement and conditional follow-ups

#1481's per-operation meter (`janitor:` pass lines, `ab build status` samples) is the baseline and the acceptance measure:

- **Before ticket 2:** record, per operation, the share of visits that changed nothing, on this repository and on Flint. That share is the cost the design removes.
- **After ticket 2:** an idle pass shows zero janitor operations.
- **After ticket 6:** forge calls per pass scale with signals, not builds, and a verified repository records no unannounced changes.

Two follow-ups are filed only if the measurement calls for them:

- **Durable forge validators** for hosted safety polls, if safety polls still account for more than a quarter of forge time after ticket 6.
- **A kernel git worker** that moves node integration out of the pass, if signaled node visits still exceed a quarter of a pass's work window.

## 13. Targets

- **Idle pass:** constant store reads, zero event-row reads, zero writes, zero forge, git and provider calls for parked builds.
- **Per-pass cost:** proportional to wakes, pending work, due builds and open executions.
- **Continuation latency:** a build whose phase completed gets its next phase in the next pass, whatever the number of parked builds.
- **Forge event to action on hosted with verified webhooks:** p50 under 30 s, p95 under 2 minutes.
- **Without webhooks:** no worse than today on every measure.

## 14. Migration and tickets

Sequential root tickets with `blockedBy`, not a node: every step ships value on its own, and a node would hold all of it until the last child landed.

| # | Ticket | Blocked by | Ships |
|---|---|---|---|
| 0 | #1488: continuations ahead of admission in the current stage model | — | Immediate relief for running builds |
| 1 | Wake classification, wake positions and head, `wake` feed option, the due index | — | Store primitives and both-direction proofs |
| 2 | Dispatcher state, cold start, change-driven visit selection; safety poll every pass | 1 | Idle cost constant for store-only waits; same behavior otherwise |
| 3 | Prioritized work queue replacing stages, shares and carries | 2 | #1488 subsumed; mid-pass pickup |
| 4 | Signal facts, indexed mapping fields, the webhook endpoint and signing key, `ab forge webhook`, delivery health | 2 | Signals feed the queue |
| 5 | Hosted single-repository fast path | 3, 4 | Seconds of forge latency |
| 6 | Widen the safety poll on verified delivery | 4 | Forge calls drop to signaled builds plus one poll per interval |
| 7 | Local wake on the wake head | 2 | Local phase-to-phase latency drops from up to 10 s to about 1 s |

## 15. Risks

- **A misclassified event type.** A progress event marked quiet strands builds until a cold start; a quiet event marked wake loops. The exhaustive table and both-direction proofs are the guard.
- **Missed signals become lag**, bounded by the safety poll and surfaced by delivery health.
- **Signal storms** from pushes to busy targets. The feed collapses repeats per build, and order limits bound each place in the queue.
- **Deployment burden.** Webhook setup per repository. Everything works without it, at today's latency.
- **Ticket 3 is a large replacement.** The stage model encodes fixes from 1.14–1.23. Carrying over their behavioral assertions is the guard.
