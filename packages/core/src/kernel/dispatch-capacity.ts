import type { TicketStartPriority } from '../events/repository'
import {
  priorityRank,
  START_TIERS,
  startTierOf,
  TICKET_PRIORITIES,
  type StartTier,
} from '../ports/tickets/priority'
import type { BuildPriority } from '../ports/types'
import type { BuildRecord } from '../store/types'
import type { BuildState } from './reducer'
import { integrationAdmissible, integrationNeedsRunner } from './integration-state'
import { proposeAdmissible, proposeRunDue, proposeStarted } from './optimization-admission'
import { waitParked, waitResumeDue } from './ticket-wait'
import { nodeMeasurementDue, nodeMeasurementNeed, pendingMeasurementRequest } from './measurement'
import { escalationCarried, type EscalationCarryInput } from './verify-stage-state'
import {
  reopenRestart,
  reopenSpecPending,
  reopenUnsettled,
  reviseSpecPending,
} from './reopen-state'
import type { PolicyConfig } from '../config/schema'
import {
  backpressureExplanation,
  openPrBackpressure,
  openPrBackpressurePolicy,
  type OpenPrBackpressure,
} from './open-pr-backpressure'

/** Repository-scoped, reduced facts (SPEC §12 "What holds a slot").
 *
 * A leaf takes a slot only by admission: its `build.created` (a ticket claim
 * or start request) or the dispatcher's `slot.admitted`. It holds the slot
 * while Autobuild owes its next move, whether or not a runner works, and
 * releases it as soon as it waits on the outside world (`leafOutsideWait`): a
 * human (an open escalation, an acknowledged pause, a `revise-spec` answer
 * awaiting its revision, a merge decision or hold), another ticket, or the
 * forge. An open escalation that work Autobuild started still outruns (a
 * verify stage's other members, a recorded launch or its execution:
 * `escalationCarried`) does not release it, and its answer releases nothing.
 * Release follows state; acquisition never does, so a leaf whose outside
 * wait ended asks for a slot (`slotRequest`) and holds none until it is
 * admitted again. Runner liveness plays no part in a leaf's hold (only launch
 * records and execution facts do), and its workspace never counts. A build
 * whose PR merged holds and requests no slot (`prMerged`). A node
 * holds a slot only once the dispatcher admitted it for a runner need it still has (`nodeHoldsSlot`); a workspace,
 * a lease or a provisioning marker never takes one. */
export interface CapacityBuild {
  record: BuildRecord
  state: BuildState
  workspace: boolean
  provisioning?: boolean
  /** seq of the open provisioning marker's `workspace.provision-started`;
   * omitted when `provisioning` is, or unknown. Anchors a runner launched
   * before node admissions were recorded (`legacyNodeRunner`). */
  provisioningSeq?: number
  /** The engine's awaiting-landing restack is due (`landingRestackDue`); omitted means false. */
  restackDue?: boolean
}

/** The slot a node or a leaf that holds none has durably requested. `resume`
 * is a leaf whose escalation was answered, whose pause was resumed, whose
 * ticket wait ended or whose target was rewritten; `reopen` is a leaf an
 * operator reopened; `propose` is an optimization node's open, still
 * eligible proposal request. A node requests `verification`, `reconcile` or
 * `propose` for runner work it has not been admitted for. */
export type SlotRequest = 'verification' | 'reconcile' | 'resume' | 'reopen' | 'propose'

/** A non-normal build level as projections carry it; normal is omitted. */
export type MarkedPriority = Exclude<BuildPriority, 'normal'>

/** One node or leaf waiting for a slot. `priority` is omitted for normal
 * builds, and by an older server (which knew only urgent). */
export interface SlotWaiter {
  slug: string
  request: SlotRequest
  priority?: MarkedPriority
}

/** One build's slot state (SPEC §12 "What holds a slot"), by the rules
 * admission counts: `held` exactly when `occupiesCapacity`, otherwise
 * `requested` exactly when `slotRequest` names one (`priority` as the
 * build's `SlotWaiter` carries it), otherwise `none`. */
export type SlotState =
  | { state: 'held' }
  | { state: 'requested'; request: SlotRequest; priority?: MarkedPriority }
  | { state: 'none' }

/** Ticket claims the latest admission scan found waiting for a slot, by
 * level (`claimDemand`). Low claims never reserve: nothing ranks below them. */
export interface ClaimDemand {
  urgent?: number
  high?: number
  normal?: number
}

/** Slot admission order for free slots (SPEC §12, "Slot admission order"):
 * manual start requests, then for each level, urgent, high, normal and low,
 * that level's parked work, then its ticket claims (its start requests
 * first); each tier keeps its own order. */
export interface DispatchCapacity {
  configured: number
  /** Builds holding a slot; never above `configured` once admitted by the
   * slot arithmetic. */
  occupied: number
  /** @deprecated Always `configured`. Kept for clients in the version window,
   * which read it as the effective capacity. */
  effective: number
  /** @deprecated Always empty. Kept for clients in the version window, which
   * read it as the nodes borrowing descendant-held slots. */
  borrowingNodes: string[]
  /** Nodes waiting for a slot; omitted when none wait, and by an older server. */
  waitingNodes?: SlotWaiter[]
  /** Leaves waiting for a slot; omitted when none wait, and by an older server. */
  waitingBuilds?: SlotWaiter[]
  /** Urgent ticket claims the latest admission scan found waiting for a slot
   * (`claimDemand`); they go ahead of high, normal and low parked work.
   * Omitted when none, and when the caller has no repository facts. */
  urgentClaims?: number
  /** High ticket claims waiting for a slot; they go ahead of normal and low
   * parked work. Omitted when none, and by an older server. */
  highClaims?: number
  /** Normal ticket claims waiting for a slot; they go ahead of low parked
   * work. Omitted when none, and by an older server. */
  normalClaims?: number
  /** Open-PR backpressure on high, normal and low claims; absent when disabled. */
  backpressure?: OpenPrBackpressure
  /** Pending operator start requests by tier (`startClaimDemand`); each
   * reserves a slot ahead of the lower tiers. Omitted when none, by an older
   * server, and when the caller has no repository facts. */
  startRequests?: Partial<Record<StartTier, number>>
  /** Each projected build's `slotState` by slug; empty when no build's is
   * known. Omitted by an older server. A missing entry, or a missing map,
   * is unknown, never `none`. */
  slots?: Record<string, SlotState>
}

/** A build's slot-admission level: a high or low `priorityLevel` refines
 * the two-level `priority`; absent (historical builds, sources without
 * priority) reads as normal. The only reader of those fields. */
export function buildPriority(
  state: Pick<BuildState, 'priority' | 'priorityLevel'>,
): BuildPriority {
  return state.priorityLevel ?? (state.priority === 'urgent' ? 'urgent' : 'normal')
}

/** A level as projections mark it: undefined for normal. */
export function markedPriority(level: BuildPriority): MarkedPriority | undefined {
  return level === 'normal' ? undefined : level
}

/** A projected waiter's level; absent reads as normal. */
function waiterLevel(entry: { priority?: BuildPriority }): BuildPriority {
  return entry.priority ?? 'normal'
}

/** Ticket claims still waiting for a slot by level, from the latest scan
 * fact. Only an admission scan with intake on and the repository unpaused
 * speaks for claims that can run. */
export function claimDemand(facts: {
  scan?: {
    mode: 'admission' | 'observation'
    urgentWaiting?: number
    highWaiting?: number
    normalWaiting?: number
  }
  settings: { intake: boolean; paused: boolean }
}): ClaimDemand {
  if (!facts.settings.intake || facts.settings.paused || facts.scan?.mode !== 'admission') return {}
  const { urgentWaiting: urgent, highWaiting: high, normalWaiting: normal } = facts.scan
  return {
    ...(urgent ? { urgent } : {}),
    ...(high ? { high } : {}),
    ...(normal ? { normal } : {}),
  }
}

/** Claim demand at one level in a projection. */
function claimsAt(capacity: DispatchCapacity, level: BuildPriority): number {
  if (level === 'urgent') return capacity.urgentClaims ?? 0
  if (level === 'high') return capacity.highClaims ?? 0
  if (level === 'normal') return capacity.normalClaims ?? 0
  return 0
}

/** The levels ranked strictly above one level. */
function levelsAbove(level: BuildPriority): readonly BuildPriority[] {
  return TICKET_PRIORITIES.slice(0, priorityRank(level))
}

/** What a capacity projection needs to report open-PR backpressure: the
 * effective `[policy]` and whether the durable engagement fact is set. */
export interface OpenPrBackpressureInput {
  policy:
    | Partial<Pick<PolicyConfig, 'maxOpenPrs' | 'resumeOpenPrs' | 'excludeHeldOpenPrs'>>
    | undefined
  engaged: boolean
}

/** Pending operator start requests by tier, counted whatever intake says:
 * a start request bypasses intake. Nothing while the repository is paused. */
export function startClaimDemand(facts: {
  ticketStarts: {
    pending: Record<string, { priority: TicketStartPriority; level?: 'high' | 'low' }>
  }
  settings: { paused: boolean }
}): Partial<Record<StartTier, number>> {
  if (facts.settings.paused) return {}
  return startDemandOf(Object.values(facts.ticketStarts.pending))
}

/** Start requests by tier: the one tally every start demand uses. */
export function startDemandOf(
  requests: Iterable<{ priority: TicketStartPriority; level?: 'high' | 'low' }>,
): Partial<Record<StartTier, number>> {
  const demand: Partial<Record<StartTier, number>> = {}
  for (const request of requests) {
    const tier = startTierOf(request)
    demand[tier] = (demand[tier] ?? 0) + 1
  }
  return demand
}

/** The start requests of tiers ranked strictly above `priority` in a demand
 * tally: exactly the start part `reservedAhead` counts for a waiter. */
export function startsAhead(
  demand: Partial<Record<StartTier, number>>,
  priority: BuildPriority,
): number {
  return tiersAbove(priority).reduce((sum, tier) => sum + (demand[tier] ?? 0), 0)
}

type StartRequestLike = {
  seq: number
  priority: TicketStartPriority
  level?: 'high' | 'low'
  ticket: { source: string; id: string }
}

/** A bounded pass's start read order (#1460): tier rank, then the requests
 * the previous pass carried, in carried order, then the rest by `seq`. A
 * carried request never moves ahead of a higher tier. */
export function startReadOrder<T extends Omit<StartRequestLike, 'ticket'>>(
  pending: Iterable<T>,
  carried: readonly number[],
): T[] {
  const rank = (request: T) => START_TIERS.indexOf(startTierOf(request))
  const carriedAt = (request: T) => {
    const index = carried.indexOf(request.seq)
    return index < 0 ? carried.length : index
  }
  return [...pending].sort(
    (a, b) => rank(a) - rank(b) || carriedAt(a) - carriedAt(b) || a.seq - b.seq,
  )
}

/** The pending start requests that reserve capacity in a bounded pass
 * (#1460): every request the pass already evaluated, plus the first
 * `earlyFit` unevaluated early-tier and `lateFit` unevaluated late-tier
 * requests in read order: those the pass can still evaluate in time. A
 * request whose ticket (`source:id`) is in `excluded` already holds its slot
 * through an interrupted preparation and reserves nothing more. */
export function honorableStarts<T extends StartRequestLike>(input: {
  pending: Iterable<T>
  carried: readonly number[]
  evaluated: ReadonlySet<number>
  earlyFit: number
  lateFit: number
  excluded: ReadonlySet<string>
}): T[] {
  let early = input.earlyFit
  let late = input.lateFit
  const honorable: T[] = []
  for (const request of startReadOrder(input.pending, input.carried)) {
    if (input.excluded.has(`${request.ticket.source}:${request.ticket.id}`)) continue
    if (input.evaluated.has(request.seq)) {
      honorable.push(request)
      continue
    }
    if (EARLY_START_TIERS.includes(startTierOf(request))) {
      if (early <= 0) continue
      early--
    } else {
      if (late <= 0) continue
      late--
    }
    honorable.push(request)
  }
  return honorable
}

/** Start requests the early start pass (manual, urgent) evaluates in one
 * tick, and the late passes (high, normal, low) together: each pass reads
 * its requests in tier order, oldest first. */
export const START_REQUESTS_PER_TICK = 8
export const EARLY_START_TIERS: readonly StartTier[] = START_TIERS.slice(0, 2)
export const LATE_START_TIERS: readonly StartTier[] = START_TIERS.slice(2)

/** The start barrier of a tick (SPEC §12 "Slot admission order"): the
 * highest tier with a pending request the tick's evaluation allowance
 * (`START_REQUESTS_PER_TICK` early and as many late) leaves unread, or
 * undefined when every pending request is read. In memory over the
 * repository's pending requests. */
export function startBarrier(
  pending: Iterable<{ priority: TicketStartPriority; level?: 'high' | 'low'; seq: number }>,
): StartTier | undefined {
  const rank = (request: { priority: TicketStartPriority; level?: 'high' | 'low' }) =>
    START_TIERS.indexOf(startTierOf(request))
  const sorted = [...pending].sort((a, b) => rank(a) - rank(b) || a.seq - b.seq)
  for (const tiers of [EARLY_START_TIERS, LATE_START_TIERS]) {
    const unread = sorted.filter((request) => tiers.includes(startTierOf(request)))[
      START_REQUESTS_PER_TICK
    ]
    if (unread !== undefined) return startTierOf(unread)
  }
  return undefined
}

/** What competes for a free slot at one level: `waiting` work (a parked
 * leaf, a node or a proposer), an ordinary ready-ticket `claim` (an
 * optimization attempt's included) or a `start` request of that tier. */
export type AdmissionKind = 'waiting' | 'claim' | 'start'

/** The one guard every admission path consults: whether a tick's start
 * barrier holds back admission of this kind at this level. An unread request
 * at level L outranks everything below L, and at L it outranks L's ready
 * tickets but not L's waiting work, which goes ahead of L's claims, nor L's
 * older requests, which were read. Higher levels are unaffected. */
export function admissionBarred(
  barrier: StartTier | undefined,
  kind: AdmissionKind,
  level: StartTier,
): boolean {
  if (barrier === undefined) return false
  const rank = START_TIERS.indexOf(level)
  const held = START_TIERS.indexOf(barrier)
  return kind === 'claim' ? rank >= held : rank > held
}

/** Pending start requests of the named tiers. */
function startsOf(capacity: DispatchCapacity, tiers: readonly StartTier[]): number {
  return tiers.reduce((sum, tier) => sum + (capacity.startRequests?.[tier] ?? 0), 0)
}

/** The start tiers ranked strictly above one tier, `manual` always first. */
function tiersAbove(tier: StartTier): readonly StartTier[] {
  return START_TIERS.slice(0, START_TIERS.indexOf(tier))
}

/** The start tiers at or above one level, `manual` included. */
function tiersAtOrAbove(level: BuildPriority): readonly StartTier[] {
  return START_TIERS.slice(0, START_TIERS.indexOf(level) + 1)
}

/** A node's provisioning marker or continuation, or a live lease: a runner is working.
 * Reads the clock and a lease: a node whose slot state reaches this is
 * named by `nodeSlotTimeDependent`. */
function runnerAllocated(build: CapacityBuild, now: Date): boolean {
  return (
    !!build.provisioning ||
    (build.record.lease !== undefined && Date.parse(build.record.lease.expiresAt) > now.getTime())
  )
}

/** The position the dispatcher records as settled: the later of the current
 * verify cycle's start and the latest finalize completion. A reconcile,
 * restack or config supersession opens a new cycle and so a new key. */
export function settlementKey(state: BuildState): number {
  return Math.max(state.verify.cycleSince, state.finalizeCompletedSeq)
}

function terminal(state: BuildState): boolean {
  return state.status === 'done' || state.status === 'aborted'
}

/** The build's PR merged: its work is on the target, and only completion and
 * cleanup remain, which are the dispatcher's own and need no runner. A merged
 * build holds and requests no slot, even before `build.completed`. */
function prMerged(state: BuildState): boolean {
  return state.prState === 'merged'
}

/** A nonterminal leaf that finished its pipeline (every verify step and
 * finalize post-step) for the current spec at least once, as recorded by
 * `pipeline.settled`. A spec revision after settlement makes it unfinished,
 * unless that revision published a reopen's spec: a reopened leaf re-runs
 * through the parked-work slot queue. */
export function epilogueLeaf(state: BuildState): boolean {
  return (
    state.kind !== 'node' &&
    !terminal(state) &&
    ((state.pipelineSettled ?? 0) > state.restartSince || reopenRestart(state))
  )
}

/** A provider-observable execution (one with a command id) stays open until
 * supervision records its end on provider proof, so it holds its runner past
 * an expired lease, unknown liveness included. A local execution's liveness
 * is its lease. */
function executionOpen(state: BuildState): boolean {
  return state.openExecution?.commandId !== undefined
}

/** What a leaf's slot depends on: its reduced state and whether the engine's
 * awaiting-landing restack is due. */
export type LeafSlotFacts = Pick<CapacityBuild, 'state' | 'restackDue'>

/** The build was admitted since its last release (SPEC §12 "What holds a
 * slot"). A value from an older server carries neither seq and reads as
 * admitted. */
export function slotAdmitted(
  state: Pick<BuildState, 'slotAdmittedSeq' | 'slotReleasedSeq'>,
): boolean {
  return state.slotAdmittedSeq === undefined || state.slotAdmittedSeq > (state.slotReleasedSeq ?? 0)
}

/** A finished leaf still owes work before it waits for its merge decision:
 * a rewritten target, a conflicted PR, a reopen (its spec publication
 * included), a restack, an unsettled verify cycle or finalize, a pending
 * measurement request, or an open session to recover or close. */
function epilogueWorkDue(build: LeafSlotFacts): boolean {
  const { state } = build
  return (
    state.sessions.open.length > 0 ||
    state.targetRewrite !== undefined ||
    state.prState === 'conflicted' ||
    reopenSpecPending(state) ||
    reopenUnsettled(state) ||
    !!build.restackDue ||
    epilogueUnsettled(state) ||
    pendingMeasurementRequest(state) !== undefined
  )
}

/** A leaf waiting on the outside world, which holds no slot: an open
 * escalation (an entered ticket wait's included), an acknowledged pause no
 * resume was requested for, a `revise-spec` answer awaiting its revision, or
 * a finished pipeline with no epilogue work due (a merge decision or hold,
 * merge gates or the forge). */
export function leafOutsideWait(build: LeafSlotFacts): boolean {
  const { state } = build
  if (humanWait(state, state.status)) return true
  if (reviseSpecPending(state)) return true
  return epilogueLeaf(state) && !epilogueWorkDue(build)
}

/** Blocked on a question, or paused with no resume requested (or with an
 * open escalation): the build waits on a human. */
function humanWait(state: BuildState, status: BuildState['status']): boolean {
  if (status === 'blocked') return true
  return (
    status === 'paused' &&
    (state.openEscalations.length > 0 ||
      !state.pendingCommands.some((command) => command.command === 'resume'))
  )
}

/** The carry input of a leaf's reduced state (`escalationCarried`). */
export function escalationCarryInput(state: BuildState): EscalationCarryInput {
  return {
    openEscalations: state.openEscalations,
    verifyStage: state.verifyStage,
    verifyCycle: state.verify.cycleSince,
    maxAttemptSeen: state.verify.maxAttemptSeen,
    executions: state.executions,
    liveExecution: state.openExecution,
    slotAdmittedSeq: state.slotAdmittedSeq,
    failures: [state.dispatchFailures, state.infrastructureFailures, state.setupFailures],
  }
}

/** A leaf whose only outside wait is its open escalations: blocked, with no
 * `revise-spec` answer awaiting its revision and no finished pipeline
 * waiting for its merge decision. */
function blockedOnlyByEscalations(build: LeafSlotFacts): boolean {
  const { state } = build
  return (
    state.status === 'blocked' &&
    state.openEscalations.length > 0 &&
    !reviseSpecPending(state) &&
    !(epilogueLeaf(state) && !epilogueWorkDue(build))
  )
}

/** A nonterminal leaf holds a slot when it was admitted since its last
 * release and either does not wait on the outside world or waits only on
 * escalations that work Autobuild started still outruns (`escalationCarried`).
 * No lease or provisioning marker enters: a runner left over from before a
 * release never takes the slot back. */
export function leafHoldsSlot(build: LeafSlotFacts): boolean {
  return (
    !terminal(build.state) &&
    !prMerged(build.state) &&
    slotAdmitted(build.state) &&
    (!leafOutsideWait(build) ||
      (blockedOnlyByEscalations(build) && escalationCarried(escalationCarryInput(build.state))))
  )
}

/** A leaf Autobuild owes its next run now (#1491): `queued` or `running`,
 * holding its slot (SPEC §12 "What holds a slot"), with no execution open.
 * The caller has seen no live lease. A bounded pass launches such a leaf
 * ahead of admitting waiting work or claiming tickets. */
export function continuationDue(build: LeafSlotFacts): boolean {
  const { state } = build
  return (
    state.kind !== 'node' &&
    (state.status === 'queued' || state.status === 'running') &&
    state.openExecution === undefined &&
    leafHoldsSlot(build)
  )
}

/** The runner need of an admitted node Autobuild owes its next run now
 * (#1491): it was admitted (`slotAdmittedSeq` set), still holds its slot for
 * that need (`nodeHoldsSlot`), has no execution open and is not paused. A
 * legacy runner is adopted first (`adoptLegacyNodeRunners`), never here. */
export function nodeContinuationNeed(build: CapacityBuild, now: Date): NodeSlotNeed | undefined {
  const { state } = build
  if (
    state.kind !== 'node' ||
    state.slotAdmittedSeq === undefined ||
    state.openExecution !== undefined ||
    state.status === 'paused' ||
    !nodeHoldsSlot(build, now)
  )
    return undefined
  return nodeRunnerWork(build, now)
}

/** An optimization node's workspace that no work owns: no runner, no open
 * execution, no starting or progress measurement, proposal, restack or integration cycle or intent, and no pause, block
 * or command holding it. Filing releases the proposer's workspace after its
 * record clears the proposal; this is the durable condition that recovers a
 * release the record outlived (a crash, a failed release, a live lease at
 * filing time). An existing integration cycle retains ownership too; ordinary future
 * verification admission provisions afresh. */
export function strandedNodeWorkspace(build: CapacityBuild, now: Date): boolean {
  const { state } = build
  return (
    state.kind === 'node' &&
    !terminal(state) &&
    state.optimization !== undefined &&
    state.optimization.proposal === undefined &&
    !nodeMeasurementDue(state) &&
    state.integration?.cycle === undefined &&
    state.sessions.open.length === 0 &&
    build.workspace &&
    !runnerAllocated(build, now) &&
    !executionOpen(state) &&
    state.status !== 'paused' &&
    state.status !== 'blocked' &&
    state.pendingCommands.length === 0 &&
    (state.compatibility?.decisiveFacts ?? 0) === 0 &&
    !state.nodeRestack?.active &&
    !state.nodeRestack?.conflict &&
    state.integration?.intent === undefined
  )
}

/** A finished leaf whose latest verify cycle or finalize has not been settled
 * since: it must re-verify before it waits for its merge decision again. */
export function epilogueUnsettled(state: BuildState): boolean {
  return epilogueLeaf(state) && (state.pipelineSettled ?? 0) < settlementKey(state)
}

/** The dispatcher should record a `pipeline.settled` fact when the engine's
 * decision for this leaf is `wait awaiting-pr`. */
export function settlementDue(state: BuildState): boolean {
  return (
    state.kind !== 'node' &&
    !terminal(state) &&
    state.finalizeCompletedSeq > state.restartSince &&
    (state.pipelineSettled ?? 0) < settlementKey(state)
  )
}

/** One runner need of a node and the slot request that admits it. The key
 * names the work, not when a tick saw it, so it stays the same from admission
 * until that work is done (SPEC §12 "What holds a slot"). */
export interface NodeSlotNeed {
  request: 'verification' | 'reconcile' | 'propose'
  key: string
}

function reconcileNeed(state: BuildState): NodeSlotNeed | undefined {
  const restack = state.nodeRestack
  const id = restack?.active?.id ?? restack?.conflict?.id
  return id === undefined ? undefined : { request: 'reconcile', key: `reconcile:${id}` }
}

function proposeNeed(state: BuildState): NodeSlotNeed | undefined {
  const proposal = state.optimization?.proposal
  return proposal === undefined ? undefined : { request: 'propose', key: `propose:${proposal.id}` }
}

function measurementNeed(state: BuildState): NodeSlotNeed | undefined {
  const key = nodeMeasurementNeed(state)
  return key === undefined ? undefined : { request: 'verification', key }
}

function integrationNeed(state: BuildState): NodeSlotNeed | undefined {
  const cycle = state.integration?.cycle
  return cycle === undefined
    ? undefined
    : { request: 'verification', key: `integration:${cycle.id}:${cycle.seq}` }
}

/** Every runner need a node has now, reconcile first: an active restack (held
 * across the kernel's replay of the items between conflicts, so the slot it
 * was admitted for is not dropped and retaken without admission), a starting
 * or progress measurement, an undeposited proposal, and an integration cycle
 * that needs a runner. Pure over reduced state, with no clock. Completing the
 * work removes its key, which releases a slot admitted for it with no write. */
export function nodeRunnerNeeds(state: BuildState): NodeSlotNeed[] {
  if (state.kind !== 'node' || terminal(state)) return []
  const needs: NodeSlotNeed[] = []
  const reconcile = reconcileNeed(state)
  if (reconcile) needs.push(reconcile)
  const measurement = measurementNeed(state)
  if (measurement) needs.push(measurement)
  if (proposeRunDue(state.optimization)) needs.push(proposeNeed(state)!)
  if (integrationNeedsRunner(state)) needs.push(integrationNeed(state)!)
  return needs
}

/** A node waiting on the outside world, which holds no slot: blocked on a
 * question (a restack conflict's escalation included) or paused with no
 * resume requested. The janitor's own escalation is not an outside wait: the
 * dispatcher keeps retrying the work it blocks, so Autobuild still owes the
 * next move. */
export function nodeOutsideWait(state: BuildState): boolean {
  return humanWait(state, state.statusWithoutJanitorEscalation ?? state.status)
}

/** A nonterminal node holds a slot when it does not wait on the outside world,
 * was admitted since its last release, and the runner need that admission
 * named is still one it has (SPEC §12 "What holds a slot"). A workspace, a
 * lease or a provisioning marker never enters; finished work releases the
 * slot by dropping its need. A value from an older server, which carries no
 * slot seqs, falls back to the version-window rule: a runner need with a
 * provisioning marker or live lease. */
export function nodeHoldsSlot(build: CapacityBuild, now: Date): boolean {
  const { state } = build
  if (state.kind !== 'node' || terminal(state) || prMerged(state) || nodeOutsideWait(state))
    return false
  const needs = nodeRunnerNeeds(state)
  if (state.slotAdmittedSeq === undefined) return needs.length > 0 && runnerAllocated(build, now)
  const need = state.slotAdmittedNeed
  return slotAdmitted(state) && need !== undefined && needs.some((entry) => entry.key === need)
}

/** The version transition (SPEC §15 `slot.admitted`): a runner an older
 * dispatcher launched before node admissions were recorded, which that
 * dispatcher counted as holding a slot. The node was never admitted under
 * this model, does not wait on the outside world, has a runner need (a
 * reconcile only with its conflict open, as the older rule held) and runner
 * evidence later than its last release: an open execution or provisioning
 * marker, or, with neither and no release ever recorded, a live lease. With
 * a pause or abort pending, only a runner anchored before the earliest one
 * counts; one started after it only acknowledges. The dispatcher records its
 * admission once (`legacyNodeRunnerNeed`), after which `slotAdmittedNeed` is
 * set and this never matches the node again. */
export function legacyNodeRunner(build: CapacityBuild, now: Date): boolean {
  return legacyNodeRunnerNeed(build, now) !== undefined
}

/** The need a legacy node runner (`legacyNodeRunner`) is adopted for. Its
 * evidence can be a live lease: such a node is named by
 * `nodeSlotTimeDependent`. */
export function legacyNodeRunnerNeed(build: CapacityBuild, now: Date): NodeSlotNeed | undefined {
  const { state } = build
  if (
    state.kind !== 'node' ||
    terminal(state) ||
    state.slotAdmittedSeq === undefined ||
    state.slotAdmittedNeed !== undefined ||
    nodeOutsideWait(state)
  )
    return undefined
  const need = nodeRunnerNeeds(state).find(
    (entry) => entry.request !== 'reconcile' || state.nodeRestack?.conflict !== undefined,
  )
  if (need === undefined) return undefined
  const start = state.openExecution?.seq ?? (build.provisioning ? build.provisioningSeq : undefined)
  const lease =
    build.record.lease !== undefined && Date.parse(build.record.lease.expiresAt) > now.getTime()
  const evidence =
    start !== undefined
      ? start > (state.slotReleasedSeq ?? 0)
      : lease && state.slotReleasedSeq === undefined
  if (!evidence) return undefined
  const controls = state.pendingCommands
    .filter((command) => command.command === 'pause' || command.command === 'abort')
    .map((command) => command.seq)
  if (controls.length && (start === undefined || start >= Math.min(...controls))) return undefined
  return need
}

export function occupiesCapacity(build: CapacityBuild, now: Date): boolean {
  const { state } = build
  if (terminal(state) || prMerged(state)) return false
  if (state.kind !== 'node') return leafHoldsSlot(build)
  return nodeHoldsSlot(build, now) || legacyNodeRunner(build, now)
}

/** The durable slot request of a leaf that holds none and no longer waits on
 * the outside world, or undefined. */
export function leafSlotRequest(build: LeafSlotFacts): SlotRequest | undefined {
  const { state } = build
  if (
    terminal(state) ||
    prMerged(state) ||
    leafHoldsSlot(build) ||
    leafOutsideWait(build) ||
    // Mixed-version deferral withholds every decision, admission included.
    (state.compatibility?.decisiveFacts ?? 0) > 0
  )
    return undefined
  // A leaf on a rewritten target needs a runner to leave the wait: it
  // reprovisions itself or raises its one escalation (SPEC §7.4).
  if (state.targetRewrite !== undefined) return 'resume'
  // A ticket wait parks a leaf mid-pipeline: it asks for a slot only once the
  // wait has ended, to resume the phase that declared it.
  if (waitParked(state)) return waitResumeDue(state) ? 'resume' : undefined
  // Every other unfinished leaf an outside wait released resumes where it
  // stopped: an answered escalation, a resumed pause, a landed spec revision.
  if (!epilogueLeaf(state)) return 'resume'
  if (state.prState === 'conflicted') return 'reconcile'
  // A reopen asks for a slot once any replacement spec is published.
  if (reopenSpecPending(state)) return undefined
  if (reopenUnsettled(state)) return 'reopen'
  // A requested optimization measurement is admitted as a re-verify is. A
  // superseded request asks for no slot: the gate requests a current one.
  if (
    build.restackDue ||
    epilogueUnsettled(state) ||
    pendingMeasurementRequest(state) !== undefined
  )
    return 'verification'
  return undefined
}

/** A node's durable request for a slot it does not hold: the runner need it
 * would be admitted for, or undefined. A node that holds its slot, or a
 * legacy runner counted as holding one, requests nothing. */
export function nodeSlotNeed(build: CapacityBuild, now: Date): NodeSlotNeed | undefined {
  const { state } = build
  if (
    state.kind !== 'node' ||
    state.status === 'done' ||
    state.status === 'aborted' ||
    prMerged(state) ||
    state.status === 'paused' ||
    state.status === 'blocked' ||
    // Mixed-version deferral withholds every decision, admission included.
    (state.compatibility?.decisiveFacts ?? 0) > 0 ||
    nodeHoldsSlot(build, now) ||
    legacyNodeRunner(build, now)
  )
    return undefined
  if (state.nodeRestack?.conflict)
    return state.openEscalations.length ? undefined : reconcileNeed(state)
  if (proposeStarted(state)) return proposeNeed(state)
  // A node measurement (starting or progress) is admitted as a re-verify is.
  if (nodeMeasurementDue(state)) return measurementNeed(state)
  // A stale request (stopped, spent or shrunk below its room) reserves
  // nothing; the dispatcher withdraws it. A started session was admitted
  // already and resumes whatever its eligibility. The clock read here is
  // why a due proposal is `nodeSlotTimeDependent`.
  if (proposeAdmissible(state.optimization, now)) return proposeNeed(state)
  if (integrationAdmissible(state) && integrationNeedsRunner(state)) return integrationNeed(state)
  return undefined
}

/** Whether a node's slot state (`occupiesCapacity`, `slotRequest`) can
 * change without an event on the node: it reads the clock or a lease. True
 * for a value with no `slotAdmittedSeq` (the older rule calls
 * `runnerAllocated`), for a never-admitted node with a runner need (a
 * legacy runner's evidence can be a live lease), and for an optimization
 * node whose proposal request is due (`proposeAdmissible` reads the clock).
 * Every other input is a pure function of the node's events:
 * `nodeRunnerNeeds`, `nodeOutsideWait`, an admitted node's `nodeHoldsSlot`,
 * `proposeStarted`, `nodeMeasurementDue` and `integrationAdmissible`. A
 * bounded pass re-reads such nodes when it rebuilds an earlier pass's
 * occupancy (#1435); a new clock or lease input on these paths belongs here.
 * False for leaves and terminal builds: a leaf's slot state takes no clock. */
export function nodeSlotTimeDependent(state: BuildState): boolean {
  if (state.kind !== 'node' || terminal(state)) return false
  if (state.slotAdmittedSeq === undefined) return true
  if (
    state.slotAdmittedNeed === undefined &&
    !nodeOutsideWait(state) &&
    nodeRunnerNeeds(state).length > 0
  )
    return true
  return proposeRunDue(state.optimization)
}

/** A nonterminal build's slot state, or undefined when it is unknown: a
 * `done` build reports none, and a value from a server older than durable
 * admission (no `slotAdmittedSeq`, which every current reducer sets on
 * `build.created`) was decided by older rules. A held slot outranks a
 * request: an admitted node reports `held` until its need ends or it waits
 * outside Autobuild. An aborted build in cleanup
 * reports `none`. */
export function slotState(build: CapacityBuild, now: Date): SlotState | undefined {
  const { state } = build
  if (state.status === 'done' || state.slotAdmittedSeq === undefined) return undefined
  if (occupiesCapacity(build, now)) return { state: 'held' }
  const request = slotRequest(build, now)
  if (!request) return { state: 'none' }
  const priority = markedPriority(buildPriority(state))
  return priority ? { state: 'requested', request, priority } : { state: 'requested', request }
}

/** The runner work a node has a slot for or is asking one for: its held need
 * when it holds its slot, otherwise its request. The dispatcher starts or
 * restarts the runner of a holder; a requester waits for admission. */
export function nodeRunnerWork(build: CapacityBuild, now: Date): NodeSlotNeed | undefined {
  if (nodeHoldsSlot(build, now)) {
    const held = build.state.slotAdmittedNeed
    return (
      nodeRunnerNeeds(build.state).find((need) => need.key === held) ??
      nodeRunnerNeeds(build.state)[0]
    )
  }
  return nodeSlotNeed(build, now)
}

/** A node's or leaf's durable request for a slot it does not hold yet.
 * Admission outranks ticket claims of the same priority, so this never
 * depends on when a tick saw it. */
export function slotRequest(build: CapacityBuild, now: Date): SlotRequest | undefined {
  if (build.state.kind !== 'node') return leafSlotRequest(build)
  return nodeSlotNeed(build, now)?.request
}

/** The revision of the slot rules an idle verdict (`slotIdle`) is decided
 * under. Bump it whenever slot rules or anything `slotIdle` reads changes
 * meaning: `leafHoldsSlot`, `leafSlotRequest`, `leafOutsideWait`,
 * `slotAdmitted`, `nodeHoldsSlot`, `nodeSlotNeed`, `legacyNodeRunner`,
 * `nodeSlotTimeDependent`, `landingRestackDue`, `slotIdle` itself, and the
 * dispatcher's own use of its capacity list (proposers, stranded workspaces,
 * `higherClaimsPossible`). A bump starts a fresh verdict key, so every open
 * build is a slot candidate again until it is re-decided. */
export const SLOT_IDLE_RULES_REVISION = 1

/** The slot-rules token the dispatcher lists `slotCandidates` and records
 * idle verdicts under: the rules revision and the build facts reducer's
 * version, so a fold or shape change of the facts the verdict was decided
 * from starts a fresh key too. */
export function slotIdleRules(factsVersion: number): string {
  return `slot.r${SLOT_IDLE_RULES_REVISION}.f${factsVersion}`
}

/** Whether a build can be recorded idle for `slotCandidates`: it holds no
 * slot, requests none, and nothing but an event on the build can change
 * that. True for a terminal build (`done`, or `aborted` in cleanup: only
 * `build.reopened` changes it). A nonterminal build must also have been
 * decided under current rules (`slotAdmittedSeq` set), carry no
 * mixed-version facts (a runtime upgrade can change its request with no
 * event), and, for a node, be neither an optimization node (its signal feeds
 * proposers, stranded workspace release and `higherClaimsPossible`) nor
 * `nodeSlotTimeDependent` (its slot state reads a clock or a lease). A merged
 * leaf is idle once its facts say so; no index flag is a shortcut. */
export function slotIdle(build: CapacityBuild, now: Date): boolean {
  const { state } = build
  if (terminal(state)) return true
  if (state.slotAdmittedSeq === undefined) return false
  if ((state.compatibility?.decisiveFacts ?? 0) > 0) return false
  if (state.kind === 'node' && (state.optimization !== undefined || nodeSlotTimeDependent(state)))
    return false
  return !occupiesCapacity(build, now) && slotRequest(build, now) === undefined
}

export function dispatchCapacity(
  builds: readonly CapacityBuild[],
  configured: number,
  now: Date,
  options: {
    claims?: ClaimDemand
    openPrs?: OpenPrBackpressureInput
    startRequests?: Partial<Record<StartTier, number>>
  } = {},
): DispatchCapacity {
  const unique = [...new Map(builds.map((build) => [build.record.slug, build])).values()]
  const occupied = unique.filter((build) => occupiesCapacity(build, now)).length
  const waiting = (kind: 'node' | 'leaf') =>
    unique
      .flatMap((build) => {
        if ((build.state.kind === 'node') !== (kind === 'node')) return []
        const request = slotRequest(build, now)
        if (!request) return []
        const waiter: SlotWaiter = { slug: build.record.slug, request }
        const priority = markedPriority(buildPriority(build.state))
        if (priority) waiter.priority = priority
        return [waiter]
      })
      .sort((a, b) => (a.slug < b.slug ? -1 : a.slug > b.slug ? 1 : 0))
  const waitingNodes = waiting('node')
  const waitingBuilds = waiting('leaf')
  const slots: Record<string, SlotState> = {}
  for (const build of unique) {
    const slot = slotState(build, now)
    if (slot) slots[build.record.slug] = slot
  }
  const backpressure = options.openPrs
    ? openPrBackpressure(
        unique,
        openPrBackpressurePolicy(options.openPrs.policy),
        options.openPrs.engaged,
      )
    : undefined
  return {
    configured,
    occupied,
    effective: configured,
    borrowingNodes: [],
    ...(waitingNodes.length ? { waitingNodes } : {}),
    ...(waitingBuilds.length ? { waitingBuilds } : {}),
    ...(options.claims?.urgent ? { urgentClaims: options.claims.urgent } : {}),
    ...(options.claims?.high ? { highClaims: options.claims.high } : {}),
    ...(options.claims?.normal ? { normalClaims: options.claims.normal } : {}),
    ...(backpressure ? { backpressure } : {}),
    ...startRequestsOf(options.startRequests),
    slots,
  }
}

function startRequestsOf(
  demand: Partial<Record<StartTier, number>> | undefined,
): Pick<DispatchCapacity, 'startRequests'> {
  const startRequests: Partial<Record<StartTier, number>> = {}
  for (const tier of START_TIERS) if (demand?.[tier]) startRequests[tier] = demand[tier]
  return Object.keys(startRequests).length ? { startRequests } : {}
}

/** Slots reserved ahead of one parked waiter at level L: manual start
 * requests, and for every level above L, that level's other waiters, its
 * start requests and its ticket claims still waiting. A waiter is admitted
 * when `occupied + reservedAhead` is below the configured budget, so the
 * order waiters are visited in never matters across levels. */
export function reservedAhead(
  capacity: DispatchCapacity,
  waiter: { slug: string; priority: BuildPriority },
): number {
  const above = levelsAbove(waiter.priority)
  const ahead = (entry: SlotWaiter) =>
    entry.slug !== waiter.slug && above.includes(waiterLevel(entry))
  return (
    (capacity.waitingNodes ?? []).filter(ahead).length +
    (capacity.waitingBuilds ?? []).filter(ahead).length +
    above.reduce((sum, level) => sum + claimsAt(capacity, level), 0) +
    startsAhead(capacity.startRequests ?? {}, waiter.priority)
  )
}

type CapacityAdjust = {
  settled?: ReadonlySet<string>
  denied?: ReadonlyMap<string, BuildPriority>
}

/** Waiters reserving a slot ahead of claims of one level: every waiter at
 * that level or above. */
function waitersAhead(
  capacity: DispatchCapacity,
  adjust: CapacityAdjust,
  priority: BuildPriority,
): number {
  const rank = priorityRank(priority)
  const counts = (entry: { priority?: BuildPriority }) => priorityRank(waiterLevel(entry)) <= rank
  const nodes = (capacity.waitingNodes ?? []).filter(counts).length
  const builds = new Set(
    (capacity.waitingBuilds ?? [])
      .filter((build) => counts(build) && !adjust.settled?.has(build.slug))
      .map((build) => build.slug),
  )
  for (const [slug, denied] of adjust.denied ?? [])
    if (counts({ priority: denied })) builds.add(slug)
  return nodes + builds.size
}

/** Slots left for ordinary ticket claims of one level. Parked work of the
 * same or a higher level reserves ahead of them, and so do pending start
 * requests of the same or a higher tier, manual ones included. A waiting
 * node's or parked build's request occupies nothing, so each one reserves a
 * slot. Never more than the configured budget minus occupied builds. Claims
 * of a higher level go first because the dispatcher visits ready tickets in
 * level order and every claim spends every level's budget.
 *
 * The dispatcher refines the projection with its own decisions this tick:
 * `settled` drops waiters it found waiting for their PR, `denied` adds
 * builds its admission gate turned away, with their level. Status surfaces
 * omit `adjust`. */
export function intakeCapacity(
  capacity: DispatchCapacity,
  adjust: CapacityAdjust = {},
  priority: BuildPriority = 'normal',
): number {
  return (
    capacity.configured -
    capacity.occupied -
    waitersAhead(capacity, adjust, priority) -
    startsOf(capacity, tiersAtOrAbove(priority))
  )
}

/** Slots left for operator start requests of one tier: a manual request
 * waits for nothing; one at level L for parked work at L or above, every
 * start request of a higher tier (manual included) and the ticket claims of
 * every higher level still waiting. `adjust` is `intakeCapacity`'s. */
export function startCapacity(
  capacity: DispatchCapacity,
  adjust: CapacityAdjust,
  tier: StartTier,
): number {
  const free = capacity.configured - capacity.occupied
  if (tier === 'manual') return free
  return (
    free -
    waitersAhead(capacity, adjust, tier) -
    startsOf(capacity, tiersAbove(tier)) -
    levelsAbove(tier).reduce((sum, level) => sum + claimsAt(capacity, level), 0)
  )
}

/** The levels below one level, as prose: `high, normal and low`. */
function levelsBelowText(level: BuildPriority): string {
  const below = TICKET_PRIORITIES.slice(priorityRank(level) + 1)
  return below.length <= 1
    ? below.join('')
    : `${below.slice(0, -1).join(', ')} and ${below[below.length - 1]}`
}

/** Shared wording for one node or parked build waiting on a runner slot. */
export function slotWaitText(request: SlotRequest, priority: BuildPriority = 'normal'): string {
  if (priority === 'urgent')
    return `urgent ${request} waiting for a slot ahead of ${levelsBelowText('urgent')} work`
  return priority === 'normal'
    ? `${request} waiting for a slot ahead of normal ticket claims`
    : `${priority} ${request} waiting for a slot ahead of ${priority} ticket claims`
}

/** Shared wording for pending operator start requests, every node and parked
 * build waiting on a runner slot, and ticket claims waiting ahead of
 * lower-level parked work, in slot admission order, or `''`. */
export function waitingExplanation(
  capacity?: DispatchCapacity,
  opts: { requests?: boolean } = {},
): string {
  const label = (entry: SlotWaiter) => {
    const notes = [
      ...(opts.requests ? [entry.request] : []),
      ...(entry.priority !== undefined ? [entry.priority] : []),
    ]
    return notes.length ? `${entry.slug} (${notes.join(', ')})` : entry.slug
  }
  const clause = (noun: string, level: BuildPriority, waiting: SlotWaiter[]) =>
    waiting.length
      ? [
          `${waiting.length} ${noun}${waiting.length === 1 ? '' : 's'} waiting for a slot ahead of ${level} ticket claims: ${waiting.map(label).join(', ')}`,
        ]
      : []
  const parked = (level: BuildPriority) => {
    const of = (waiting: SlotWaiter[] | undefined) =>
      (waiting ?? []).filter((entry) => waiterLevel(entry) === level)
    return [
      ...clause('node', level, of(capacity?.waitingNodes)),
      ...clause('parked build', level, of(capacity?.waitingBuilds)),
    ]
  }
  const plural = (count: number) => (count === 1 ? '' : 's')
  const starts = (tier: StartTier) => {
    const count = capacity?.startRequests?.[tier] ?? 0
    if (!count) return []
    const waiting =
      tier === 'manual'
        ? 'waiting ahead of all other work'
        : tier === 'low'
          ? 'waiting for a slot'
          : `waiting ahead of ${levelsBelowText(tier)} parked work`
    return [`${count} ${tier} start request${plural(count)} ${waiting}`]
  }
  const claims = (level: BuildPriority) => {
    const count = capacity ? claimsAt(capacity, level) : 0
    return count
      ? [
          `${count} ${level} ticket claim${plural(count)} waiting ahead of ${levelsBelowText(level)} parked work`,
        ]
      : []
  }
  // Slot admission order (SPEC §12): manual starts, then for each level its
  // parked work and its claims (start requests first).
  return [
    ...starts('manual'),
    ...TICKET_PRIORITIES.flatMap((level) => [...parked(level), ...starts(level), ...claims(level)]),
  ].join('; ')
}

/** Shared wording for the terminal and browser control lines. */
export function capacityExplanation(capacity?: DispatchCapacity): string {
  if (!capacity) return ''
  const clauses: string[] = []
  const waiting = waitingExplanation(capacity)
  if (waiting) clauses.push(waiting)
  const backpressure = backpressureExplanation(capacity.backpressure)
  if (backpressure) clauses.push(backpressure)
  if (!clauses.length) return ''
  return ` (${capacity.configured} configured; ${clauses.join('; ')})`
}
