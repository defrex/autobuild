# RFC 0008 — Event-driven dispatch

**Status:** proposed, 2026-12-02. This is not decided design: `SPEC.md` describes the running system until a ticket that builds a section of this RFC amends it. Every design question has a proposed answer; §11 lists the measurements that confirm the defaults once tickets ship.

**Hat:** product. The change feed, dispatcher state, work queue, webhook ingestion and safety poll ship to every user. How a particular deployment registers its webhook is deployment configuration.

---

## 1. Problem

The dispatcher learns about the world by sweeping. Each pass walks fixed stages in a fixed order: deferred → settlement → preparations → janitor → recovery → sweep → admission → intake. The janitor visits every build with work, and each visit re-asks the forge, the ticket source, git and the provider whether anything changed. Cost scales with the number of builds, not the number of changes, and stage order, not urgency, decides what waits.

Evidence from defrex/flint's hosted service, 2026-12-01/02:

- **Cost.** A janitor visit took about 25–35 s for a leaf and 100–120 s for an integration node. Caller-attributed store logs put the store at about 13 s of a 100 s janitor stage; the rest is forge, kernel git and provider calls.
- **Starvation (#1404).** With 8–10 builds the janitor filled the whole pass. Intake, relaunches and admission never ran, and builds stalled for hours.
- **Lag (1.15.0–1.23.0).** Stage shares, rotation and a reserved admission/intake floor turned the stall into lag. Each build was visited every 4–5 passes, about 20–25 minutes, so a merged PR, a moved target or a finished CI run waited that long to be noticed.
- **Inversion (#1488).** The floor protects new work, not work in flight. Recovery, which launches a running build's next phase, runs fifth and gets a quarter of what the first four stages leave. In one pass deferred (54 s) and settlement (49 s) left recovery about 4 s: 1 of 16 waiting builds launched while admission and intake ran in full. Five of eight active builds sat between phases.
- **Cadence.** Even unstarved, the once-a-minute cron, or the local loop's 10 s sleep that no store write can interrupt, sets the minimum latency.

Most visits find nothing new. Lag, cost and starvation come from sweeping and asking instead of being told and prioritizing.

## 2. Goals

- **Act on change.** A build is visited because something relevant to it changed or a timer it set came due, not because a rotation reached it.
- **Work in flight first.** A running build's next step outranks starting new work.
- **Seconds of latency for forge events** where webhooks are configured.
- **Constant idle cost.** With nothing changed and nothing due, a pass makes a constant number of store reads, zero event-row reads, zero store writes, and zero forge, git or provider calls, however many builds exist.
- **Delivery is an optimization, not a dependency.** A lost webhook delays work but never loses it. Durable state stays the only channel between processes.
- **Local dispatchers keep working** without a public endpoint.

## 3. Non-goals

- **Changing what the janitor decides.** Its rules stay; this RFC changes when each check runs.
- **Monitoring inside sandboxes.** Running builds already report through the event log. Parked builds, most of the janitor's work, have stopped sandboxes, and what they wait on happens on the forge or in the store. A sandbox kept alive to watch GitHub is the same poll with a compute bill.
- **Replacing the event log or the reducers.**
- **Ticket-source change notification.** Intake stays a ready-scan poll (§10).
- **A GitHub App.** Repository webhooks first (§5.4).

## 4. What exists today

Facts from the code at 1.24.0 the design builds on:

| Fact | Where | Consequence |
|---|---|---|
| `listBuildsChangedSince(repo, position)` returns builds whose change position passed `position`, each once at its latest position, plus the head; it reads no event rows | `store/types.ts`, `store/build-feed.ts` | A bounded "what changed" read exists. Only carried parked admissions use it; every pass still lists every build (`RepoViewStore.refresh`) |
| `dispatcher.pass-cursors` and `dispatcher.work-deferred` (up to 64 items) carry rotation and cut work between passes | `events/repository.ts`, `dispatcher.ts` | Two separate carry mechanisms this design merges |
| Failure backoff (`janitorDue`) and node idle polling (600 s idle, then every 120 s) gate some visits; leaf visits are never gated | `kernel/janitor-failure.ts`, `dispatcher.ts` | Clock-driven checks exist but aren't unified |
| The GitHub forge sends `If-None-Match`, but its ETag cache is in process memory, rebuilt per dispatch run and cleared by any write | `ports/forge/github.ts` | No ETag survives a hosted invocation |
| The hosted cron route is GET only, `maxDuration = 300`, generated, and runs every selected repository in sequence | `hosted-store-service/app/api/dispatch/route.ts`, `hosted-dispatcher/src/dispatcher.ts` | No per-project trigger and no inbound webhook code |
| A repository lease (60 s TTL, renewed every 20 s) makes a second invocation yield | `cli/dispatch.ts` | A trigger mid-pass does nothing today |
| `GITHUB_*` and `GH_*` names are reserved; project secrets are encrypted rows resolved per tick | `secret-name.ts`, `postgres-store/src/project-secrets.ts` | A webhook secret can be a project secret under a non-reserved name |
| Every janitor visit calls `tickets.get` for target observation | `dispatcher.ts` | A ticket-source read per build per pass |
| #1481 meters every janitor operation: time, calls by kind, and whether it changed state | `processes/janitor-meter.ts` | The baseline and the acceptance measure for this design |

## 5. Design

### 5.1 Foreign changes are the signal

A build needs attention when someone other than the dispatcher wrote to it: a runner finished a phase, an operator answered or held it, a child merged, a webhook reported a forge change. The dispatcher's own writes (`target.distance`, poll checkpoints, settlement facts) are consequences of a visit, not reasons for another.

- **Store change.** Each build gains a *foreign change position*: the change position of its latest event whose actor kind is not `dispatcher`, maintained in the same transaction as the event. `listBuildsChangedSince` gains a `foreign` option that compares that position instead. Additive: existing callers are unaffected.
- **Actors today.** The dispatcher already appends as `dispatcher` in 129 of its 143 write sites. The other 14 append as `kernel`: settlement facts recorded on a runner's behalf, such as an ended execution. Those are build progress and correctly count as foreign. Ticket 1 audits every site and changes any `kernel` write that is purely the dispatcher's own bookkeeping.
- **Rule for visits.** A visit that needs a follow-up it caused itself sets a timer (§5.3), possibly due immediately, instead of relying on its own write to re-queue the build.
- **Why actor and not position bookkeeping.** Comparing positions after a visit cannot tell an own write from a foreign one that interleaved with it, and missing a foreign write loses work. Filtering by actor in the store is exact.

### 5.2 Dispatcher state

One repository fact carries everything a pass hands to the next, replacing `dispatcher.pass-cursors` and `dispatcher.work-deferred`:

| Field | Meaning | Bound |
|---|---|---|
| `watermark` | Foreign change position handled through | One value |
| `pending` | Builds read from the feed but not finished: cut by the deadline or failed transiently | Active builds |
| `timers` | Next due time and reason per build | Active builds |
| `tickets` | Cut ticket preparations and start requests, as today's carry | Today's cap |

- A pass reads it once (one reduced value) and writes it once, only when something changed. An idle pass writes nothing.
- The watermark advances to the feed head read at pass start. A build in the feed that the pass doesn't finish goes into `pending`, so advancing the watermark never drops work.

### 5.3 Timers

Every clock-driven check becomes a timer the dispatcher sets in its state: failure backoff, node idle polling, optimization hours budgets, provider-dependent retries, the forge safety poll (§5.5), and follow-ups a visit asked for. A due timer queues its build. Setting a timer is a dispatcher-state change, not a build event, so timers never move the foreign change position.

### 5.4 Forge signals

**Signal facts.** A webhook delivery becomes a `forge.signaled` fact on each affected build's journal, with the delivery id, event kind and subject (PR number, ref, head SHA). It records what the forge said, not what it means. Its actor is `{kind: 'ingester', source: 'github'}`, so it moves the foreign change position and the build enters the next pass's feed. Every decision still re-reads current forge state, as visits do today.

| Forge event | Builds signaled | Janitor checks it triggers |
|---|---|---|
| `pull_request` (closed, reopened, edited, synchronize) | The build owning the PR | PR check, merge settlement, native auto-merge cancellation, attachment reclaim |
| `check_suite`, `check_run`, `status` | The build whose head SHA matches | PR check (CI and landing decision) |
| `push` | Builds targeting the pushed branch, and the node whose branch it is | Target observation, target distance, node cascade and integration, PR check (mergeability, since GitHub sends no mergeability event) |
| `issues` (edited, labeled, unlabeled) | The build claiming that ticket | Ticket target observation |

A build whose newest fact is already an unhandled signal of the same kind is not signaled again, so a burst of check runs or pushes costs one visit.

**Endpoint.** A route in the hosted service, per project:

1. Verifies `X-Hub-Signature-256` with the project's webhook secret (project secret `AB_FORGE_WEBHOOK_SECRET`). Unsigned or mismatched deliveries are refused and counted.
2. Maps the payload to builds through the build digests (one reduced read, no event rows).
3. Appends signal facts and records the delivery time for health (§5.5).
4. Triggers a dispatch for that project (§5.6) and returns. It does no forge, git or provider work.

**Registration.** A repository webhook, configured per repository. `ab forge webhook` creates or verifies it through the forge API when the token may manage webhooks (classic `admin:repo_hook` scope, or the fine-grained Webhooks permission), stores the generated secret as the project secret, and sends a `ping`. Without that scope it prints the URL, secret name, content type and event list to configure by hand. A GitHub App is a later RFC.

### 5.5 Safety poll and delivery health

- Every build that waits on the forge (an open PR, or a target that can move) carries a safety-poll timer, so it is visited at least once per interval without any signal.
- **Interval.** Every pass while delivery is unverified, which is today's behavior. `policy.forgeSafetyPollSeconds`, default 600, once verified.
- **Verified** means the endpoint recorded a delivery or `ping` for the repository within the last 24 hours, and none of the last three safety polls found an unannounced change.
- **Unannounced change.** A safety poll whose PR check, target observation or ticket target observation changes state, with no signal of the matching kind since the build's previous visit. #1481's meter already records whether an operation changed state.
- **Degraded.** Three unannounced changes within a day raise one repository attention condition ("forge webhook delivery degraded") and drop the interval back to every pass until delivery is verified again.
- Safety polls keep today's in-process ETags. Making validators durable for hosted is a conditional follow-up (§11).

### 5.6 Triggering a pass

- **Hosted fast path.** The cron route gains a single-repository mode. After appending, the webhook endpoint requests it for that project with the cron secret and does not wait for the pass; the webhook response stays within its own short function duration. If another invocation holds the repository lease, the trigger yields as today; the running pass picks the signal up because it re-reads the feed between queue items (§5.7).
- **Cron stays** at once a minute, as the heartbeat for timers and unverified repositories. With the fast path, cron no longer sets forge-event latency.
- **Local wake.** The local loop's sleep becomes interruptible by a foreign change: against a local store it reads the change position every second (a constant read); against a remote store it long-polls the change position, a new request built on the same server wait loop `ab watch` uses. The 10 s interval stays as the maximum sleep, for timers.
- Local dispatchers have no endpoint, so forge-dependent builds stay on the every-pass safety poll. Their in-memory ETags already survive between ticks.

### 5.7 One prioritized work queue

Fixed stages, per-stage shares and the admission/intake floor give way to one queue the pass works in priority order until its deadline. Each item is one bounded unit of work for one build or ticket. Items come from the foreign feed, `pending`, due timers, and intake.

| Band | Work | Why |
|---|---|---|
| 1 | Settle ended executions; cleanup and release a build is blocked on | Frees slots and unblocks everything else |
| 2 | **Continuations:** a running build's next phase or relaunch | Work in flight that already holds a slot (#1488) |
| 3 | Signaled janitor visits, by build priority | Something changed |
| 4 | Admission of waiting builds, then intake of new tickets | New work, after work in flight |
| 5 | Due timers, including safety polls | Nothing is known to have changed |

- **Classification is bounded.** The pass reads digests only for builds in the feed, `pending` or due timers, and derives each one's band from status, phase and lease. No event rows.
- **Guarantees.** Every band gets its first item each pass. Bands 3 and 5 may each start new items only until half of the time left when they began has passed. Admission and intake therefore keep at least half of what remains after work in flight, while signals and safety polls cannot starve them or each other.
- **Mid-pass signals.** Between items the pass re-reads the change position (one constant read). If it moved, it reads the feed past its watermark and inserts the new builds at their band.
- **Cut work.** An item the deadline cuts goes to `pending` and is served first in its band next pass.

### 5.8 Kernel git work

Node integration preparation, cascade and restacks run kernel git inside the pass. This design runs them only when a child merged or the target moved, which is when they find work, but each run still costs what it costs today. Moving node git work into a launched worker is a conditional follow-up (§11), not part of this RFC.

## 6. Store read cost

Every recurring read the design adds or changes:

| Read | When | Cost per occurrence |
|---|---|---|
| Dispatcher state | Pass start | One reduced value, bounded by active builds |
| Change position | Pass start, between queue items; every second while a local loop sleeps | Constant; no event rows |
| Foreign feed past the watermark | When the position moved | Proportional to builds changed; no event rows |
| Digests for queued builds | Pass start and on feed growth | Proportional to queued builds |
| Build digests for signal mapping | Per webhook delivery | One reduced value; no event rows |

Removed from every pass: the listing of every build in `RepoViewStore.refresh`, the janitor's rotation over all builds, and `tickets.get` for builds no `issues` signal or timer names.

Proofs extend the in-memory read-budget harnesses in `packages/core/src/testing/`:
- An idle pass at 10 and at 1,000 builds performs the same reads and no writes.
- A pass with one foreign change reads one build's digest.
- A visit's own writes never re-queue its build.

## 7. SPEC and documentation changes

| Document | Change |
|---|---|
| `SPEC.md` §7.2 | Foreign change position and the `foreign` feed option |
| `SPEC.md` §7.6 | Change-position long-poll for local wake |
| `SPEC.md` §12 | Work queue, bands and guarantees, dispatcher state, timers, safety poll; retire stage shares, the floor, pass cursors and the deferred-work carry |
| `SPEC.md` §8.10 | Webhook registration and `ab forge webhook` |
| `docs/dispatcher-hosting.md` | Pass model, fast path, webhook setup, delivery health |
| `docs/configuration.md` | `policy.forgeSafetyPollSeconds` |
| Installed skills | `ab-guide` and `ab-operate` passages on passes, stages, deferral and the janitor, in all three copies |

## 8. Targets

- **Idle pass:** constant store reads, zero event-row reads, zero writes, zero forge, git and provider calls.
- **Per-pass cost:** proportional to foreign changes, pending work and due timers.
- **Continuation latency:** a build whose phase completed gets its next phase in the next pass, whatever the number of parked builds.
- **Forge event to action on hosted with verified webhooks:** p50 under 30 s, p95 under 2 minutes.
- **Without webhooks:** no worse than today on every measure.

## 9. Migration and tickets

Sequential root tickets with `blockedBy`, not a node: every step ships value on its own, and a node would hold all of it until the last child landed.

| # | Ticket | Blocked by | Ships |
|---|---|---|---|
| 0 | #1488: recovery ahead of admission in the current stage model | — | Immediate relief for running builds |
| 1 | Foreign change position and `foreign` feed option | — | Store primitive and read-budget proof |
| 2 | Dispatcher state, timers, change-driven visit selection; safety poll every pass | 1 | Idle cost constant for store-only waits; same behavior otherwise |
| 3 | Prioritized work queue replacing stages, shares, floor and carries | 2 | #1488 subsumed; mid-pass pickup |
| 4 | Forge signal facts, webhook endpoint, signature verification, `ab forge webhook`, delivery health | 2 | Signals feed the queue |
| 5 | Hosted single-repository fast path | 3, 4 | Seconds of forge latency |
| 6 | Widen the safety poll on verified delivery | 4 | Forge calls drop to signaled builds plus one poll per interval |
| 7 | Local wake on foreign change | 2 | Local phase-to-phase latency drops from up to 10 s to about 1 s |

Every scenario test written for #1404, #1417, #1432, #1460, #1477 and #1488 must pass unchanged against ticket 3.

## 10. Out of scope

- **Ready-ticket notification.** Intake keeps its ready scan; `issues` signals cover target observation for claimed tickets only.
- **Configurable route duration.** Letting a deployment raise the generated route's 300 s limit is independent and useful on its own.
- **Non-GitHub forges.** The local-git forge and any plugin forge stay on the every-pass safety poll.

## 11. Measurement and conditional follow-ups

#1481's per-operation meter (`janitor:` pass lines, `ab build status` samples) is the baseline and the acceptance measure:

- **Before ticket 2:** record, per operation, the share of visits that changed nothing on this repository and on Flint. That share is the cost the design removes.
- **After ticket 2:** an idle pass shows zero janitor operations.
- **After ticket 6:** forge calls per pass scale with signals, not builds, and the unannounced-change count stays at zero on a verified repository.

Two follow-ups are filed only if the measurement calls for them:

- **Durable forge validators** for hosted safety polls, if safety polls still account for more than a quarter of forge time after ticket 6.
- **A kernel git worker** for node integration, if signaled node visits still exceed a quarter of a pass's work window.

## 12. Risks

- **Missed signals become lag.** Bounded by the safety poll and surfaced by delivery health.
- **Signal storms** from pushes to busy targets. Coalescing and band caps bound them.
- **Actor misattribution.** A dispatcher write recorded under a foreign actor would re-queue builds forever. The read-budget proof that own writes never re-queue covers it.
- **Deployment burden.** Webhook setup per repository; everything works without it, at today's latency.
- **Ticket 3 is a large replacement.** The stage model encodes fixes from 1.14–1.23. Requiring their scenario tests unchanged is the guard.
