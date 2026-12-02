# RFC 0008 — Event-driven janitor and dispatch

**Status:** draft, 2026-12-02. This is not decided design: `SPEC.md` describes the running system until a ticket that builds a section of this RFC amends it. The draft is deliberately incomplete. It will be revised once the janitor profiling from #1481 has production numbers, and open questions are marked `[OPEN]`.

**Hat:** product. Webhook ingestion, signal facts, the dispatcher's signal queue and the safety poll ship to every user. How a particular repository registers its webhook is deployment configuration.

---

## 1. Problem

The dispatcher learns about the outside world by polling. Every pass, the janitor visits every build that still has work: it reads the PR, checks whether the target branch moved, measures distance, starts restacks, settles merges and cleanup, and drives node integration. It does this whether or not anything changed.

That cost scales with the number of builds, not with the number of changes. On defrex/flint's hosted service (2026-12-01/02):

- A janitor visit costs about 25–35 s for a leaf and 100–120 s for an integration node. Store reads account for only a fraction of that; the rest is forge calls, kernel git and provider calls.
- A bounded hosted pass has about 250 s of work time. With 8–10 builds, the janitor alone filled it. Intake, relaunches and admission never ran, and builds stalled for hours (#1404).
- Releases 1.15.0–1.23.0 turned the stall into lag. The janitor has a capped share and rotates, and admission and intake have a reserved floor. But each build is now visited only every 4–5 passes, about every 20–25 minutes. A merged PR, a moved target, a finished CI run or a needed cleanup waits that long to be noticed.
- On 1.23.1 the janitor still overruns: an in-flight visit isn't cut off, and recovery, the stage that launches a running build's next phase, comes after it with no reserved time. In passes where the janitor ran 78–200 s, recovery launched nothing; a finished implement waited over 20 minutes for code review while admission launched new tickets (#1488).
- Even before the stall, the once-a-minute cron cadence was a noticeable lag between something happening on GitHub and the dispatcher acting on it.

Most janitor visits find nothing new. The lag and the cost both come from asking instead of being told.

## 2. Goals

- **Act on change, not on schedule.** A build is visited because something relevant to it changed, not because its turn in the rotation came up.
- **Latency in seconds for forge events.** "PR merged" to `build.completed`, "main moved" to a restack decision, "checks finished" to a landing decision: seconds when webhooks are available, not passes.
- **Per-pass cost scales with changes.** With no signals pending, a pass does a bounded amount of work regardless of how many builds exist (the store-read rules in `CLAUDE.md`, applied to forge and git work too).
- **Correctness doesn't depend on delivery.** A lost or delayed webhook delays work but never loses it. Durable state remains the only channel between processes.
- **Local dispatchers keep working** without a public endpoint.

## 3. Non-goals

- Changing what the janitor decides. This RFC changes when it runs, not its rules.
- Moving monitoring into sandboxes. Running builds already push progress through the event log. Parked builds, the bulk of janitor work, have stopped sandboxes, and what they wait on happens on the forge or in the store, not inside the VM. Keeping a sandbox running to watch GitHub would be the same pull with a compute bill attached.
- Replacing the event log or the reducers.

## 4. Where the janitor's inputs come from

| Janitor check | What changes it | Push source |
|---|---|---|
| PR merged / closed / reopened | Forge | `pull_request` webhook |
| CI / checks state | Forge | `check_suite`, `check_run`, `status` webhooks |
| Target branch moved (restack, distance) | Forge | `push` webhook on target branches |
| Node child merged into node branch | Store (child's `pr.merged`) | Store event |
| Operator answer, consent, hold, abort | Store | Store event |
| Runner exited, session ended | Store / runner | Store event |
| Merge settlement, workspace cleanup | Follows one of the above | Derived signal |
| Publication pending after execution end | Store | Store event |
| Provider liveness of a stopped sandbox | Provider | No push today; bounded safety poll |
| Ticket edits that change a claimed build's target | Ticket source | Webhook where the source supports it (GitHub issues, hosted tickets); otherwise poll |

`[OPEN]` The profiling in #1481 should confirm this table against real costs: which checks dominate, how often each finds a change, and which leftovers (for example node kernel-git work) stay expensive even when triggered only by change.

## 5. Design sketch

### 5.1 Signals are durable facts

A signal is a small repository-journal fact: `dispatcher.signal` with a subject (a build, a branch or a PR) and a cause (`forge.pr`, `forge.checks`, `forge.push`, `store.answer`, `safety-poll`, …). Signals carry no decision, only "look at this subject again". Facts, not derived state, as the event rules require.

- **Writers:** the hosted service's webhook endpoint, and the dispatcher itself when a store event implies work for another build (for example a child's merge signals its node).
- **Coalescing:** signals for the same subject collapse until handled. The reduced repository value holds a bounded set of pending subjects, not a growing list.
- `[OPEN]` Separate event type versus a field on existing facts; retention of handled signals.

### 5.2 Webhook ingestion

- The hosted service exposes a webhook endpoint per project, verifies the forge signature, maps the payload to subjects (PR number → build, pushed ref → builds targeting it, and so on), and appends signals. It does no other work in the request.
- Optional fast path: after appending, the endpoint may trigger a dispatch invocation for the repository instead of waiting for cron. The repository lease still guarantees a single active dispatcher.
- `[OPEN]` GitHub App versus repository webhook; secret storage alongside project secrets; behavior when the webhook is misconfigured (surface as repository attention).

### 5.3 The dispatcher works a signal queue

- Each pass first reads the pending-signal set (one bounded reduced read) and visits only those subjects, in priority order, within its share.
- Builds with no pending signal are not visited, except by the safety poll (§5.4).
- A visit that can't finish leaves its signal pending, so work carries forward without a separate mechanism. This subsumes much of the deferred-work hint from #1406/#1415.
- A completed phase is itself a store-event signal, so continuing a running build is queued work with its own priority, not something reached only after the janitor finishes (#1488).
- Running stages keep their current semantics; only the selection of what to visit changes.

### 5.4 Safety poll

- Every build with work is still visited at least once per safety interval (`[OPEN]` around 10–15 minutes), using conditional forge requests (ETags) so an unchanged PR costs a 304.
- Covers lost webhooks, sources without webhooks, provider liveness and anything §4 lists as poll-only.
- The safety poll is itself a signal source (`safety-poll`), so it flows through the same queue and the same bounded per-pass cost.

### 5.5 Local dispatchers

- A local dispatcher has no public endpoint, so it runs on the safety poll at a shorter interval, plus store events (local writes are already visible).
- `[OPEN]` Optional relay: a hosted store or forwarding service receives webhooks and writes signals into the shared store a local dispatcher reads.

## 6. Cost and latency targets

- **Idle pass:** zero forge calls, zero event-row reads, one bounded reduced read of the pending-signal set.
- **Per-pass cost:** proportional to signals handled, capped by the pass's shares.
- **Forge event to dispatcher action:** p50 under 30 s and p95 under 2 minutes on a hosted deployment with webhooks.
- **Without webhooks:** no worse than one safety interval.
- `[OPEN]` Targets to be calibrated against #1481's data.

## 7. Migration

1. Profiling (#1481) lands and produces production numbers.
2. Signals and the queue land with the safety poll set to "every pass". That's today's behavior, behind the new mechanism.
3. Webhook ingestion lands. The safety interval widens for repositories with verified webhook delivery.
4. Stage shares and the deferred-work hint are simplified where the signal queue now covers them.

`[OPEN]` Ticket split along these seams once the draft is revised.

## 8. Risks

- **Missed signals become lag.** Bounded by the safety poll; needs monitoring of webhook delivery health.
- **Signal storms.** A push to a busy target branch signals every build targeting it; coalescing and per-pass caps bound it.
- **Two sources of truth.** Signals only trigger visits; every decision still re-reads current forge and store state, as visits do today.
- **Deployment burden.** Webhook setup per project; mitigated by keeping the poll path fully functional.

## 9. Open questions

Collected from the sections above, plus:

- `[OPEN]` Should node kernel-git work (compare, integration preparation, cascade) move to a separate worker or the sandbox, given it stays expensive even when change-triggered?
- `[OPEN]` Does the hosted cron cadence stay at one minute once webhooks can trigger invocations directly?
