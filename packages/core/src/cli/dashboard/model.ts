import { workTargetDistance } from './target-distance'
import { openTicketWait, waitingOnLine } from '../../kernel/ticket-wait'
import { openOnDone } from '../../kernel/done-escalations'
import { openPrBackpressureReducer } from '../../kernel/open-pr-backpressure-state'
import type { DashboardRollback } from './rollback'
import type { DispatchUpgradeState } from '../../kernel/dispatch-upgrade'
import { enrichDrainingRow, type DashboardHandoff } from './handoff'
import { projectRepositoryHeader } from './header'
import { projectIntegrationDetail, type IntegrationDetail } from './integration-detail'
import {
  projectIntegrationRow,
  enrichIntegrationRows,
  type IntegrationRow,
} from './integration-row'
import {
  dispatchCapacity,
  epilogueLeaf,
  slotWaitText,
  startClaimDemand,
  claimDemand,
  type DispatchCapacity,
  type SlotState,
} from '../../kernel/dispatch-capacity'
import { openBuildWorkspace, provisionMarkerReducer } from '../../processes/dispatcher-selectors'
import { projectTree, treeVocabulary, type TreeProjection } from './tree'
import { holdReason } from './landing-display'
import { reopenedSummary, reopenedText } from './reopen-display'
import { reopenSpecPending, reviseSpecPending } from '../../kernel/reopen-state'
import { ciFailureText, currentCiFailure } from '../../kernel/forge-checks'
export { treeVocabulary, consentQueue } from './tree'
import {
  currentLandingFallback,
  landingAuthorized,
  landingFallbackReason,
} from '../../kernel/landing-state'
import { projectObjectiveRow, type ObjectiveRow } from './objective-row'
import type { StatusBasis } from './vocabulary'
export {
  objectiveElapsedHours,
  objectiveNumber,
  objectiveParts,
  objectiveSegments,
  objectiveSummary,
  objectiveVocabulary,
  projectObjectiveRow,
  type ObjectiveRow,
  type ObjectiveSummary,
} from './objective-row'
import {
  integrationComplete,
  integrationFailed,
  integrationCurrent,
  integrationCycleVerified,
} from '../../kernel/integration-state'
import type { RepositoryReadFacts } from '../../store/reduced-reads'
/**
 * The dashboard's pure projection: `BuildState` → what the operator sees.
 *
 * DISPLAY-ONLY — nothing consults this. The engine decides transitions from
 * `decideNext` (§2.1's determinism half); a progress row is not a transition
 * table and must never become one.
 *
 * But display-only is NOT a licence to disagree with the engine. The display
 * IS the deliverable: a row that says `verify:lint [x]` for code the engine is
 * about to re-verify is a wrong answer, not a cosmetic one. So every row obeys
 * one rule:
 *
 *   >>> A step is `done` iff the engine will not re-run it. <<<
 *
 * Which means every `done` predicate is expressed against a fact the engine
 * ALSO routes on — a seq or a round — never a full-log "latest wins" boolean.
 * `plan.approved`, `codeReviewApproved` and `prState !== undefined` all look
 * like the right answer and all lie across a restart, because `spec.revised`
 * never touches them.
 *
 * `provisional` is a separate, display-only fact: this occurrence produced a
 * terminal output in the current round/cycle, but the engine may still re-run
 * it. It never participates in routing and never changes the `done` rule. The
 * rules this file mirrors, and the code that owns them:
 *
 *   engine.ts:275     the verify cycle boundary (§15.6-A)
 *   engine.ts:347-355 a verify failure reopens the CODE loop
 *   engine.ts:466     a spec restart re-runs both loops (§6.3)
 *   engine.ts:707-708 a spec restart re-runs finalize and its post-steps
 *   engine.ts:221-227 an unlanded revise-spec answer parks the whole pipeline
 *
 * Display-only inferences live here rather than in the kernel when the spec
 * asks for pixels without changing lifecycle semantics: build effective status
 * (blocked overrides paused), the pending-restart boundary, and harvest-row
 * attention visibility. All derive from retained facts; neither reducer nor
 * engine is touched.
 */
import type { AbEvent } from '../../events/catalog'
import type { RepositoryEvent } from '../../events/repository'
import type { Config } from '../../config/schema'
import type { PipelineSourceMeta } from '../../config/pipeline-source'
import type { BuildState, PhaseContext, PrLifecycle } from '../../kernel/reducer'
import {
  currentLandingWaitReasonFrom,
  currentDeferralObservationReducer,
  type DeferralLedger,
} from '../../kernel/auto-merge'
import { decideNextFromFacts, landingRestackDue } from '../../kernel/engine'
import { verifyPhase } from '../../ontology'
import { indexLog, type LogIndex } from '../../kernel/log-index'
import {
  dashboardFactsReducer,
  producedAfter,
  type DashboardFacts,
  type PhaseTiming,
} from './facts'
import type { BuildRecord, StreamRecord } from '../../store/types'
import { projectSessions, type DashboardSession } from './detail'
import type { TranscriptPresentation } from './transcript'
import type { UIMessage } from 'ai'
import type { StreamOutcome, StreamPart } from '../../store/streams/types'
export { dashboardBuildControl } from './actions'
export type { DashboardBuildControl } from './actions'
export { NO_DISPATCHER_RUN_LINE, activeCounterText } from './configuration'
import {
  DEFAULT_MAX_HARVEST_RECOVERY_ATTEMPTS,
  openHarvestRun,
  reduceHarvest,
  type HarvestRunState,
  type HarvestState,
} from '../../kernel/harvest'

/** Every capacity-bearing build plus acknowledged abort cleanup is listed.
 * `aborting` and `cleaning` are display-only projections over durable abort
 * facts; neither extends the reducer's lifecycle vocabulary. `waiting` is
 * likewise display-only: a build whose only open escalation is its open
 * ticket wait. The reducer still calls it `blocked` (SPEC §11). */
export type EffectiveStatus =
  | 'queued'
  | 'running'
  | 'collecting'
  | 'pausing'
  | 'paused'
  | 'resuming'
  | 'blocked'
  | 'waiting'
  | 'aborting'
  | 'cleaning'

export type StepState = 'done' | 'current' | 'provisional' | 'pending'

/** Human intent versus correlated forge application, rendered non-color-only.
 * `polling` and `human-merge` are the routes an authorized landing takes when
 * the forge cannot arm native auto-merge. */
export type AutoMergeDisplay =
  | 'off'
  | 'requested'
  | 'enabled'
  | 'cancelling'
  | 'polling'
  | 'human-merge'

/**
 * A step's wall-clock timing, now-INDEPENDENT so the model can be cached and
 * repainted against a moving clock (the elapsed ticks in the renderer, not
 * here). `accumulatedMs` is the cumulative duration of every CLOSED occurrence
 * in scope; `runningSince` is the start epoch-ms of an open occurrence — the
 * renderer adds `now - runningSince` on top of `accumulatedMs`. A frozen build
 * (paused/blocked) has its open occurrence closed into `accumulatedMs`, so
 * `runningSince` is absent and its timer never advances (AC 10).
 */
export interface StepTiming {
  accumulatedMs: number
  runningSince?: number
}

export interface PipelineStep {
  label: string
  state: StepState
  /** Display-only and never consulted for routing. `failed` or `skipped` on
   * a verify/finalize step preserves its outcome alongside lifecycle `state`;
   * `waiting` annotates merge. Rendered inside the `(…)` note, so outcome
   * distinctions never rely on color alone. */
  qualifier?:
    | 'cancelled'
    | 'failed'
    | 'skipped'
    | 'waiting'
    | 'consent'
    | 'auto'
    | 'held'
    | 'policy pending'
    | `${number}/${number}`
  /** Round (plan/implement loops) or attempt (verify/reconcile). Rendered as
   * `/n` riding the elapsed time when > 1 — supersedes the old `r2`/`a2`. */
  count?: number
  /** Absent ⇒ the step has never run in the current spec scope ⇒ no time is
   * shown (AC 6). The renderer composes the elapsed segment from this. */
  timing?: StepTiming
  /** Display-only policy skip reason or parked merge explanation. The shared
   * row/detail renderers use this wrapping prose segment for longer reasons;
   * it is never consulted for routing. */
  reason?: string
}

export type DashboardSelection =
  | { kind: 'global' }
  | { kind: 'harvest' }
  | { kind: 'build'; slug: string }

export type HarvestRunAction = 'resume' | 'acknowledge'

export interface DashboardHarvest {
  kind: 'harvest'
  /** A row always represents this concrete run; the repository gate lives in
   * the header even when no run exists. */
  run: string
  status: 'running' | 'paused' | 'suspended' | 'escalated' | 'failed'
  steps: PipelineStep[]
  observations: number
  rounds: number
  detail?: string
  /** Display-only action currently safe for `p`. Absent for running rows,
   * acknowledged pauses, and while a resume request awaits the kernel. */
  action?: HarvestRunAction
}

/** An open ticket wait as every dashboard renders it. `text` is the shared
 * wording; `question` is the wait escalation's, which answering ends early. */
export interface DashboardWait {
  tickets: string[]
  reason: string
  since: string
  escalation: string
  question: string
  text: string
}

/** The one builder of a row's wait, so captures and projections share text. */
export function dashboardWaitFrom(wait: Omit<DashboardWait, 'text'>): DashboardWait {
  return { ...wait, text: waitingOnLine(wait.tickets, wait.reason) }
}

/** The build's open ticket wait, or undefined when none is open. */
export function dashboardWait(state: BuildState): DashboardWait | undefined {
  const wait = openTicketWait(state)
  if (wait === undefined) return undefined
  const question =
    state.openEscalations.find((escalation) => escalation.id === wait.escalation)?.question ?? ''
  return dashboardWaitFrom({
    tickets: wait.tickets.map((ticket) => ticket.id),
    reason: wait.reason,
    since: wait.enteredAt,
    escalation: wait.escalation,
    question,
  })
}

export interface DashboardBuild {
  /** Display-only lifecycle facts the row's status word is chosen from
   * (`buildStatusText`); absent on hand-built rows, which imply it from
   * `status`. */
  statusBasis?: StatusBasis
  /** The build's slot state from the frame's capacity projection (SPEC §12
   * "What holds a slot"); absent is unknown, never `none`. */
  slot?: SlotState
  draining?: boolean
  /** A work row's standing alert, such as a parked build waiting for a slot. */
  alert?: { tone: 'yellow' | 'red'; text: string }
  integrationRow?: IntegrationRow
  /** An optimization node's objective progress; absent for every other build. */
  objectiveRow?: ObjectiveRow
  integrationDetail?: IntegrationDetail
  collectionIdentity?: {
    repo: string
    source?: string
    id?: string
    targetBuild?: string
    targetSource?: string
    targetId?: string
    status: BuildState['status']
    title?: string
    /** The ticket's address in its tracker, when the source records one. */
    url?: string
    phase?: string
    createdAt?: string
  }
  tree?: TreeProjection
  kind?: 'integration' | 'work'
  targetDistance?: string
  target?: string
  integration?:
    | 'reparenting'
    | 'opening'
    | 'empty'
    | 'collecting'
    | 'verifying'
    | 'verification failed'
    | 'awaiting consent'
    | 'ready to merge'
    | 'human merge'
    | 'fenced merge'
    | 'unfenced merge'
    | 'unverified merge'
  slug: string
  status: EffectiveStatus
  /** True when the build is BOTH paused and blocked or waiting: those win the
   * status (the spec's visual override), and this keeps the pause visible so
   * no information is lost. */
  alsoPaused: boolean
  /** The open ticket wait, present even when another escalation makes the
   * row `blocked`. Its question is never among `blockers`. */
  wait?: DashboardWait
  ticketId?: string
  steps: PipelineStep[]
  /** Queued-only explanation of the dispatcher boundary currently pending. */
  dispatch?: string
  /** Abort-stage explanation. Present instead of pipeline progress so the two
   * destructive-action stages remain explicit without manufacturing work. */
  abortProgress?: string
  /** Current durable setup error, attributed to this build and retained until
   * a later successful attachment proves recovery. */
  setupError?: string
  /** Every unresolved blocker's question. Resolved ones drop out by
   * construction — the reducer moves them to answeredEscalations. An open
   * ticket wait's question is excluded; it is `wait.question`. */
  blockers: string[]
  /** Current-spec per-loop review budget overrides. */
  reviewRoundCeilings?: { plan?: number; code?: number }
  /** Native auto-merge desired/applied state. */
  landing?: BuildState['landing']
  autoMerge: AutoMergeDisplay
  pr?: { url: string; state: PrLifecycle }
  /** Chronological session history projected from the retained raw log. */
  sessions?: DashboardSession[]
  /** Which `autobuild.toml` the dispatcher pinned this build's pipeline from,
   * and the effective-config revision it was deposited under (SPEC §16.1).
   * Present once an effective-config artifact exists. */
  pipelineSource?: PipelineSourceMeta
  effectiveConfigRev?: number
}

export type DashboardView =
  | {
      kind: 'detail'
      slug: string
      /** Process-local offset into the fully wrapped detail body. */
      scroll: number
      sessionId?: string
      /** Retained display content. Raising it is a one-shot controller reveal;
       * its continued presence never implies a standing follow mode. */
      message?: string
      /** Message validity fence for facts that can change on the next poll. */
      messageWhileSessionOpen?: string
    }
  | {
      kind: 'transcript'
      slug: string
      sessionId: string
      transcript: TranscriptPresentation
      scroll: number
    }
  | {
      /** The read-only live/closed stream view. Pure display state: the feed
       * only appends freshly read chunks to the accumulated array, and stored
       * parts are never altered. */
      kind: 'session'
      slug: string
      sessionId: string
      stream: string
      status: 'open' | 'closed'
      outcome?: StreamOutcome
      /** The content source: the accumulated part sequence while chunks are
       * readable, or the finalized `UIMessage[]` document once chunks are
       * pruned (or the closed session never had a chunk log). */
      source:
        | { kind: 'parts'; parts: StreamPart[]; lastSeq: number }
        | { kind: 'document'; document: UIMessage[] }
      /** The last failed read's message, shown in place of content until a
       * retry succeeds. */
      error?: string
      /** Tail-follow mode. True while the operator keeps the viewport at the
       * bottom; Up away from the bottom pauses it, back to the bottom
       * resumes. While true the render pins `scroll` to the limit. */
      follow: boolean
      scroll: number
    }

export type SessionDashboardView = Extract<DashboardView, { kind: 'session' }>

export interface ResumeInputView {
  /** The prompt stays bound to this build even while polling re-sorts rows. */
  slug: string
  /** Full operator input, line structure included. Rendering may scroll it,
   * submission never truncates it. */
  value: string
  /** Caret position as a UTF-16 grapheme-boundary offset into `value` — the
   * composer's one string coordinate the controller owns. */
  cursor: number
}

export interface AbortConfirmationView {
  /** Captured build identity; confirmation never retargets after re-sorting. */
  slug: string
}
export interface DashboardCounter {
  current: number
  limit: number
}

export interface DashboardModel {
  viewer?: { dispatchedBy?: string }
  rollback?: DashboardRollback
  handoffs?: DashboardHandoff[]
  repo: string
  /** Ready tickets waiting for a slot — the dispatcher's standing queue depth. */
  queued: number
  /** Shared slot counter: builds holding a slot against configured capacity;
   * paused, blocked and idle builds hold none. */
  active: DashboardCounter
  capacity?: DispatchCapacity
  /** Absent: the recorded run's effective configuration projected this model.
   * `no-dispatcher-run`: the repository journal records no dispatcher run, so
   * pipeline configuration (steps, verify universe, capacity) is unknown and
   * `active.limit` is not meaningful. */
  configuration?: 'no-dispatcher-run'
  /** Tickets in the configured triage state from the dispatcher's last
   * successful sample; absent is unknown (`–`). */
  triage?: number
  /** Durable repository intake state (`true` means claims are disabled). */
  drained: boolean
  /** Durable repository-wide hold (`true` means queued builds cannot launch). */
  repositoryPaused: boolean
  /** Durable repository claim-time default for newly claimed builds. */
  defaultAutoMerge: boolean
  /** Durable repository gate reduced from acknowledged journal facts. Pending
   * commands deliberately do not change this field optimistically. */
  harvestPaused: boolean
  /** Stable row identity, never a row index. */
  selection?: DashboardSelection
  /** Invocation-local standby identity, independent of notices and build rows. */
  standby?: string
  /** Release courtesy, separate from transient and startup warnings so those
   * notices can never overwrite one another. Store-only frontends project it
   * from their correlated dispatcher run. */
  availableUpgrade?: string
  /** Process-local warnings/errors, in render order. Routine dispatcher
   * notices never enter the interactive model; absence (or an empty array)
   * means the warning chrome is omitted. */
  warningLines?: readonly string[]
  /** Ephemeral blocked-resume field; never derived from or stored in events. */
  resumeInput?: ResumeInputView
  /** Ephemeral destructive-action confirmation; the first `a` writes nothing. */
  abortConfirmation?: AbortConfirmationView
  /** Nested read-only dashboard mode. Omission is the byte-stable list view. */
  view?: DashboardView
  builds: DashboardBuild[]
  /** Present only for an open run or unresolved run-level attention. It is
   * selectable display state, never a synthetic build. */
  harvest?: DashboardHarvest
}

/**
 * §15.5 sets the reducer's precedence to paused > blocked and documents why:
 * pausing is the operator's explicit instruction, and the escalation is not
 * lost — it stays in `openEscalations`, so resuming reports blocked again. The
 * spec asks for the opposite VISUALLY ("a build with unresolved blockers is
 * treated as blocked even when it is also manually paused"). Both hold at once
 * because the reducer retains both facts: the display overrides, the lifecycle
 * does not. A paused+blocked build still parks on `paused` in `decideNext`,
 * exactly as today.
 */
export function effectiveStatus(state: BuildState): EffectiveStatus | BuildState['status'] {
  // Terminal outcomes outrank every pending command and visual override. An
  // acknowledged abort remains in its cleanup display stage, while `done`
  // stays filterable as terminal, unless an escalation raised after
  // completion is still open: that build reads `blocked` until an operator
  // acknowledges it. Only nonterminal abort intent projects as `aborting`;
  // blocked and pause/resume overrides follow it.
  if (state.status === 'done') return openOnDone(state) ? 'blocked' : 'done'
  if (state.status === 'aborted') return 'cleaning'
  if (state.pendingCommands.some((command) => command.command === 'abort')) return 'aborting'
  const resting = restingStatus(state)
  if (resting === 'running' && state.pendingCommands.some((command) => command.command === 'pause'))
    return 'pausing'
  if (resting === 'paused' && state.pendingCommands.some((command) => command.command === 'resume'))
    return 'resuming'
  return resting
}

/** `effectiveStatus` with every pending command ignored: what the build rests
 * on until a pause, resume or abort is acknowledged. */
export function restingStatus(
  state: BuildState,
): Exclude<EffectiveStatus, 'pausing' | 'resuming' | 'aborting'> | 'done' {
  if (state.status === 'done') return openOnDone(state) ? 'blocked' : 'done'
  if (state.status === 'aborted') return 'cleaning'
  if (state.kind === 'node' && integrationFailed(state)) return 'blocked'
  // A ticket wait whose escalation is the only one open reads as waiting; any
  // other open question outranks it and the build reads blocked.
  const wait = openTicketWait(state)
  if (
    wait !== undefined &&
    state.openEscalations.every((escalation) => escalation.id === wait.escalation)
  )
    return 'waiting'
  if (
    (state.status === 'paused' || state.status === 'blocked') &&
    state.openEscalations.length > 0
  ) {
    return 'blocked'
  }
  return state.status
}

/** The lifecycle facts a nonterminal build's status word is chosen from
 * (`buildStatusText`), or undefined for a `done` build. A `done` build with an
 * open escalation rests `blocked` with the `done` marker and nothing else: no
 * command or merge decision applies to it. Display-only. */
export function statusBasis(state: BuildState): StatusBasis | undefined {
  const resting = restingStatus(state)
  if (resting === 'done') return undefined
  if (state.status === 'done') return { resting: 'blocked', runner: false, done: true }
  const pending = (command: string) => state.pendingCommands.some((c) => c.command === command)
  const settled = epilogueLeaf(state)
    ? state.landing?.command?.kind === 'hold'
      ? ('hold' as const)
      : landingAuthorized(state.landing)
        ? ('merging' as const)
        : ('decision' as const)
    : undefined
  const waitTickets =
    resting === 'waiting' ? openTicketWait(state)?.tickets.map((ticket) => ticket.id) : undefined
  return {
    resting,
    ...(pending('pause') ? { pause: true as const } : {}),
    ...(pending('abort') ? { abort: true as const } : {}),
    ...(pending('resume') ? { resume: true as const } : {}),
    runner: state.openExecution !== undefined,
    ...(state.kind === 'node' ? { node: true as const } : {}),
    ...(settled !== undefined ? { settled } : {}),
    ...(reviseSpecPending(state) ? { reviseSpec: true as const } : {}),
    ...(waitTickets?.length ? { waitTickets } : {}),
    ...(state.prState === 'merged' ? { merged: true as const } : {}),
  }
}

function isVisible(status: EffectiveStatus | BuildState['status']): status is EffectiveStatus {
  return (
    status === 'queued' ||
    status === 'running' ||
    status === 'collecting' ||
    status === 'pausing' ||
    status === 'paused' ||
    status === 'resuming' ||
    status === 'blocked' ||
    status === 'waiting' ||
    status === 'aborting' ||
    status === 'cleaning'
  )
}

export function autoMergeDisplay(state: BuildState): AutoMergeDisplay {
  if (state.landing?.decision || state.landing?.command) {
    if (state.landing.command?.kind === 'hold' && !state.pr && !state.landing.native?.enabled)
      return 'off'
    if (state.landing.command?.kind === 'hold')
      return state.landing.acknowledgedSeq === state.landing.command.seq ? 'off' : 'cancelling'
    if (landingAuthorized(state.landing))
      return state.landing.native?.enabled &&
        state.landing.native.decisionSeq === state.landing.decision?.seq
        ? 'enabled'
        : (currentLandingFallback(state.landing)?.mode ?? 'requested')
    return 'off'
  }
  const { requested, commandSeq, applied } = state.autoMerge
  if (requested) {
    return applied?.enabled === true && applied.commandSeq === commandSeq ? 'enabled' : 'requested'
  }
  if (commandSeq === undefined) return 'off'
  if (applied?.enabled === false && applied.commandSeq === commandSeq) return 'off'
  // Before a PR exists, cancellation clears the durable desired flag and there
  // is no remote state to wait on. Once a PR (or prior enabled fact) exists,
  // keep the pending disable visible until its correlated fact lands.
  if (state.pr === undefined && applied?.enabled !== true) return 'off'
  return 'cancelling'
}

/** The shared no-consent wording for a build parked on an open PR. One string
 * so the terminal row/detail and the web row/detail say the same words, and
 * so it names the per-build control that unblocks the parked build. */
export function autoMergeConsentReason(slug: string): string {
  return `Merge awaits consent — use ab merge ${slug}; use ab hold ${slug} to withdraw consent`
}

/**
 * One step, built through one helper so the precedence rule cannot be applied
 * inconsistently: **`current > done > provisional > pending`**. In particular,
 * an active occurrence stays current even when an earlier terminal output for
 * that same occurrence exists. `producedOutput` is display-only and means a
 * terminal event exists in the current round/cycle — never merely a start or
 * an open timing interval.
 */
interface StepExtra {
  producedOutput?: boolean
  qualifier?:
    | 'cancelled'
    | 'failed'
    | 'skipped'
    | 'waiting'
    | 'consent'
    | 'auto'
    | 'held'
    | 'policy pending'
    | `${number}/${number}`
  count?: number
  timing?: StepTiming
  reason?: string
}

function step(label: string, done: boolean, current: boolean, extra: StepExtra = {}): PipelineStep {
  return {
    label,
    state: current
      ? 'current'
      : done
        ? 'done'
        : extra.producedOutput === true
          ? 'provisional'
          : 'pending',
    ...(extra.qualifier !== undefined ? { qualifier: extra.qualifier } : {}),
    ...(extra.count !== undefined ? { count: extra.count } : {}),
    ...(extra.timing !== undefined ? { timing: extra.timing } : {}),
    ...(extra.reason !== undefined ? { reason: extra.reason } : {}),
  }
}

/**
 * Sum the in-scope occurrences of one phase into a `StepTiming`, or `undefined`
 * when the phase never ran in scope (the step shows no time, AC 6). Scope is
 * `startSeq > sinceSeq` — the SAME boundary the step's `done`/`current` state
 * uses, so durations restart in lockstep with states (AC 12). The open
 * occurrence stays open (`runningSince`) only when the build is running; a
 * frozen build (`frozenNow` given) closes it at that instant so its timer does
 * not advance (AC 10).
 */
function timingFor(
  intervals: Record<string, PhaseTiming>,
  key: string,
  sinceSeq: number,
  frozenNow: number | undefined,
): StepTiming | undefined {
  const t = intervals[key]
  if (t === undefined) return undefined
  let accumulatedMs = 0
  let inScope = false
  for (const iv of t.closed) {
    if (iv.startSeq > sinceSeq) {
      accumulatedMs += iv.end - iv.start
      inScope = true
    }
  }
  let runningSince: number | undefined
  if (t.open !== undefined && t.open.startSeq > sinceSeq) {
    inScope = true
    if (frozenNow !== undefined) accumulatedMs += Math.max(0, frozenNow - t.open.start)
    else runningSince = t.open.start
  }
  if (!inScope) return undefined
  return { accumulatedMs, ...(runningSince !== undefined ? { runningSince } : {}) }
}

/**
 * `record` + `state` → one dashboard row, or `null` only for terminal builds.
 *
 * `config` is the dispatcher's live snapshot; `pinnedConfig` (SPEC §16.1) is
 * the build's own pipeline — its deposited effective-config artifact's
 * build-owned sections composed over `config`'s deployment-owned ones. A
 * build's verify/finalize universe and next-action are decided from the
 * pinned pipeline: the live snapshot describes the base branch, which a
 * pinned build may never execute (the AUT-366 class). Absent artifact ⇒ the
 * live config, the pre-pin behavior.
 */
export function projectBuild(
  record: BuildRecord,
  state: BuildState,
  config: Config,
  events: AbEvent[],
  streams?: readonly StreamRecord[],
  pinnedConfig?: Config,
): DashboardBuild | null {
  return projectBuildFromFacts(
    record,
    state,
    {
      dashboard: dashboardFactsReducer.reduce(events),
      log: indexLog(events),
      deferral: currentDeferralObservationReducer.reduce(events),
    },
    config,
    streams,
    pinnedConfig,
  )
}

/** The reduced facts a row renders from, beside the build state: what
 * `projectBuild` derives from the event array, advanced incrementally. */
export interface DashboardRowFacts {
  dashboard: DashboardFacts
  log: LogIndex
  deferral: DeferralLedger
}

/** `projectBuild` over already-reduced facts — the one implementation of the
 * row projection, so a snapshot-backed row and a replayed row cannot differ. */
export function projectBuildFromFacts(
  record: BuildRecord,
  state: BuildState,
  facts: DashboardRowFacts,
  config: Config,
  streams?: readonly StreamRecord[],
  pinnedConfig?: Config,
): DashboardBuild | null {
  const pipeline = pinnedConfig ?? config
  const dashboard = facts.dashboard
  const status = effectiveStatus(state)
  if (!isVisible(status)) return null
  const basis = statusBasis(state)
  const wait = dashboardWait(state)
  const objective = projectObjectiveRow(state)
  const abortProgress =
    status === 'aborting'
      ? state.status === 'queued'
        ? 'abort requested; waiting for dispatcher acknowledgement'
        : 'abort requested; waiting for running work to stop'
      : status === 'cleaning'
        ? 'running work stopped; abort cleanup pending or in progress'
        : undefined

  if (status === 'queued' && state.kind !== 'node') {
    const created = dashboard.created
    const workspace = dashboard.workspaceProvisioned
    const released = dashboard.workspaceReleased
    const openWorkspace =
      workspace !== undefined && (released === undefined || workspace > released)
    const spec = dashboard.specLanded
    const commentPosted = dashboard.commentPosted
    const latestFailure = dashboard.latestFailure
    const failureSuperseded =
      latestFailure !== undefined &&
      ((latestFailure.stage === 'create' && created !== undefined && created > latestFailure.seq) ||
        (latestFailure.stage === 'workspace' &&
          workspace !== undefined &&
          workspace > latestFailure.seq) ||
        (latestFailure.stage === 'spec' && spec !== undefined && spec > latestFailure.seq) ||
        (latestFailure.stage === 'comment' &&
          commentPosted !== undefined &&
          commentPosted > latestFailure.seq))
    const dispatch =
      state.discardRequest !== undefined
        ? 'discard requested; cleanup and Ready handback pending'
        : latestFailure !== undefined && !failureSuperseded
          ? `dispatch ${latestFailure.stage} failed (attempt ${latestFailure.attempt}): ${latestFailure.error}`
          : created === undefined
            ? 'dispatch initialization pending'
            : !openWorkspace
              ? 'workspace provisioning pending'
              : spec === undefined
                ? 'spec import pending'
                : 'runner attachment pending'
    return {
      slug: record.slug,
      ...buildVocabulary(state),
      target: state.target?.ticket.id ?? state.baseBranch ?? config.baseBranch,
      targetDistance: workTargetDistance(state, facts.log.restack),
      tree: projectTree(record, state, facts.log.restack, pipeline.verify.steps),
      integrationRow: projectIntegrationRow(record, state, facts.log.restack, config),
      ...(objective !== undefined ? { objectiveRow: objective } : {}),
      integrationDetail: projectIntegrationDetail(
        record,
        state,
        facts.log.restack,
        config,
        pipeline,
      ),
      ...(state.janitor?.attention
        ? { setupError: `Janitor failing: ${state.janitor.message}` }
        : {}),
      collectionIdentity: {
        repo: record.repo,
        source: record.ticket?.source,
        id: record.ticket?.id,
        targetBuild: state.target?.build,
        targetSource: state.target?.ticket.source,
        targetId: state.target?.ticket.id,
        status: state.status,
        title: record.ticket?.title,
        url: record.ticket?.url,
        phase:
          state.currentPhase?.phase ??
          buildVocabulary(state).integration ??
          state.phase ??
          state.status,
        createdAt: record.createdAt,
      },
      status,
      ...(basis !== undefined ? { statusBasis: basis } : {}),
      alsoPaused: false,
      ...(record.ticket?.id !== undefined ? { ticketId: record.ticket.id } : {}),
      steps: [],
      dispatch,
      blockers: [],
      landing: state.landing,
      autoMerge: autoMergeDisplay(state),
      sessions: projectSessions(dashboard.sessionEvents, streams, dashboard.judgeSessions),
    }
  }

  if (abortProgress !== undefined) {
    return {
      slug: record.slug,
      ...buildVocabulary(state),
      target: state.target?.ticket.id ?? state.baseBranch ?? config.baseBranch,
      targetDistance:
        state.kind === 'node' ? undefined : workTargetDistance(state, facts.log.restack),
      tree: projectTree(record, state, facts.log.restack, pipeline.verify.steps),
      integrationRow: projectIntegrationRow(record, state, facts.log.restack, config),
      ...(objective !== undefined ? { objectiveRow: objective } : {}),
      integrationDetail: projectIntegrationDetail(
        record,
        state,
        facts.log.restack,
        config,
        pipeline,
      ),
      ...(state.janitor?.attention
        ? { setupError: `Janitor failing: ${state.janitor.message}` }
        : {}),
      collectionIdentity: {
        repo: record.repo,
        source: record.ticket?.source,
        id: record.ticket?.id,
        targetBuild: state.target?.build,
        targetSource: state.target?.ticket.source,
        targetId: state.target?.ticket.id,
        status: state.status,
        title: record.ticket?.title,
        url: record.ticket?.url,
        phase:
          state.currentPhase?.phase ??
          buildVocabulary(state).integration ??
          state.phase ??
          state.status,
        createdAt: record.createdAt,
      },
      status,
      ...(basis !== undefined ? { statusBasis: basis } : {}),
      alsoPaused: false,
      ...(record.ticket?.id !== undefined ? { ticketId: record.ticket.id } : {}),
      steps: [],
      abortProgress,
      ...(wait !== undefined ? { wait } : {}),
      blockers: state.openEscalations
        .filter((escalation) => escalation.id !== wait?.escalation)
        .map((escalation) => escalation.question),
      ...(state.reviewRoundCeilings.plan !== undefined ||
      state.reviewRoundCeilings.code !== undefined
        ? { reviewRoundCeilings: { ...state.reviewRoundCeilings } }
        : {}),
      landing: state.landing,
      autoMerge: autoMergeDisplay(state),
      ...(state.pr !== undefined && state.prState !== undefined
        ? { pr: { url: state.pr.url, state: state.prState } }
        : {}),
      sessions: projectSessions(dashboard.sessionEvents, streams, dashboard.judgeSessions),
    }
  }

  // ── Boundaries ────────────────────────────────────────────────────────────
  //
  // A revise-spec answer whose `spec.revised` has not landed yet (§6.3,
  // engine.ts:221-227): the engine is parked on `wait{awaiting-spec}` and will
  // restart the build from plan the instant the revision arrives. This window
  // is HUMAN-paced — the operator is off rewriting the spec — so it is exactly
  // the durable state this dashboard exists to render, and rendering
  // `finalize [x] merge [>] waiting` in it would be a wrong answer: every one
  // of those steps is about to re-run. A pending restart therefore raises the
  // boundary the same way the landed one will. (`decideNext` returns `wait`
  // here, naming no phase, so the engine oracle in the tests is blind to this
  // state — it is asserted by hand.)
  // A reopen whose spec is not published yet is the same window (§15.7).
  const pendingRestart =
    state.answeredEscalations.some(
      (e) => e.resolution === 'revise-spec' && e.answeredSeq > state.restartSince,
    ) ||
    (state.kind !== 'node' && reopenSpecPending(state))
  const restartSince = pendingRestart ? state.lastSeq : state.restartSince
  // A feedback-only reopen restarts the code half alone (log-index
  // `codeRestartSeq`): implement, code review, verify and finalize re-run
  // while the plan stays approved.
  const codeSince = Math.max(restartSince, state.reopen?.seq ?? 0)
  const cycleSince = Math.max(state.verify.cycleSince, codeSince)
  // Post-steps re-run after a restart too (engine.ts:710-712). Their reducer
  // projection is full-log history, so the same effective boundary handles
  // both a landed revision and the pending human-paced restart window.
  const finalizeSteps = state.finalizeSteps.filter((completion) => completion.seq > codeSince)

  /**
   * The current phase, scoped to the current spec.
   *
   * `currentPhase` is latest-wins over the FULL log — the same shape as
   * `plan.approved` and `prState`, and stale for the same reason. `start()`
   * sets `currentPhase` and only that phase's OWN terminal event clears it
   * (`reducer.ts`); `escalation.raised` deliberately does not
   * (the phase still needs re-running), and `spec.revised` advances
   * `restartSince` and `cycleSince` but does not clear these. So a phase that
   * was in flight when a restart landed still reads as running.
   *
   * That is the plan's own defect class in the one predicate its rule never
   * quantified over — `current`, not `done` — so it gets the same treatment:
   * across a restart (landed OR pending) nothing is current until a new
   * `*.started` lands. That is exactly what the engine does; it re-runs the
   * loops from plan (engine.ts:466) rather than resuming the interrupted
   * phase, and during a pending restart it runs nothing at all
   * (engine.ts:221-227).
   *
   * `reconcile` is included deliberately. The epilogue is restart-orthogonal
   * in the facts it routes on (engine.ts:161-162) — but rule 3 preempts it
   * while a restart is pending, and once one lands the engine goes to plan and
   * only re-reaches the epilogue after a full rebuild re-opens the PR. A
   * pre-restart `reconcile.started` is not "reconcile is running now".
   */
  const scoped = (ctx: PhaseContext | undefined): PhaseContext | undefined =>
    ctx !== undefined && ctx.seq > restartSince ? ctx : undefined
  const activePhase = scoped(state.currentPhase)

  // ── Timing ────────────────────────────────────────────────────────────────
  // Per-occurrence durations from the raw log — the reducer collapses them
  // away, so they are derived here (display-only, at the one call site that
  // already has the log in hand). A running build keeps its open interval live
  // (the renderer ticks it against `now`); a paused build freezes every open
  // interval at its acknowledgement (including while a resume is pending), while a
  // blocked build freezes at the latest non-distance durable event. Timers do
  // not advance behind either gate (AC 10). Each step scopes by the SAME seq boundary its state uses, so
  // durations and states restart in lockstep (AC 12).
  const intervals = dashboard.intervals
  const pausedAt = state.status === 'paused' ? dashboard.pausedAt : undefined
  const activityAt = facts.log.restack.activityAt ?? state.lastEvent?.ts
  const frozenNow =
    state.status === 'running'
      ? undefined
      : pausedAt !== undefined
        ? Date.parse(pausedAt)
        : activityAt !== undefined
          ? Date.parse(activityAt)
          : undefined

  // ── Shared derivations ────────────────────────────────────────────────────
  // ORDER MATTERS: `cycleFailed` must be defined before `codeDone` reads it.
  const cycle = state.verify.results.filter((r) => r.seq > cycleSince)
  const cycleFailed = cycle.some((r) => r.outcome === 'fail')
  const verifyPassed = (s: string): boolean =>
    cycle.some((r) => r.step === s && r.outcome === 'pass')
  const verifySkipped = (s: string): boolean =>
    cycle.some((r) => r.step === s && r.outcome === 'skipped')
  const verifySatisfied = (s: string): boolean => verifyPassed(s) || verifySkipped(s)
  const verifyDrained = !cycleFailed && pipeline.verify.steps.every(verifySatisfied)

  // A loop is settled only if its standing approval survived the last restart
  // AND no later producer round reopened it. `approved` alone is a full-log
  // boolean and lies in both cases.
  const loopDone = (
    approval: { seq: number; round: number } | undefined,
    producerRound: number,
    since: number,
  ): boolean => approval !== undefined && approval.seq > since && approval.round === producerRound

  const planDone = loopDone(state.plan.approval, state.plan.round, restartSince)
  // `&& !cycleFailed`: a verify failure reopens the CODE loop (§15.6-A) the
  // MOMENT it lands — long before `implement.started` moves `implement.round`,
  // and under default policy that start may never come (see below).
  const codeDone =
    loopDone(state.codeReviewApproval, state.implement.round, codeSince) && !cycleFailed

  // A loop row is provisional only when ITS terminal output belongs to the
  // reducer's currently tracked round and landed after the effective restart
  // boundary. Starts and timing intervals are deliberately insufficient: a
  // crashed phase has run, but has produced no output. Matching the round also
  // drops a review verdict as soon as the next producer round starts.
  const planProduced = producedAfter(
    dashboard.produced.planCompleted,
    state.plan.round,
    restartSince,
  )
  const planReviewProduced = producedAfter(
    dashboard.produced.planReviewVerdict,
    state.plan.round,
    restartSince,
  )
  const implementProduced = producedAfter(
    dashboard.produced.implementCompleted,
    state.implement.round,
    codeSince,
  )
  const codeReviewProduced = producedAfter(
    dashboard.produced.codeReviewVerdict,
    state.implement.round,
    codeSince,
  )

  // Finalize ran for the CURRENT spec — NOT `prState !== undefined`, which a
  // spec restart never resets while the engine re-runs finalize from scratch.
  const finalizeDone = state.finalizeCompletedSeq > codeSince
  const postStepsDrained = pipeline.finalize.steps.every((s) =>
    finalizeSteps.some((f) => f.step === s),
  )

  const at = (phase: string): boolean => activePhase?.phase === phase
  // Retain first-round counts for detail rendering. The compact renderer still
  // suppresses `/1`, preserving its existing density and output.
  const planCount = state.plan.round > 0 ? state.plan.round : undefined
  const codeCount = state.implement.round > 0 ? state.implement.round : undefined

  const steps: PipelineStep[] = [
    step('plan', planDone, at('plan'), {
      producedOutput: planProduced,
      count: planCount,
      timing: timingFor(intervals, 'plan', restartSince, frozenNow),
    }),
    step('plan-review', planDone, at('plan-review'), {
      producedOutput: planReviewProduced,
      count: planCount,
      timing: timingFor(intervals, 'plan-review', restartSince, frozenNow),
    }),
    step('implement', codeDone, at('implement'), {
      producedOutput: implementProduced,
      count: codeCount,
      timing: timingFor(intervals, 'implement', codeSince, frozenNow),
    }),
    step('code-review', codeDone, at('code-review'), {
      producedOutput: codeReviewProduced,
      count: codeCount,
      timing: timingFor(intervals, 'code-review', codeSince, frozenNow),
    }),
  ]

  // A reopened leaf names who sent it back on the step it re-entered.
  const reopened = reopenedSummary(state)
  if (reopened !== undefined) {
    const index = steps.findIndex((entry) => entry.label === reopened.route)
    if (index >= 0) steps[index] = { ...steps[index]!, reason: reopenedText(reopened) }
  }

  for (const s of pipeline.verify.steps) {
    const phase = verifyPhase(s)
    const current =
      (
        state.verify.running ?? (state.verify.currentStep ? [state.verify.currentStep] : [])
      ).includes(s) && activePhase !== undefined
    const stepResults = cycle.filter((r) => r.step === s)
    // The attempt COUNT comes from `currentPhase.attempt` for the running step
    // — the attempt ACTUALLY running (`verify.started` populates it directly),
    // never `verify.maxAttemptSeen`, which is a full-log high-water and names
    // the previous cycle in the window after a boundary move. A non-running
    // step takes the max attempt among its results IN THE CURRENT CYCLE, so a
    // past cycle's attempt can never leak. Rendered as `/n` only when > 1.
    const maxAttempt =
      current && activePhase?.attempt !== undefined
        ? activePhase.attempt
        : stepResults.length > 0
          ? Math.max(...stepResults.map((r) => r.attempt))
          : undefined
    const count = maxAttempt
    // `!cycleFailed &&`: §15.6-A re-runs the cycle FROM THE FIRST STEP, so
    // once any step in the cycle has failed, an earlier step's pass in that
    // same cycle is not durably done either. The failing step keeps a `failed`
    // qualifier so the operator does not lose the information; completed rows
    // are provisional because they produced output but will genuinely re-run.
    steps.push(
      step(phase, !cycleFailed && verifySatisfied(s), current, {
        producedOutput: stepResults.length > 0,
        qualifier: Object.values(state.verifyStage.cancellations).some(
          (c) => c.seq > cycleSince && c.step === s,
        )
          ? 'cancelled'
          : stepResults.some((r) => r.outcome === 'fail')
            ? 'failed'
            : stepResults.some((r) => r.outcome === 'skipped')
              ? 'skipped'
              : undefined,
        reason:
          Object.values(state.verifyStage.cancellations)
            .filter((c) => c.seq > cycleSince && c.step === s)
            .map((c) => `not run: cancelled by verify:${c.cause.step}`)
            .at(-1) ?? stepResults.find((r) => r.skipCause !== undefined)?.reason,
        count,
        timing: timingFor(intervals, phase, cycleSince, frozenNow),
      }),
    )
  }

  steps.push(
    step('finalize', finalizeDone, at('finalize'), {
      timing: timingFor(intervals, 'finalize', codeSince, frozenNow),
    }),
  )
  for (const s of pipeline.finalize.steps) {
    // Post-steps have no `.started` event, so they carry no timing.
    const done = finalizeSteps.find((f) => f.step === s)
    steps.push(
      step(s, done !== undefined, false, { qualifier: done?.ok === false ? 'failed' : undefined }),
    )
  }

  // Conditional (§15.7): the epilogue is not guaranteed future work, so the
  // row appears only once a conflict activates it. `reconcileAttempts` is
  // full-log — legitimately, per the rule above: the engine routes the
  // epilogue on the same full-log values (engine.ts:402,:416), so a restart
  // genuinely does not re-run reconcile and the display agrees.
  if (state.prState === 'conflicted' || state.reconcileAttempts > 0) {
    steps.push(
      step(
        'reconcile',
        state.reconcileAttempts > 0 && state.prState !== 'conflicted',
        at('reconcile'),
        {
          count: state.reconcileAttempts > 0 ? state.reconcileAttempts : undefined,
          // Full-log scope (sinceSeq 0), matching reconcile's full-log
          // done/current predicate: the epilogue is restart-orthogonal.
          timing: timingFor(intervals, 'reconcile', 0, frozenNow),
        },
      ),
    )
  }

  // Merge is never `done` for a LISTED build — a merged build is `done` and
  // filtered out above. It is `current` exactly when the engine would return
  // `wait{awaiting-pr}`: the PR is open and every piece of work behind it has
  // drained. `prState === 'open'` alone is not enough — it is set at
  // `finalize.completed` AND again at `reconcile.completed`, both with real
  // work outstanding.
  const mergeCurrent =
    finalizeDone &&
    state.prState === 'open' &&
    verifyDrained &&
    postStepsDrained &&
    activePhase === undefined
  // Advisory distance refreshes must not restart the merge waiting clock.
  // Retain the last lifecycle activity when the engine parks awaiting its PR.
  // Frozen at that same ts when the build is not running.
  const lastMs = activityAt === undefined ? 0 : Date.parse(activityAt)
  const mergeTiming: StepTiming | undefined = !mergeCurrent
    ? undefined
    : frozenNow !== undefined
      ? { accumulatedMs: Math.max(0, frozenNow - lastMs) }
      : { accumulatedMs: 0, runningSince: lastMs }
  steps.push(step('merge', false, mergeCurrent, { qualifier: 'waiting', timing: mergeTiming }))
  const autoMerge = autoMergeDisplay(state)
  // Only a recorded consent decision can ask the operator to land. A
  // finalized PR may still be awaiting the dispatcher's readiness decision.
  if (mergeCurrent && !landingAuthorized(state.landing)) {
    const reason =
      state.landing?.command?.kind === 'hold'
        ? heldMergeReason(record.slug, holdReason(state.landing))
        : state.landing?.decision?.mode === 'consent'
          ? autoMergeConsentReason(record.slug)
          : 'Merge policy decision pending'
    steps[steps.length - 1] = { ...steps[steps.length - 1]!, reason }
  } else if (mergeCurrent && state.pr !== undefined && state.prState === 'open') {
    const fallback = currentLandingFallback(state.landing)
    if (fallback !== undefined)
      steps[steps.length - 1] = {
        ...steps[steps.length - 1]!,
        reason: landingFallbackReason(fallback, state.pr.number),
      }
  }

  const setupError = state.janitor?.attention
    ? `Janitor failing: ${state.janitor.message}`
    : state.infrastructureFailure !== undefined
      ? `${state.infrastructureFailure.provider} ${state.infrastructureFailure.operation} failed ` +
        `(attempt ${state.infrastructureFailure.attempt}, ${state.infrastructureFailure.cause}${
          state.infrastructureFailure.cleanupPending ? ', cleanup pending' : ''
        }): ${state.infrastructureFailure.error}`
      : state.setupFailure === undefined
        ? undefined
        : `[commands].setup ${JSON.stringify(state.setupFailure.command)} failed ` +
          `(attempt ${state.setupFailure.attempt}, ${
            state.setupFailure.exitStatus === null
              ? 'exit status unavailable'
              : `exit status ${state.setupFailure.exitStatus}`
          }): ${state.setupFailure.output || '(no output)'}`

  const decision = decideNextFromFacts(state, facts.log, pipeline)
  const mergeWaitReason =
    decision.kind === 'wait' && decision.reason === 'awaiting-pr'
      ? currentLandingWaitReasonFrom(facts.deferral, state)
      : undefined
  const ciFailure = currentCiFailure(state)

  return {
    slug: record.slug,
    ...buildVocabulary(state),
    target: state.target?.ticket.id ?? state.baseBranch ?? config.baseBranch,
    targetDistance:
      state.kind === 'node' ? undefined : workTargetDistance(state, facts.log.restack),
    tree: projectTree(record, state, facts.log.restack, pipeline.verify.steps),
    integrationRow: projectIntegrationRow(record, state, facts.log.restack, config),
    ...(objective !== undefined ? { objectiveRow: objective } : {}),
    integrationDetail: projectIntegrationDetail(record, state, facts.log.restack, config, pipeline),
    collectionIdentity: {
      repo: record.repo,
      source: record.ticket?.source,
      id: record.ticket?.id,
      targetBuild: state.target?.build,
      targetSource: state.target?.ticket.source,
      targetId: state.target?.ticket.id,
      status: state.status,
      title: record.ticket?.title,
      url: record.ticket?.url,
      phase:
        state.currentPhase?.phase ??
        buildVocabulary(state).integration ??
        state.phase ??
        state.status,
      createdAt: record.createdAt,
    },
    status,
    ...(basis !== undefined ? { statusBasis: basis } : {}),
    alsoPaused: state.status === 'paused' && (status === 'blocked' || status === 'waiting'),
    ...(record.ticket?.id !== undefined ? { ticketId: record.ticket.id } : {}),
    steps:
      state.kind === 'node'
        ? [
            step('spec', state.specRev !== undefined, false),
            step('open', state.nodeOpened !== undefined, state.nodeOpened === undefined),
            step(buildVocabulary(state).integration!, false, state.nodeOpened !== undefined),
            step('merge', false, state.pr !== undefined, {
              qualifier: 'waiting',
              reason: !integrationComplete(state)
                ? `integration incomplete${state.integration?.observation?.openChildren.length ? `: ${state.integration.observation.openChildren.join(', ')}` : ''}`
                : integrationFailed(state)
                  ? 'verification failed; file a repair child targeting this node'
                  : !state.integration?.cycle || !integrationCycleVerified(state)
                    ? 'integration awaits verification'
                    : !landingAuthorized(state.landing)
                      ? 'integration awaits explicit per-build consent'
                      : 'integration awaits guarded merge',
            }),
          ]
        : steps,
    ...(setupError !== undefined ? { setupError } : {}),
    ...(wait !== undefined ? { wait } : {}),
    blockers: [
      ...state.openEscalations.filter((e) => e.id !== wait?.escalation).map((e) => e.question),
      ...(state.kind === 'node' && integrationFailed(state)
        ? ['verification failed: file a repair child targeting this node']
        : []),
      ...(mergeWaitReason !== undefined ? [mergeWaitReason] : []),
    ],
    ...(state.reviewRoundCeilings.plan !== undefined || state.reviewRoundCeilings.code !== undefined
      ? { reviewRoundCeilings: { ...state.reviewRoundCeilings } }
      : {}),
    landing: state.landing,
    autoMerge,
    ...(state.pr !== undefined && state.prState !== undefined
      ? { pr: { url: state.pr.url, state: state.prState } }
      : {}),
    sessions: projectSessions(dashboard.sessionEvents, streams, dashboard.judgeSessions),
    ...(ciFailure !== undefined
      ? { alert: { tone: 'red' as const, text: capitalize(ciFailureText(ciFailure)) } }
      : {}),
  }
}

function capitalize(text: string): string {
  return text.charAt(0).toUpperCase() + text.slice(1)
}

function harvestStepTiming(
  occurrences: Array<{
    step: string
    startedAt: string
    completedAt?: string
  }>,
  name: string,
  frozenAt?: number,
): StepTiming | undefined {
  const matching = occurrences.filter((occurrence) => occurrence.step === name)
  if (matching.length === 0) return undefined
  let accumulatedMs = 0
  let runningSince: number | undefined
  for (const occurrence of matching) {
    const start = Date.parse(occurrence.startedAt)
    if (occurrence.completedAt !== undefined) {
      accumulatedMs += Math.max(0, Date.parse(occurrence.completedAt) - start)
    } else if (frozenAt !== undefined) {
      accumulatedMs += Math.max(0, frozenAt - start)
    } else {
      runningSince = start
    }
  }
  return {
    accumulatedMs,
    ...(runningSince !== undefined ? { runningSince } : {}),
  }
}

/** A deliberate escalation has no dedicated acknowledgement event. For display
 * only, pair a post-terminal human resume request with the later kernel resume
 * that consumed it. A countermanding pause invalidates the pending request,
 * matching the repository reducer's command semantics. */
function escalationAttentionDismissed(events: RepositoryEvent[], terminalSeq: number): boolean {
  let pendingHumanResume = false
  for (const event of events) {
    if (event.seq <= terminalSeq) continue
    if (event.type === 'harvest.resume-requested' && event.actor.kind === 'human') {
      pendingHumanResume = true
      continue
    }
    if (event.type === 'harvest.pause-requested') {
      pendingHumanResume = false
      continue
    }
    if (event.type === 'harvest.resumed' && pendingHumanResume) return true
  }
  return false
}

function selectDashboardHarvestRun(
  events: RepositoryEvent[] | RepositoryReadFacts,
  state: HarvestState,
): HarvestRunState | undefined {
  const attention = state.runs.find((run) => {
    if (run.status === 'failed') {
      return run.recoveryExhaustion?.attentionAcknowledgedSeq === undefined
    }
    if (run.status !== 'escalated') return false
    return (
      run.terminalSeq === undefined ||
      !(Array.isArray(events)
        ? escalationAttentionDismissed(events, run.terminalSeq)
        : events.dismissedThrough > run.terminalSeq)
    )
  })
  return attention ?? openHarvestRun(state)
}

/** Project one deterministic concrete run. The oldest unresolved failed,
 * exhausted, or escalated attention outranks merely open work; completed and
 * acknowledged terminal history never hides an older actionable run. */
function projectHarvestRun(
  events: RepositoryEvent[] | RepositoryReadFacts,
  state: HarvestState,
): DashboardHarvest | undefined {
  const run = selectDashboardHarvestRun(events, state)
  if (run === undefined || run.status === 'completed') return undefined
  const exhaustion = run.recoveryExhaustion

  const occurrences = run.steps
  const suspended = run.status === 'running' ? run.sessions.at(-1) : undefined
  const suspendedAt = suspended?.status === 'suspended' ? suspended.suspendedAt : undefined
  const stopped = run.status !== 'running' || suspendedAt !== undefined
  const current = (name: string): boolean => {
    if (stopped || state.paused) return false
    const latest = [...occurrences].reverse().find((occurrence) => occurrence.step === name)
    return latest !== undefined && latest.completedSeq === undefined
  }
  const hasCompleted = (name: string): boolean =>
    occurrences.some(
      (occurrence) => occurrence.step === name && occurrence.completedSeq !== undefined,
    )
  const hasOutcome = (name: string, outcome: string): boolean =>
    occurrences.some((occurrence) => occurrence.step === name && occurrence.outcome === outcome)
  const failedAt = (name: string): boolean => run.status === 'failed' && run.failure?.step === name
  const rounds = Math.max(
    0,
    ...run.proposals.map((proposal) => proposal.round),
    ...run.reviews.map((review) => review.round),
    ...occurrences.map((occurrence) => occurrence.round ?? 0),
  )
  const count = rounds > 1 ? rounds : undefined
  const approved = run.reviews.some((review) => review.verdict === 'approve')
  const synthOutput = run.proposals.length > 0
  const reviewOutput = run.reviews.length > 0
  const failureStoppedAt =
    run.status !== 'failed'
      ? undefined
      : Array.isArray(events)
        ? [...events]
            .reverse()
            .find(
              (event) =>
                event.type === 'harvest.failed' &&
                event.payload.run === run.run &&
                !event.payload.willRetry,
            )?.ts
        : events.failedAt[JSON.stringify(run.run)]
  // Both durable stop states freeze any open occurrence. A failure normally
  // closes its step immediately afterward, but projecting the boundary itself
  // must never make an errored row look like work is still accumulating time.
  const stops = [state.pausedAt, failureStoppedAt, suspendedAt]
    .filter((at): at is string => at !== undefined)
    .map((at) => Date.parse(at))
  const frozenAt = stops.length > 0 ? Math.min(...stops) : undefined
  const steps: PipelineStep[] = [
    step('scan', hasOutcome('scan', 'completed'), current('scan'), {
      qualifier: failedAt('scan') ? 'failed' : undefined,
      producedOutput: hasCompleted('scan'),
      timing: harvestStepTiming(occurrences, 'scan', frozenAt),
    }),
    step(
      'synthesize',
      synthOutput && (approved || stopped) && !failedAt('synthesize'),
      current('synthesize'),
      {
        producedOutput: synthOutput || hasCompleted('synthesize'),
        qualifier: failedAt('synthesize') ? 'failed' : undefined,
        count,
        timing: harvestStepTiming(occurrences, 'synthesize', frozenAt),
      },
    ),
    step(
      'review',
      reviewOutput && (approved || stopped) && !failedAt('review'),
      current('review'),
      {
        producedOutput: reviewOutput || hasCompleted('review'),
        qualifier: failedAt('review') ? 'failed' : undefined,
        count,
        timing: harvestStepTiming(occurrences, 'review', frozenAt),
      },
    ),
    step('file', false, current('file'), {
      producedOutput: hasCompleted('file'),
      qualifier: failedAt('file') ? 'failed' : undefined,
      timing: harvestStepTiming(occurrences, 'file', frozenAt),
    }),
  ]
  const recoveryAttempts = run.recoveryRequests.length
  const recoveryLimit =
    exhaustion?.limit ?? run.recoveryRequests.at(-1)?.limit ?? DEFAULT_MAX_HARVEST_RECOVERY_ATTEMPTS
  const stoppedAt = run.failure
    ? `${run.failure.step}${run.failure.round !== undefined ? ` r${run.failure.round}` : ''}`
    : undefined
  const detail =
    run.escalation !== undefined
      ? run.escalation.reason
      : exhaustion !== undefined
        ? `recovery exhausted - human attention required; stopped at ${exhaustion.step}${
            exhaustion.round !== undefined ? ` r${exhaustion.round}` : ''
          }; pending ${exhaustion.releasedObservations.length}`
        : run.failure !== undefined
          ? `stopped at ${stoppedAt} - automatic recovery ${recoveryAttempts}/${recoveryLimit}; ${run.failure.error}`
          : recoveryAttempts > 0
            ? `automatic recovery ${recoveryAttempts}/${recoveryLimit} resumed`
            : undefined
  const hasPendingResume = state.pendingCommands.some((command) => command.command === 'resume')
  const action: HarvestRunAction | undefined =
    state.paused || hasPendingResume
      ? undefined
      : run.status === 'failed'
        ? exhaustion === undefined
          ? 'resume'
          : 'acknowledge'
        : run.status === 'escalated'
          ? 'acknowledge'
          : undefined
  return {
    kind: 'harvest',
    run: run.run,
    // A paused gate freezes an open run. Attention statuses remain visible as
    // FAILED/ESCALATED because the header now carries the gate state.
    status:
      state.paused && run.status === 'running' ? 'paused' : suspendedAt ? 'suspended' : run.status,
    steps,
    observations: run.observations.length,
    rounds,
    ...(detail !== undefined ? { detail } : {}),
    ...(action !== undefined ? { action } : {}),
  }
}

interface RepositoryHarvestProjection {
  harvestPaused: boolean
  harvest?: DashboardHarvest
}

/** The repository-journal half of a legacy dashboard frame (AUT-545): the
 * harvest projection and the pause flag exactly as `buildDashboardFromProjected`
 * derives them, exposed for tests that pin the bounded read's equivalence. */
export function projectRepositoryHarvest(
  events: RepositoryEvent[] | RepositoryReadFacts,
): RepositoryHarvestProjection {
  const state = Array.isArray(events) ? reduceHarvest(events) : events.harvest
  const harvest = projectHarvestRun(events, state)
  return {
    harvestPaused: state.paused,
    ...(harvest !== undefined ? { harvest } : {}),
  }
}

export function projectHarvest(
  events: RepositoryEvent[] | RepositoryReadFacts,
): DashboardHarvest | undefined {
  return projectRepositoryHarvest(events).harvest
}

interface DashboardFrameHeader {
  capacityProjection?: DispatchCapacity
  repo: string
  queued: number
  triage?: number
  selection?: DashboardSelection
  standby?: string
  availableUpgrade?: string
  warningLines?: readonly string[]
  resumeInput?: ResumeInputView
}

/** Exact dynamic and configured facts needed by the preprojected live path. */
export interface DashboardHeader extends DashboardFrameHeader {
  activeCount: number
  capacity: number
}

/**
 * Compose a frame from already projected active rows. Keeping repository
 * projection here means build rows (including their phase intervals) may be
 * cached without caching dispatcher settings or Harvest state.
 */
/** A node or parked build waiting for a runner slot says so on its row
 * unless a more urgent alert already stands. Returns copies; cached projected
 * rows stay intact. */
export function decorateSlotWaits(
  rows: readonly DashboardBuild[],
  capacity: DispatchCapacity | undefined,
): DashboardBuild[] {
  const waiting = new Map((capacity?.waitingNodes ?? []).map((node) => [node.slug, node]))
  const parked = new Map((capacity?.waitingBuilds ?? []).map((build) => [build.slug, build]))
  if (!waiting.size && !parked.size) return [...rows]
  return rows.map((row) => {
    const leaf = parked.get(row.slug)
    if (leaf && !row.integrationRow && !row.alert)
      return {
        ...row,
        alert: { tone: 'yellow', text: slotWaitText(leaf.request, leaf.priority ?? 'normal') },
      }
    const node = waiting.get(row.slug)
    if (!node || !row.integrationRow || row.integrationRow.alert) return row
    return {
      ...row,
      integrationRow: {
        ...row.integrationRow,
        alert: { tone: 'yellow', text: slotWaitText(node.request, node.priority ?? 'normal') },
      },
    }
  })
}

/** Each row's slot state from the capacity projection. Returns copies;
 * cached projected rows stay intact. */
function decorateSlots(
  rows: readonly DashboardBuild[],
  capacity: DispatchCapacity | undefined,
): DashboardBuild[] {
  const slots = capacity?.slots
  if (!slots) return [...rows]
  return rows.map((row) => {
    const slot = slots[row.slug]
    return slot ? { ...row, slot } : row
  })
}

export function buildDashboardFromProjected(
  projectedBuilds: readonly DashboardBuild[],
  header: DashboardHeader,
  repositoryEvents: RepositoryEvent[] | RepositoryReadFacts = [],
  // Filtered frontend feeds omit operational facts; use the durable reduced read there.
  upgrades?: DispatchUpgradeState,
): DashboardModel {
  const { header: repository, draining } = projectRepositoryHeader(
    header,
    repositoryEvents,
    upgrades,
  )
  const builds = decorateSlots(
    decorateSlotWaits(
      enrichIntegrationRows(projectedBuilds.map((row) => enrichDrainingRow(row, draining))),
      header.capacityProjection,
    ),
    header.capacityProjection,
  ).sort((a, b) => a.slug.localeCompare(b.slug))
  // Member order matches the terminal model's historical literal.
  return {
    repo: repository.repo,
    ...(repository.rollback ? { rollback: repository.rollback } : {}),
    ...(repository.handoffs ? { handoffs: repository.handoffs } : {}),
    ...(repository.triage !== undefined ? { triage: repository.triage } : {}),
    queued: repository.queued,
    active: {
      current: header.capacityProjection?.occupied ?? header.activeCount,
      limit: header.capacityProjection?.configured ?? header.capacity,
    },
    ...(header.capacityProjection ? { capacity: header.capacityProjection } : {}),
    drained: repository.drained,
    repositoryPaused: repository.repositoryPaused,
    defaultAutoMerge: repository.defaultAutoMerge,
    harvestPaused: repository.harvestPaused,
    ...(header.selection !== undefined ? { selection: header.selection } : {}),
    ...(repository.standby !== undefined ? { standby: repository.standby } : {}),
    ...(repository.availableUpgrade !== undefined
      ? { availableUpgrade: repository.availableUpgrade }
      : {}),
    ...(repository.warningLines !== undefined ? { warningLines: repository.warningLines } : {}),
    ...(header.resumeInput !== undefined ? { resumeInput: header.resumeInput } : {}),
    builds,
    ...(repository.harvest !== undefined ? { harvest: repository.harvest } : {}),
  }
}

/** Existing entry-based convenience for uncached callers and projection tests. */
export function buildDashboard(
  entries: { record: BuildRecord; state: BuildState; events: AbEvent[] }[],
  config: Config,
  header: DashboardFrameHeader,
  repositoryEvents: RepositoryEvent[] | RepositoryReadFacts = [],
): DashboardModel {
  const builds = entries
    .map(({ record, state, events }) => projectBuild(record, state, config, events))
    .filter((build): build is DashboardBuild => build !== null)
  const capacityProjection = dispatchCapacity(
    entries.map(({ record, state, events }) => ({
      record,
      state,
      workspace: openBuildWorkspace(events) !== null,
      provisioning: provisionMarkerReducer.reduce(events) !== undefined,
      restackDue: landingRestackDue(state, indexLog(events)),
    })),
    config.capacity,
    new Date(),
    {
      ...(Array.isArray(repositoryEvents)
        ? {}
        : {
            claims: claimDemand(repositoryEvents),
            startRequests: startClaimDemand(repositoryEvents),
          }),
      openPrs: {
        policy: config.policy,
        engaged:
          (Array.isArray(repositoryEvents)
            ? openPrBackpressureReducer.reduce(repositoryEvents)
            : repositoryEvents.openPrBackpressure) !== undefined,
      },
    },
  )
  const activeCount = capacityProjection.occupied
  return buildDashboardFromProjected(
    enrichIntegrationRows(
      builds,
      entries.map((e) => e.record),
    ),
    {
      ...header,
      capacityProjection,
      activeCount,
      capacity: config.capacity,
    },
    repositoryEvents,
  )
}

/** One vocabulary for CLI, terminal, web and operator reads. */
export function buildVocabulary(state: BuildState): {
  kind?: 'integration' | 'work'
  /** An integration build whose objective was accepted: an optimization node. */
  optimization?: true
  target?: string
  integration?:
    | 'reparenting'
    | 'opening'
    | 'empty'
    | 'collecting'
    | 'verifying'
    | 'verification failed'
    | 'awaiting consent'
    | 'ready to merge'
    | 'human merge'
    | 'fenced merge'
    | 'unfenced merge'
    | 'unverified merge'
} {
  return {
    kind: state.kind === 'node' ? treeVocabulary.integrationKind : treeVocabulary.work,
    ...(state.kind === 'node' && state.optimization !== undefined
      ? { optimization: true as const }
      : {}),
    ...(state.target?.ticket.id || state.baseBranch
      ? { target: state.target?.ticket.id ?? state.baseBranch }
      : {}),
    ...(state.kind === 'node'
      ? {
          integration:
            state.integration?.audit &&
            state.integration.audit.verifiedTree !== state.integration.audit.landedTree
              ? 'unverified merge'
              : state.integration?.landing?.provenance === 'human'
                ? 'human merge'
                : state.integration?.landing
                  ? state.integration.landing.fenced
                    ? 'fenced merge'
                    : 'unfenced merge'
                  : state.nodeRestack?.parentRequest || state.nodeRestack?.parentChange
                    ? 'reparenting'
                    : integrationFailed(state)
                      ? 'verification failed'
                      : integrationCurrent(state) && integrationComplete(state)
                        ? !integrationCycleVerified(state)
                          ? 'verifying'
                          : landingAuthorized(state.landing)
                            ? treeVocabulary.readyToLand
                            : `awaiting ${treeVocabulary.consent}`
                        : !state.nodeOpened
                          ? 'opening'
                          : !state.pr && (state.nodeComparison?.ahead ?? 0) === 0
                            ? 'empty'
                            : 'collecting',
        }
      : {}),
  }
}

/** The merge step's reason while a hold stands, quoting the hold's reason. */
function heldMergeReason(slug: string, reason: string | undefined): string {
  const release = `use ab merge ${slug} when ready to release the hold`
  return reason === undefined ? `Merge held — ${release}` : `Merge held — ${reason}; ${release}`
}
