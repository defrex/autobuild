---
title: Troubleshooting
group: reference
order: 18
description: "Diagnose configuration, idle dispatch, authentication, stalled builds, sandbox recovery steps, and project selection."
---

# Troubleshooting

Start from the symptom and recorded state. Your operator agent inspects the CLI and suggests fixes; you manage dispatcher processes and credentials.

Local dispatch checks selected primary and alternate account credentials before
taking the repository lease. Supply the configured environment slot or a local
ChatGPT login (`bun ab accounts login NAME --local`). Hosted account absence
appears once in repository attention: set `bun ab secrets set VARIABLE`, or
renew with `bun ab accounts login NAME --project`. The next tick resumes without
per-build retries or infrastructure-attempt consumption. Unused accounts do not
block startup; present rejected credentials keep their rejection attention.
See [account admission and remedies](accounts.md#dispatcher-admission).

## Invalid configuration

**Symptom.** Startup reports a TOML syntax error, invalid config with field paths, or a runtime-routing error naming a role.

**Cause.** Malformed TOML, misplaced fields, inconsistent step definitions, or runtime and model settings inherited from `roles.default`.

**Fix**, in order:

1. Repair TOML syntax.
2. Fix every schema path the error names in `autobuild.toml`.
3. Give each listed step a matching subtable and existing command names.
4. Inspect the merged default and child roles; each setting inherits independently.
5. Pick a supported model with `bun ab models` or the plugin's documentation.

```sh
bun ab models --available
bun ab init --validate
```

`bun ab dispatch --once` runs real work; use it only for a real tick.

## tick: idle with expected work

**Symptom.** Plain dispatch prints `tick: idle` while you expect a ticket or harvest to start.

**Cause.** An admission or workflow gate is closed.

**Fix.** Inspect state, then check the gates:

```sh
bun ab repository status
bun ab builds --queued
bun ab harvest status
```

- **Intake and pause:** intake on, repository not paused. Resume a deliberately paused repository only when work should proceed.
- **Ready state:** ticket in the exact ready state with every required label.
- **Blockers and destination:** blockers done, target node open, required changes in the destination. A target node built by another dispatcher's store never opens here; see [several dispatchers](build-store.md#several-dispatchers-on-one-repository). `ab repository status` lists the queue diagnostics.
- **Claims:** claimed tickets aren't reclaimed.
- **Forge cooldown:** `forge landing/polling paused until <reset>` means a GitHub rate limit holds forge work until that reset, whether a request was refused or a successful response reported the quota exhausted. `forge rate limit <resource>` lines show the last observed quota and when it was seen.
- **Capacity:** a build holds a slot while Autobuild owes its next move. Paused builds, builds blocked on a question once nothing is still working on them, builds waiting for a merge decision or on other tickets, and idle collecting nodes hold none. An answered or resumed build, a finished build that must re-verify or reconcile, and a build whose ticket wait ended wait as parked work for a slot ahead of claims at its level; higher-level work, including higher-level ready tickets, goes first, and `ab priority <slug> urgent` expedites a waiting build. Occupancy never exceeds `capacity`.
- **Harvest:** check the acknowledged harvest gate and unclaimed observations. Harvest triggers at `policy.harvestThreshold` observations, or `policy.harvestMaxDrift` other merged builds since the oldest observation (zero disables drift), and uses no build slot.
- **Bounded passes:** a hosted invocation also prints `stages:`. If `intake` is missing from it, see [a stage keeps stopping at the work deadline](#a-stage-keeps-stopping-at-the-work-deadline).

## Worktree destination not isolated

**Symptom.** Dispatch shows `new build worktrees cannot be provisioned: build worktree root … is not isolated` or `… resolves inside the checkout`, and new builds record a workspace-stage dispatch failure.

**Cause.** Local build worktrees must sit outside the checkout's package ancestry. The destination under `$XDG_STATE_HOME/autobuild/worktrees/` resolves inside the checkout, or a directory above it holds `node_modules`.

**Fix.** Set `XDG_STATE_HOME` to an absolute directory outside the checkout with no `node_modules` above it, remove the stray `node_modules` the message names, or select a local store outside the checkout. Builds already in a worktree keep running and release meanwhile.

## Authentication failures

**Symptom.** Ticket requests, forge operations, agent launches or hosted reads report missing or rejected credentials. Each service has its own credential and scope.

| Component | Check |
|---|---|
| Linear | `LINEAR_API_KEY`, team and workflow states, in the actual process environment or supported `.env` |
| GitHub | `gh auth status` and repository permissions; test Git fetch and push separately. With `source = "github"` tickets, the same token needs Issues read and write |
| Agent providers | The effective role's runtime: `codex login` when the Codex diagnostic asks; for Pi, provider login and the provider-qualified model; for Antigravity, sign in with `agy` or check `GEMINI_API_KEY` and `modelProvider` |
| Hosted store | `bun ab connect` for service, project and credential status |

- **Provider refusals.** Fix permission, billing and quota failures on the provider side.
- **Hosted credentials.** Reconnect on the affected host and user when saved credentials are missing or rejected. `AB_STORE` and `AB_TOKEN` override the saved store URL and credential. Build and session grants have narrower authority.

[Build store](build-store.md#shipped-adapters) covers saved credentials and store-selection precedence. Keep secrets out of diagnostic reports.

## Stuck or wedged builds

**Symptom.** A build stops advancing, often after an interruption.

**Cause.** Escalated, paused, waiting on merge gates, starting a runner, or recovering an expired lease. A quiet log isn't a crash.

**Fix.** Inspect the build, reading status, progress and lease health separately:

```sh
bun ab build status my-build
bun ab builds --queued
```

- **Held lease:** something owns the build live.
- **Old progress:** nothing recent was recorded.
- **Absent lease:** often a runner still starting.
- **Expired lease on actionable work:** the lease sweep recovers it. A merged or closed PR may instead be waiting on completion bookkeeping.

| State | Action |
|---|---|
| Cleanly paused | `bun ab resume my-build` |
| Open escalation | `bun ab answer my-build "guidance"`, or a retry resolution from `bun ab help answer` |
| Process recovery needed | You stop and drain the dispatcher cleanly, then restart it |

- A restart doesn't clear escalation gates.
- Terminal builds can't restart, and abort is irreversible.

See [answering blocked builds](operating.md#answer-and-pause). Preserve event logs; let the kernel manage leases and recovery.

## Infrastructure escalation names a recovery step

**Symptom.** `infrastructure.failed`, or an escalation reading `maxInfrastructureAttempts (N) exhausted during reconcile at step resume`, on a remote sandbox build.

**Cause.** Workspace recovery failed at the named step:

| Step | What failed | Action |
|---|---|---|
| `resume` | Cold resume of a stopped sandbox | Usually transient latency. Answer with a retry resolution, or raise `recoveryTimeoutMs` within the hosted invocation budget. |
| `fence` | Proving the sandbox's execution stopped | Check provider status for the sandbox, then retry. |
| `preserve` | Inspecting or pushing the sandbox's commits | Check forge credentials and the branch, then retry. |
| `cleanup` | Stop, snapshot purge or delete | Check the sandbox and its snapshots in the provider, then retry. |

A step the invocation deadline defers is not a failure:

- It charges no infrastructure attempt.
- The dispatch log names it: `build <slug>: <step> deferred by the invocation budget`. The step is `provision`, `launch` or a recovery step.
- The tick counts it as `recoveryDeferred` (or `provisioningDeferred`) and never reports `tick: idle`.
- The build keeps its slot, and the next invocation runs it first.
- A `launch` the deadline cut never waits on a lease TTL. Teardown fences the sandbox when the start was requested, then releases the lease; the next invocation's first stage finishes whatever teardown couldn't.

See [Vercel sandbox recovery](configuration.md#vercel-sandbox).

A ticket preparation the invocation deadline carries is not a failure either:

- The dispatch log names the ticket: `ticket <id>: preparation carried by the invocation budget`.
- The tick counts it as `preparationsCarried`, and the `stages:` line shows it, for example `tickets 0/22 carried FLINT-1490`.
- The ticket isn't handed back to Ready and no other pass claims it. The next invocation prepares it first, before settlement.
- Don't retry, move or re-file the ticket.

## A ticket is carried on several invocations in a row

**Symptom.** The same ticket logs `preparation carried by the invocation budget` on several invocations in a row, and no build is created.

**Cause.** The deadline keeps cutting its preparation even though it runs first, so one preparation outlasts the hosted invocation budget. The usual culprit is a slow tracker claim or spec authoring.

**Action.** Report it to the instance operator with the stage the carry line names, such as `(claim)`. Retrying the ticket doesn't help.

## A build stays STARTING with repeated deferral lines

**Symptom.** The same build logs `resume`, `provision` or `launch deferred by the invocation budget` on several invocations in a row, and stays STARTING.

**Cause.** Even with the build served first, the hosted invocation budget can't fit the work. A provision needs about 150 s; a resume needs about 105 s by default (a realistic resume plus the cleanup reserve).

**Action.** Report it to the instance operator: the invocation budget is too small for this work. Retrying the build doesn't help.

A repeating `fence deferred by the invocation budget` line with an infrastructure failure at step `fence` is different: the provider can't confirm the sandbox stopped, so the cut launch's lease is kept and nothing relaunches. Check the sandbox in the provider.

## A provision is cut off at teardown on several invocations

**Symptom.** A STARTING build records `provisioning abandoned at dispatcher teardown during <stage> after <N>s` on more than one invocation.

**Cause.** The provision is longer than one invocation. That is normal: each invocation resumes the same sandbox after its last completed stage, at the commit it cloned, so the provision still finishes.

**Action.** If the same stage repeats, it outlasts the invocation or hangs, for example a `provisioning` step stuck on an unreachable package mirror:

1. Set that step's `timeoutSeconds` below the invocation budget. A hang then fails promptly as a charged infrastructure failure with its output, and escalates after `maxInfrastructureAttempts`.
2. Report the stage to the instance operator.

## A sandbox provisioning command fails or times out

**Symptom.** `bun ab build status`, `dispatch.failed`, a `requires dispatcher-authorized cleanup` message, an infrastructure failure, or a setup escalation quotes `sandbox command <cmd> exited <N>` or `sandbox command <cmd> exceeded its <T>s provisioning timeout after <E>s`.

**Reading it.** The message carries:

- `stage:` the provisioning stage, such as `checkout`, `bun install`, `system provisioning step <name>`, `dependency install` or `runtime bootstrap <runtime> preflight`
- `argv:` the command line, with tokens, passwords and authorization headers redacted
- `cwd:` the guest working directory
- `stderr (tail):` and `stdout (tail):` the last lines of output, or `output: unavailable (…)` when it could not be read

**Action.**

- **Exit status:** fix the cause the stderr tail names. For a `provisioning` step, reproduce with `bun ab init --validate`.
- **Timeout:** check the upstream service the step depends on. Raise its `timeoutSeconds` (at most 840) only when it is genuinely that slow.

## A stage keeps stopping at the work deadline

**Symptom.** Hosted invocations log `tick: work deadline reached during <stage>`, or `ab repository status` shows `last pass stages: … stopped by the work deadline during …` on pass after pass.

**Reading the lines.** Every bounded pass prints one `stages:` line, for example:

```text
stages: settlement 3.1s 6/11 (executions 5/9, harvest 1/2, sandboxes 0/0) · janitor 131.4s 4/12 (share) · sweep 40.2s 9/9 · intake 12.0s 1/1
```

- **Time and items:** each stage's seconds and the items it reached out of those it listed.
- **`(share)`:** the stage used its share of the window and stopped starting items. A stage before admission also stops at the admission and intake floor, and admission stops at intake's reserve. Execution, harvest and sandbox settlement, hand-backs, dispatch recovery, resume and the lease sweep serve recorded unreached identities first on the next invocation, resolving them against current facts. A gate before an item starts retains that item and the remaining suffix; completed or disappeared items drain from the obligation. The janitor keeps the builds it didn't reach pending and visits them first next invocation. Priority-ordered loops (node admission, start requests, ready tickets, ticket waits) start from the top again.
- **`(deadline)`:** the work deadline stopped the pass inside that stage. The `tick: work deadline reached during …` line names the part in flight, such as `settlement: harvest 1 of 2 (6 of 11 overall)`.
- **Parked admissions:** a stage that decided parked builds names them after its items, grouped by outcome, each with its level, for example `sweep 41.0s 12/30 (waits 0/0, sweep 12/30) (share) admitted a-fix high; deferred b-docs normal`.
  - `deferred`: the build waited for one of two things:
    - This pass's intake to rank ticket claims.
    - At any level, start requests that admission hadn't evaluated yet, when their reservations alone left no free slot. After intake's scan the pass decides the build again. By then admission has ended, and only the requests it could evaluate still reserve a slot.
  - `carried`: that intake didn't finish, so a later pass decides the build without waiting for intake. A `build <slug> (<level>): parked admission carried to the next pass` line names it too.
  - `admitted`: the build took a slot. A carried build is decided on the next pass's `deferred` stage when that pass can rebuild slot occupancy, otherwise on its ordinary `sweep` visit. Either way it's admitted only into a free slot that higher-level ticket demand, start requests or waiters don't take.

  `ab priority <slug> urgent` isn't needed to unstick such a build.
- **Continuations:** a stage that launched or carried builds owed their next run appends their counts, for example `continuations 9.4s 3/5 continuations launched 3, carried 2`. Continuations launch before waiting builds are admitted or tickets are claimed. A carried continuation is normal under load: the next invocation launches it first, in its `deferred` stage, and a `build <slug>: launch deferred by the invocation budget; …` line names it.

**Cause.** One visit in the named stage takes most of the window: usually a slow forge or provider call for one build. In `admission` or `intake`, it means one visit outlasted the floor those stages are guaranteed, such as a ticket-source lookup slower than the intake reserve.

**Action.** Report the stage and part to the instance operator with the `stages:` lines from several invocations. A stage stopped by `share` alone is normal under load.

**Reading the janitor breakdown.** A pass that visited builds also prints a `janitor:` line: a bounded pass after its `stages:` line, a watch or foreground pass only beside a printed `tick:` line. Quiet watch passes and passes with no visits print none. `ab repository status` shows the latest as `last pass janitor:`. For example:

```text
janitor: 4 visits 131.4s — PR check 62.0s ×4 (forge 18, store 22; changed 1) · target distance 40.1s ×3 (git 9)
```

- **Per operation:** total seconds, `×` the visits that ran it, and its calls by kind: `forge`, `store`, `git`, `provider`, `tracker`.
- **`changed N`:** visits where the operation found a change and wrote. An expensive operation that rarely changes anything is polling.
- **A slow build:** `ab build status <slug>` lists its newest visits with the same breakdown.

## Store traffic burst or database pressure

**Symptom.** The store's database is saturated, store requests answer `503`, or request volume jumps with no obvious cause.

**Reading the lines.** Every Autobuild client names itself on store and ticket requests with the [`X-Autobuild-Caller` header](remote-store-protocol.md#1-transport-and-conventions). The hosted store service logs one `"type":"autobuild.store-request"` line per request:

```json
{"type":"autobuild.store-request","method":"GET","path":"/repos/…/events","backend":"store","status":200,"ms":41,"caller":{"kind":"dispatcher","run":"host-dispatch-a1","stage":"janitor"},"principal":{"kind":"project","purpose":"dispatcher","credential":"…"}}
```

- **`caller.kind`:** `dispatcher` (with `invocation`, `run` and pass `stage`), `runner` (`build` or `harvest`, with the build slug or harvest run), or `operator` (`cli`, `mcp` or `web`).
- **`caller.stage`:** the pass stage that made the request, `setup` before a hosted run starts, or `teardown`. Work a stage starts, such as provisioning or a harvest trigger, carries that stage.
- **`caller: null`:** an older client or a non-Autobuild caller. `principal` still names the credential kind.

**Cause.** Usually one caller polling or replaying: a stage revisiting many builds, an operator watch, or an older client.

**Action.** Count a window of lines by `caller.kind` and `caller.stage` (or `caller.run`, `caller.build`), and report the callers and stages that dominate to the instance operator with a few sample lines.

## Remote project access

**Symptom.** Remote requests refuse a project despite a configured URL.

Run `bun ab connect` to check the instance, normalized origin and credential.
Reconnect on this host/user if credentials are missing or rejected. A project
must be actively registered with the instance; data alone grants no access.
If access remains refused, give the instance operator the project identity and
sanitized error. See the [authentication contract](remote-store-protocol.md#7-authentication-and-project-authority).
