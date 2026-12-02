# RFC 0008 — Event-driven dispatch

**Status:** draft, 2026-12-02 (revision 2). This is not decided design: `SPEC.md` describes the running system until a ticket that builds a section of this RFC amends it. Revision 2 grounds the design in the code as of 1.24.0 and in #1488. The cost and latency targets wait for production samples from the janitor profiling that shipped in 1.24.0 (#1481); those points are marked `[DATA]`. Open decisions are marked `[OPEN]`.

**Hat:** product. The change feed, timers, work queue, webhook ingestion and safety poll ship to every user. How a particular deployment registers its webhook is deployment configuration.

---

## 1. Problem

The dispatcher learns about the world by sweeping. Each pass walks fixed stages in a fixed order: deferred → settlement → preparations → janitor → recovery → sweep → admission → intake. The janitor visits every build with work, and each visit re-asks the forge, the ticket source, git and the provider whether anything changed. Cost scales with the number of builds, not the number of changes, and the order of stages, not the urgency of the work, decides what waits.

Evidence from defrex/flint's hosted service, 2026-12-01/02:

- **Cost.** A janitor visit took about 25–35 s for a leaf and 100–120 s for an integration node. Caller-attributed store logs put the store at about 13 s of a 100 s janitor stage; the rest is forge, kernel git and provider calls.
- **Starvation (#1404).** With 8–10 builds, the janitor filled the whole pass. Intake, relaunches and admission never ran, and builds stalled for hours.
- **Lag (1.15.0–1.23.0).** Stage shares, rotation and a reserved admission/intake floor turned the stall into lag. Each build was visited every 4–5 passes, about 20–25 minutes, so a merged PR, a moved target or a finished CI run waited that long to be noticed.
- **Inversion (#1488).** The floor protects new work, not work in flight. Recovery, the stage that launches a running build's next phase, runs fifth and gets a quarter of what the first four stages leave. In one Flint pass deferred (54 s) and settlement (49 s) left recovery about 4 s: 1 of 16 waiting builds launched, while admission and intake ran in full. Five of eight active builds sat between phases; one finished implement 20+ minutes before code review started.
- **Cadence.** Even when nothing is starved, a once-a-minute cron (or the local loop's 10 s sleep, which no store write can interrupt) is the floor on how fast anything happens.

Most visits find nothing new. Lag, cost and starvation all come from sweeping and asking instead of being told and prioritizing.

## 2. Goals

- **Act on change.** A build is visited because something relevant to it changed or a timer it set came due, not because a rotation reached it.
- **Prioritize work in flight.** A running build's next step outranks starting new work, and urgency, not stage order, decides what a pass does first.
- **Seconds of latency for forge events** where webhooks are available.
- **Idle cost is constant.** With nothing changed and nothing due, a pass makes a constant number of store reads, zero event-row reads, zero forge calls and zero git or provider work, however many builds exist.
- **Correctness doesn't depend on delivery.** A lost webhook delays work but never loses it. Durable state stays the only channel between processes.
- **Local dispatchers keep working** without a public endpoint.

## 3. Non-goals

- **Changing what the janitor decides.** Its rules stay; this RFC changes when each check runs and what triggers it.
- **Moving monitoring into sandboxes.** Running builds already report through the event log. Parked builds, most of the janitor's work, have stopped sandboxes, and what they wait on happens on the forge or in the store. A sandbox kept alive to watch GitHub would be the same poll with a compute bill attached.
- **Replacing the event log or the reducers.**
- **Fixing #1488 first.** #1488 should ship on its own as a near-term patch (recovery ahead of admission). §5.4 subsumes it.

## 4. What exists today

Facts from the code at 1.24.0 that the design builds on:

- **A bounded change feed.** `getRepoChangePosition` and `listBuildsChangedSince` answer "which builds changed since position P" without reading event rows. Only carried parked admissions use them today. Every pass still starts with `RepoViewStore.refresh`, which lists every build.
- **Per-pass cursors and a carry.** `dispatcher.pass-cursors` resumes each rotated loop where the last pass stopped. `dispatcher.work-deferred` carries up to 64 cut items into the next pass's first stage.
- **Some visits are already gated by time.** Failure backoff (`janitorDue`), and node idle polling by activity key (600 s idle, then every 120 s). Leaf visits are never gated.
- **Forge conditional requests exist but don't last.** The GitHub adapter sends `If-None-Match` and counts 304s, but its ETag cache is an in-memory map built fresh for every dispatch run and cleared by any write. No ETag survives a hosted invocation. Only the GitHub ticket source keeps validators durably, on local disk.
- **No inbound webhooks.** The hosted service has a GET cron route (`maxDuration = 300`, generated, not user-editable) that runs every selected repository in sequence. There is no per-project trigger and no signature verification code.
- **One dispatcher per repository.** A repository lease (60 s, renewed every 20 s) makes a second invocation yield with `dispatcher.tick-yielded`. A trigger that arrives mid-pass does nothing today.
- **Credentials.** Forge tokens come from deployment environment, with per-repository overrides; `GITHUB_*`/`GH_*` names are reserved and cannot be project secrets. Project secrets are encrypted Postgres rows resolved per tick.
- **Ticket sources have no change notification.** Intake is a ready-scan poll (default every 60 s, sooner when a fingerprint changes). Separately, every janitor visit calls `tickets.get` for target observation.

## 5. Design

### 5.1 Three sources of work

A pass's work comes from three sources, each bounded:

| Source | What it carries | How the pass reads it | Cost when idle |
|---|---|---|---|
| **Change feed** | Builds whose journals moved since the dispatcher last handled them: phase completions, answers, consent, holds, aborts, runner exits, child merges, and forge signals (§5.2) | `listBuildsChangedSince(handledPosition)` | One constant position read |
| **Timers** | Builds that asked to be looked at again at a time: failure backoff, node idle polls, optimization budgets, safety polls | A reduced set of next-due times, read once | One reduced read |
| **Intake** | Ready tickets and start requests | Today's ready scan and start requests | Unchanged (§9) |

Store-originated work needs no new signal events: the fact that a build's journal moved is the signal. The dispatcher records the position it has handled through, and moves past its own writes so a pass's own `target.distance` or poll checkpoint does not re-queue the build. `[OPEN]` Whether to exclude self-writes by actor or by recording the position after each of the pass's own writes.

The janitor stops listing every build. Each pass visits the union of changed builds and due timers, and nothing else.

### 5.2 Forge signals are facts on the build's journal

A webhook delivery becomes an observation fact on each affected build's journal, for example `forge.signaled` with the delivery id, event kind and the subject it names (PR number, ref, check suite). It records what the forge said, not what it means: every decision still re-reads current forge state, as visits do today.

Appending to the build's journal moves its change position, so forge signals flow through the same feed as store events, with no separate queue.

| Forge event | Builds signaled | Janitor checks it triggers |
|---|---|---|
| `pull_request` (closed, merged, reopened, edited base, synchronize) | The build owning the PR | PR check, merge settlement, native auto-merge cancellation, attachment reclaim |
| `check_suite`, `check_run`, `status` | The build whose head SHA matches | PR check (CI and landing decision) |
| `push` to a branch | Builds targeting that branch, and nodes whose branch it is | Target observation, target distance, node cascade and integration, PR check (mergeability, since GitHub sends no mergeability event) |
| `issues` (edited, labeled) | The build claiming that ticket | Ticket target observation |

`push` to a busy target fans out to every build targeting it. Signals coalesce: a build with an unhandled signal gains nothing from a second one, so the endpoint skips the append when the build's newest fact is already an unhandled signal of the same kind.

### 5.3 Webhook ingestion

- **Endpoint.** A hosted route per project verifies `X-Hub-Signature-256` against the project's webhook secret, maps the payload to builds through the reduced build digests (bounded, no event rows), appends signals, and returns. It does no forge, git or provider work in the request.
- **Registration.** A repository webhook, not a GitHub App, for the first version: one per repository, secret stored as a project secret (a non-reserved name such as `AB_FORGE_WEBHOOK_SECRET`). An `ab` command creates or verifies the webhook through the forge API when the token allows it, and prints manual steps when it doesn't. `[OPEN]` A GitHub App later for multi-repository installs.
- **Delivery health.** The endpoint records the last delivery and the last `ping`. When a safety poll (§5.5) finds a change no signal announced, the dispatcher records it; repeated misses raise one repository attention condition ("webhook delivery degraded") and shorten the safety interval until deliveries are seen again.
- **Fast path.** After appending, the endpoint triggers a dispatch for that project only. This needs a single-repository invocation mode, which the cron route lacks today. If the repository lease is held, the trigger yields as today, and the running pass picks the signal up because it re-reads the change position between work items (§5.4). Worst case is the next cron minute.

### 5.4 One prioritized work queue per pass

Fixed stages and per-stage shares are replaced by one queue the pass works in priority order until its deadline. Each item is one bounded unit of work for one build or ticket.

| Priority | Work | Why |
|---|---|---|
| 1 | Settlement of ended executions; cleanup and release a build is blocked on | Frees slots and unblocks everything else |
| 2 | **Continuations:** the next phase of a running build (implement done, so code review; restacked, so verify) and relaunches | Work in flight that already holds a slot. This is #1488 |
| 3 | Forge-signaled and store-signaled janitor visits, by build priority | Something changed; react to it |
| 4 | Admission of waiting builds, then intake of new tickets | New work, only after work in flight is served |
| 5 | Due timers, including safety polls | Nothing is known to have changed |

- Between items the pass re-reads the change position (one constant read) and inserts new work at its priority, so a signal that arrives mid-pass is served in that pass.
- An item the deadline cuts stays unhandled in the feed or its timer stays due, so the next pass resumes it without a separate carry. This replaces `dispatcher.work-deferred` and the per-stage pass cursors.
- Starvation guard: each priority band gets at least its first item per pass, so a storm of signals cannot hold off admission forever. `[OPEN]` Whether admission and intake need a minimum share beyond that, once continuations come first.

### 5.5 Safety poll

- Every build that waits on the forge (open PR, or a target that can move) gets a safety-poll timer, so it is visited at least once per interval even without signals.
- The interval depends on delivery health: about every pass (today's behavior) without verified webhooks, widening to `[DATA]` (roughly 10–15 minutes) where deliveries are verified.
- Safety polls use conditional requests. To make that pay off on hosted, the forge's ETag validators become durable per repository (a bounded store value, not process memory), so an unchanged PR costs a 304 across invocations. `[DATA]` Whether durable validators are worth it depends on how much of a visit's forge time is unchanged reads.
- A safety poll that finds a change records it (§5.3 delivery health) and handles it like a signal.

### 5.6 Timers

Clock-driven checks become explicit due times the build records: failure backoff, node idle polling, optimization hours budgets, the safety poll, and provider-dependent retries. The dispatcher keeps the next-due time per build in a reduced repository value bounded by the number of active builds, and a pass reads it once. `[OPEN]` One reduced value versus a due-time field on the build digest.

### 5.7 Local dispatchers

- The change feed, timers and the queue work the same way locally. A local tick that finds nothing changed and nothing due costs one position read and one timer read.
- Without a public endpoint there are no forge signals, so forge-dependent builds stay on the every-pass safety poll. Locally the ETag cache already survives between ticks.
- The loop's 10 s sleep becomes interruptible by a change-position move, so a runner finishing a phase wakes the dispatcher instead of waiting out the sleep. `[OPEN]` Mechanism: a short local position poll or a long-poll on the remote store's change stream.
- `[OPEN]` Optional relay: a hosted endpoint receives webhooks for a repository whose dispatcher is local and writes signals into the shared store.

## 6. Kernel git work

Node integration preparation, cascade and restacks run kernel git in the dispatcher, and stay expensive when triggered only by change. Event-driven triggering runs them only when a child merged or the target moved, which is the only time they find work, but each run still costs what it costs today. `[DATA]` If #1481 shows node git work dominates even on signaled visits, move it into a worker the dispatcher launches like a phase (a sandboxed integration step) rather than running it inside the pass. Otherwise keep it in the pass.

## 7. Store read cost

Every recurring read this design adds or changes, per CLAUDE.md:

| Read | When | Cost |
|---|---|---|
| Change position | Pass start, and between queue items | Constant; no event rows |
| `listBuildsChangedSince` | When the position moved | Proportional to builds changed, not to builds or events |
| Timer set | Pass start | One reduced value, bounded by active builds |
| Build digests for signal mapping | Per webhook delivery | One reduced read; no event rows |
| Durable forge validators | Per forge read in a visit | Bounded per repository; read once per pass |

Removed: the per-pass listing of every build in `RepoViewStore.refresh`, and the per-visit `tickets.get` for builds no ticket signal or timer names. Proofs extend the existing in-memory read-budget harnesses: an idle pass at 10 and at 1,000 builds reads the same rows.

## 8. Targets

- **Idle pass:** constant store reads, zero event-row reads, zero forge, git and provider calls.
- **Per-pass cost:** proportional to signals handled and timers due.
- **Continuation latency:** a build whose phase completed gets its next phase within one pass, regardless of how many builds are parked.
- **Forge event to action:** with webhooks, p50 under 30 s and p95 under 2 minutes on hosted. `[DATA]` Calibrate against per-operation visit times.
- **Without webhooks:** no worse than today.
- `[DATA]` Fraction of today's janitor visits that find no change, per operation. That fraction is the cost this design removes.

## 9. Out of scope, noted

- **Ticket-source notification.** Intake stays a ready-scan poll. GitHub `issues` signals cover target observation for claimed tickets; a ready-ticket signal can come later.
- **Configurable route duration.** Letting a deployment raise the 300 s route is independent and useful on its own.

## 10. Migration and ticket split

Each step ships on its own and leaves the system working.

1. **#1488 (separate, now).** Recovery ahead of admission in the current stage model.
2. **Change-driven visit selection.** Handled change position, self-write exclusion, timers for existing clock checks, and the safety poll at every pass. Behavior equals today; idle cost drops to constant for builds that wait only on the store.
3. **Prioritized work queue.** Replace stages, shares, the floor, pass cursors and the deferred-work carry with §5.4. Largest step; mostly deletion once 2 lands.
4. **Webhook ingestion.** Signal facts, the per-project endpoint, signature verification, registration command, delivery health.
5. **Single-repository fast path.** Per-project trigger on the hosted dispatcher, mid-pass change re-reads.
6. **Widen the safety poll** where delivery is verified; durable forge validators if `[DATA]` supports them.
7. **Local wake-up.** Interruptible local sleep.
8. `[DATA]` **Kernel git worker** for node integration, only if §6's measurement says so.

`[OPEN]` Whether 2 and 3 are one node with children or sequential root tickets.

## 11. Risks

- **Missed signals become lag**, bounded by the safety poll, and visible through delivery health.
- **Signal storms** from pushes to busy targets: coalescing and the per-band first-item guarantee bound them.
- **Self-write loops:** a visit that writes would re-queue its own build without §5.1's exclusion. The read-budget proof must cover it.
- **Deployment burden:** webhook setup per repository; the poll path stays fully functional without it.
- **Migration risk in step 3:** the stage model encodes many fixes from 1.14–1.23 (#1404, #1417, #1432, #1460, #1477). Each one's scenario test must pass unchanged against the queue.

## 12. Open questions

Collected from above:

- `[OPEN]` Self-write exclusion: by actor, or by position after own writes (§5.1).
- `[OPEN]` GitHub App versus repository webhook beyond the first version (§5.3).
- `[OPEN]` Minimum share for admission and intake once continuations come first (§5.4).
- `[OPEN]` Timer storage: reduced value versus digest field (§5.6).
- `[OPEN]` Local wake mechanism and an optional relay (§5.7).
- `[OPEN]` Node versus sequential tickets for steps 2 and 3 (§10).
- `[OPEN]` Does the hosted cron cadence change once the fast path exists?
- `[DATA]` Safety interval, durable validators, kernel git worker, latency calibration, and the no-change fraction (§5.5, §6, §8).
