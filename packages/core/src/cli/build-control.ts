import { optimizationAttempt, optimizationCompletionBlocker } from '../kernel/optimization'
import { integrationFailed } from '../kernel/integration-state'
import {
  candidateHeadMatches,
  currentCandidateHead,
  landRefusalReason,
} from '../kernel/landing-readiness'
import { observeIntegration } from '../kernel/integration-completeness'
import type { BuildPriority, TicketSource } from '../ports/types'
import { buildPrioritySchema, prioritySetPayload } from '../ports/tickets/priority'
import { readBuildFacts } from '../store/reduced-reads'
/**
 * Durable operator controls for one build.
 *
 * The dashboard and the sessionless CLI both call this module: it owns the
 * event-reduced active-build checks, human attribution, and event ordering so
 * the two surfaces cannot drift. Controls only append requests/answers; the
 * normal runner and dispatcher consume them.
 */
import type { AbEvent } from '../events/catalog'
import {
  CONTROL_REASON_LIMIT,
  REOPEN_FEEDBACK_LIMIT,
  type AbortDestination,
  type PinnedAsset,
} from '../events/payloads'
import { humanActor, KERNEL, type Via } from '../events/envelope'
import { discardInFlight, type BuildState, type OpenEscalation } from '../kernel/reducer'
import type { ArtifactRef, BuildOutcome, BuildStatus, TicketRef } from '../ontology'
import type { Exec } from '../ports/workspace/git-worktree'
import { specConformance } from '../spec-standard'
import { objectiveBlocks, OBJECTIVE_INFO_STRING, parseObjective } from '../objective'
import { samplePinnedAssets } from '../store/ticket-assets'
import type { BuildRecord, BuildStore } from '../store/types'
import { reopenPublicationRefusal, reopenRefusal, reopenSpecPending } from '../kernel/reopen'
import { withSessionlessStore, type StoreOpener } from './store-opening'

/** Matches the hand-back report's reason bound. */
export const ABORT_REASON_LIMIT = CONTROL_REASON_LIMIT
/** The hold fact's schema bound. */
export const HOLD_REASON_LIMIT = CONTROL_REASON_LIMIT

const ACTIVE_STATUSES: readonly BuildStatus[] = ['running', 'collecting', 'paused', 'blocked']

/** Retry carries no phase guidance, but the event schema still requires a
 * nonempty audit answer. The reducer/materializer route on `resolution`, so
 * this text is never presented to the next phase as guidance. */
export const BARE_RETRY_ANSWER = 'Operator requested a bare retry with no feedback'
export const DISMISSAL_ANSWER = 'Operator dismissed the cited findings with no feedback'
export const SPEC_REVISION_ANSWER = 'Operator replaced the spec; the build restarts from plan'
export const ACCEPT_TARGET_ANSWER =
  "Operator accepted the rewritten target; the build's own commits restack onto it"
/** A bare answer on a done build closes its open escalations; nothing resumes. */
export const DONE_ACKNOWLEDGEMENT_ANSWER =
  'Operator acknowledged the escalation on a completed build'

/** Both forms are lazy: completing an earlier authorization must not open the
 * replacement source supplied to the retrying invocation. */
export type SpecBodySource =
  | { kind: 'supplied'; origin: string; read: () => Promise<string> }
  | { kind: 'ticket' }

export type AnswerResolutionRequest =
  | { kind: 'dismiss-finding' }
  | { kind: 'revise-spec'; body: SpecBodySource }
  /** Answers only a leaf's `policy/target-rewritten` escalation. */
  | { kind: 'accept-target' }

export type BuildControlAction =
  | {
      kind: 'hold'
      /** Recorded on the hold and shown wherever the hold is. */
      reason?: string
    }
  | { kind: 'land'; head?: string }
  /** Slot-admission priority for an active build; never changes the ticket. */
  | { kind: 'priority'; priority: BuildPriority }
  | { kind: 'pause' }
  | { kind: 'resume' }
  | {
      kind: 'abort'
      /** Where cleanup hands the ticket back; omitted means triage. */
      to?: AbortDestination
      /** Recorded on the request and quoted in the hand-back comment. */
      reason?: string
    }
  | { kind: 'discard' }
  | {
      kind: 'reopen'
      /** Operator feedback for the re-run; required without a spec. */
      feedback?: string
      /** A replacement spec, which restarts the leaf from plan. */
      reviseSpec?: SpecBodySource
    }
  | { kind: 'auto-merge-on' }
  | { kind: 'auto-merge-off' }
  | { kind: 'dashboard-pause' }
  | { kind: 'dashboard-resume' }
  | { kind: 'toggle-auto-merge' }
  | {
      kind: 'answer'
      text?: string
      /** Omitted preserves the historical nonblank-guidance/blank-retry rule. */
      resolve?: AnswerResolutionRequest
      /** Absolute cap for the review loop named by an open round-limit escalation. */
      reviewRoundCeiling?: number
      /** Dashboard prompts answer only blockers captured when the field
       * opened. Omitted by the CLI, which answers every currently open one. */
      escalationIds?: readonly string[]
    }

export type BuildControlCommand =
  | 'hold'
  | 'land'
  | 'priority'
  | 'pause'
  | 'resume'
  | 'abort'
  | 'discard'
  | 'auto-merge-on'
  | 'auto-merge-off'

export type BuildControlResult =
  | {
      kind: 'command'
      slug: string
      command: BuildControlCommand
      event: AbEvent
    }
  | {
      kind: 'answer-required'
      slug: string
      escalationIds: string[]
    }
  | {
      kind: 'answered'
      slug: string
      count: number
      resolution: 'guidance' | 'retry' | 'dismiss-finding' | 'revise-spec' | 'accept-target'
      resumed: boolean
      nodeRevision?: boolean
      specRev?: number
      authorizedEarlier?: boolean
      remainingOpen?: number
      reviewRoundCeiling?: { loop: 'plan' | 'code'; value: number }
      /** A durable post-append fact says this build cannot restart. */
      terminalSignal?: TerminalSignal
      /** The build is done: the answer only closed its open escalations. */
      acknowledged?: true
    }
  | {
      kind: 'reopened'
      slug: string
      /** Where the leaf re-enters: implement for feedback, plan for a spec. */
      route: 'implement' | 'plan'
      /** The event this call appended last; absent when another caller
       * published the recorded reopen's spec first. */
      event?: AbEvent
      specRev?: number
      /** This call completed a reopen recorded earlier and did not use its
       * own arguments. */
      completedEarlier?: true
    }

export type TerminalSignal =
  | { kind: 'terminal-status'; status: 'done' | 'aborted'; outcome?: BuildOutcome }
  | { kind: 'abort-requested' }
  | { kind: 'pr-ended'; state: 'merged' | 'closed' }

export type BuildControlErrorCode =
  | 'not-found'
  | 'wrong-repository'
  | 'inactive'
  | 'no-open-escalations'
  | 'own-session'
  | 'spec-nonconforming'
  | 'no-cited-findings'
  | 'ticket-unavailable'
  | 'missing-authorization'
  | 'no-longer-active'
  | 'abort-pending'
  | 'discard-pending'
  | 'review-round-ceiling-unavailable'
  | 'incompatible-answer-options'
  | 'merge-not-ready'
  | 'node-incomplete'
  | 'head-mismatch'
  | 'invalid-argument'
  | 'not-reopenable'

/** Normalize an operator-given consent head (`ab merge --head`, the operator
 * `head` field): trimmed and lowercased. Undefined when blank or containing
 * whitespace, which every caller reports as a usage or validation error. */
export function parseConsentHead(raw: string): string | undefined {
  const head = raw.trim().toLowerCase()
  return /^\S+$/.test(head) ? head : undefined
}

/** Typed codes let the dashboard turn stale selections/prompts into warnings
 * while the CLI can surface the same underlying conflict as a command error. */
export class BuildControlError extends Error {
  readonly code: BuildControlErrorCode

  constructor(code: BuildControlErrorCode, message: string) {
    super(message)
    this.name = 'BuildControlError'
    this.code = code
  }
}

/** Preserve the dashboard's attribution rule for both operator surfaces. */
export function buildControlUser(env: Record<string, string | undefined>): string {
  for (const name of ['USER', 'USERNAME']) {
    const value = env[name]?.trim()
    if (value !== undefined && value !== '') return value
  }
  return 'dashboard'
}

function activeState(slug: string, state: BuildState): void {
  if (ACTIVE_STATUSES.includes(state.status)) return
  throw new BuildControlError(
    'inactive',
    `build "${slug}" is not active (status: ${state.status}); ` +
      'build controls require running, paused, or blocked',
  )
}

async function appendCommand(
  store: BuildStore,
  slug: string,
  user: string,
  command: BuildControlCommand,
  via?: Via,
): Promise<BuildControlResult> {
  const actor = humanActor(user, via)
  let event: AbEvent
  switch (command) {
    case 'hold':
    case 'land':
      throw new Error('Merge commands require compare-and-append authorization')
    case 'pause':
      event = await store.append(slug, {
        actor,
        type: 'build.pause-requested',
        payload: {},
      })
      break
    case 'resume':
      event = await store.append(slug, {
        actor,
        type: 'build.resume-requested',
        payload: {},
      })
      break
    case 'abort':
    case 'priority':
      throw new Error(`${command} commands require compare-and-append authorization`)
    case 'discard':
      event = await store.append(slug, {
        actor,
        type: 'build.discard-requested',
        payload: {},
      })
      break
    case 'auto-merge-on':
      event = await store.append(slug, {
        actor,
        type: 'build.auto-merge-requested',
        payload: {},
      })
      break
    case 'auto-merge-off':
      event = await store.append(slug, {
        actor,
        type: 'build.auto-merge-cancelled',
        payload: {},
      })
      break
  }
  return { kind: 'command', slug, command, event }
}

function rejectCancelledAnswer(state: BuildState, captured?: Set<string>): void {
  if (
    state.verifyStage.superseded.some((item) =>
      captured ? captured.has(item.escalation.id) : state.openEscalations.length === 0,
    )
  )
    throw new BuildControlError(
      'no-open-escalations',
      'Cannot answer a stale escalation: its verifier occurrence was cancelled by fail-fast',
    )
}

function isTargetRewrite(item: OpenEscalation): boolean {
  return item.source === 'policy' && item.policyCause === 'target-rewritten'
}

/** The selected open escalations guidance, retry, dismiss and revise-spec
 * answers resolve. A target-rewritten escalation is answered only by
 * `--accept-target` or an abort. */
function selectedOpen(state: BuildState, captured?: Set<string>): OpenEscalation[] {
  return selectedAll(state, captured).filter((item) => !isTargetRewrite(item))
}

function selectedAll(state: BuildState, captured?: Set<string>): OpenEscalation[] {
  return captured === undefined
    ? state.openEscalations
    : state.openEscalations.filter((item) => captured.has(item.id))
}

/** Refuse an ordinary answer when only target-rewritten escalations block. */
function rejectTargetRewriteOnly(slug: string, state: BuildState, captured?: Set<string>): void {
  const selected = selectedAll(state, captured)
  if (selected.length > 0 && selected.every(isTargetRewrite))
    throw new BuildControlError(
      'no-open-escalations',
      `build "${slug}" is blocked only by a target-rewritten escalation; answer it with ` +
        `ab answer ${slug} --accept-target to restack the build onto its current target, ` +
        `or ab abort ${slug}`,
    )
}

function reviewRoundLimitEscalation(
  slug: string,
  open: OpenEscalation[],
): OpenEscalation & { phase: 'plan-review' | 'code-review' } {
  const eligible = open.filter(
    (item): item is OpenEscalation & { phase: 'plan-review' | 'code-review' } =>
      item.source === 'policy' &&
      item.policyCause === 'review-round-limit' &&
      (item.phase === 'plan-review' || item.phase === 'code-review'),
  )
  if (eligible.length !== 1) {
    throw new BuildControlError(
      'review-round-ceiling-unavailable',
      `cannot set a review round ceiling for build "${slug}": ` +
        'exactly one open review-round-limit escalation is required; nothing was recorded',
    )
  }
  return eligible[0]!
}

function hasPendingAbort(state: BuildState): boolean {
  return state.pendingCommands.some((command) => command.command === 'abort')
}

function discardPending(slug: string): BuildControlError {
  return new BuildControlError(
    'discard-pending',
    `build "${slug}" has an outstanding discard request; auto-merge consent was not recorded. ` +
      'The discard settles only when the build terminalizes — nothing was appended. ' +
      'If the discard raced with runner attachment and you still want the change, ' +
      'merge the PR manually.',
  )
}

/** Record or withdraw per-build auto-merge consent — the write path for
 * `auto-merge-on`, `auto-merge-off`, and `toggle-auto-merge`.
 *
 * Ruling (AUT-445): recording consent on a build with an outstanding discard
 * request is rejected — the fan-out's discard exclusion
 * (`autoMergeDefaultEligible`'s discard clause, AUT-418) applied to explicit
 * consent. Both controls call the same `discardInFlight` predicate from
 * kernel/reducer.ts, so they cannot diverge silently. Withdrawing consent (OFF)
 * is deliberately still allowed: `checkPr` honors revocation before anything
 * else, so an OFF strictly shrinks the merge set, and it is the only way to
 * withdraw consent recorded before the discard (a fan-out or claim-time seed) —
 * refusing it would leave that discard-contradicting consent driving the merge
 * anyway. The fan-out is direction-blind because it is a queue cleaner that
 * withdraws nothing that survives the settlement; this guard is directional on
 * purpose, and the divergence is stated here rather than left accidental.
 *
 * The guard runs inside a compare-and-append loop (the `appendIfCurrent` idiom
 * the fan-out's dispatcher loop and `bulkControlRepository` already use), so a
 * discard request that lands between the guard's read and this append cannot
 * slip past it: the CAS misses, the loop re-reduces the log, and the guard
 * fires on the fresh state. The toggle's direction is re-resolved from the
 * re-read state each attempt. `activeState` runs before the guard on every
 * attempt: a queued build (where the discard normally sits) still reports the
 * existing `inactive` error. */

function abortPending(slug: string): BuildControlError {
  return new BuildControlError(
    'abort-pending',
    `build "${slug}" is aborting; nothing was recorded. Abort is not revocable — ` +
      'after cleanup hands the ticket back, dispatch it as a fresh build',
  )
}

export function terminalSignal(state: BuildState): TerminalSignal | undefined {
  if (state.status === 'done' || state.status === 'aborted') {
    return {
      kind: 'terminal-status',
      status: state.status,
      ...(state.outcome !== undefined ? { outcome: state.outcome } : {}),
    }
  }
  if (hasPendingAbort(state)) return { kind: 'abort-requested' }
  if (state.prState === 'merged' || state.prState === 'closed') {
    return { kind: 'pr-ended', state: state.prState }
  }
  return undefined
}

export type ReviseDecision =
  | { kind: 'refuse'; code: BuildControlErrorCode; message: string }
  | {
      kind: 'complete'
      artifact: ArtifactRef
      /** The assets sampled with the authorization; absent for a supplied body
       * and for authorizations recorded before assets were pinned. */
      assets?: PinnedAsset[]
      open: OpenEscalation[]
      escalationSeq: number
    }
  | { kind: 'fresh'; open: OpenEscalation[]; escalationSeq: number }

/** Pure restart decision, run once before body preparation and once against a
 * fresh reduction immediately before publication. */
export function decideRevise(
  slug: string,
  state: BuildState,
  captured?: Set<string>,
): ReviseDecision {
  const open = selectedOpen(state, captured)
  const pending = state.answeredEscalations.filter(
    (item) => item.resolution === 'revise-spec' && item.answeredSeq > state.restartSince,
  )
  const authorized = pending[0]

  if (hasPendingAbort(state)) {
    return { kind: 'refuse', code: 'abort-pending', message: abortPending(slug).message }
  }
  if (authorized !== undefined) {
    if (authorized.artifact === undefined) {
      return {
        kind: 'refuse',
        code: 'missing-authorization',
        message:
          `build "${slug}" has a pending spec revision from escalation ` +
          `"${authorized.id}", but its recorded answer names no replacement body. ` +
          'Autobuild will not infer authorization from the newest deposited spec: the spec is ' +
          'the contract for every downstream approval. The build remains parked; use ' +
          `ab abort ${slug} and dispatch the ticket fresh to exit this state.`,
      }
    }
    const escalationSeq = Math.max(...[...open, ...pending].map((item) => item.seq))
    return {
      kind: 'complete',
      artifact: authorized.artifact,
      ...(authorized.assets !== undefined ? { assets: authorized.assets } : {}),
      open,
      escalationSeq,
    }
  }
  if (open.length === 0) {
    const paused =
      state.status === 'paused'
        ? ` If a spec revision was already recorded, the build remains paused; run ab resume ${slug}.`
        : ''
    return {
      kind: 'refuse',
      code: 'no-open-escalations',
      message:
        `build "${slug}" has no open escalation for a spec revision (status: ${state.status}). ` +
        'The spec is the build contract and changes only through an escalation raised by a phase; ' +
        `the phase must use ab escalate first.${paused}`,
    }
  }
  return {
    kind: 'fresh',
    open,
    escalationSeq: Math.max(...open.map((item) => item.seq)),
  }
}

function assertNodeRevisionEligible(slug: string, state: BuildState): void {
  const restack = state.nodeRestack
  if (
    state.kind !== 'node' ||
    !state.nodeOpened ||
    (state.status !== 'collecting' && !(state.status === 'blocked' && integrationFailed(state))) ||
    terminalSignal(state) ||
    state.pendingCommands.length ||
    state.openEscalations.length ||
    state.currentPhase ||
    state.sessions.open.length ||
    state.sessions.suspended.length ||
    restack?.active ||
    restack?.parentRequest ||
    restack?.parentChange ||
    Object.keys(restack?.requests ?? {}).length ||
    state.integration?.intent ||
    state.landing?.nativeEnablePending ||
    state.landing?.native?.enabled ||
    state.landing?.forgeMerge ||
    state.landing?.command?.kind === 'land'
  ) {
    throw new BuildControlError(
      'inactive',
      `build "${slug}" cannot revise its node spec while work or controls are active; wait for idle collection or failed verification and retry`,
    )
  }
}

function throwRefusal(decision: Extract<ReviseDecision, { kind: 'refuse' }>): never {
  throw new BuildControlError(decision.code, decision.message)
}

function assertStillActive(slug: string, state: BuildState): void {
  if (ACTIVE_STATUSES.includes(state.status)) return
  throw new BuildControlError(
    'no-longer-active',
    `build "${slug}" became ${state.status}${
      state.outcome !== undefined ? ` (${state.outcome})` : ''
    } while the answer was being prepared; nothing was appended. ` +
      'Any deposited replacement revision is inert because no spec event cites it.',
  )
}

function knownFindingIds(state: BuildState): Set<string> {
  return new Set(
    [...state.reviewFindings.planReview.flat(), ...state.reviewFindings.codeReview.flat()].map(
      (finding) => finding.id,
    ),
  )
}

function dismissPartition(
  state: BuildState,
  captured?: Set<string>,
): {
  eligible: OpenEscalation[]
  ineligible: OpenEscalation[]
} {
  const known = knownFindingIds(state)
  const open = selectedOpen(state, captured)
  return {
    eligible: open.filter((item) => (item.refs ?? []).some((ref) => known.has(ref))),
    ineligible: open.filter((item) => !(item.refs ?? []).some((ref) => known.has(ref))),
  }
}

function noCitedFindings(slug: string, open: OpenEscalation[]): BuildControlError {
  const refs = [...new Set(open.flatMap((item) => item.refs ?? []))]
  const detail =
    refs.length === 0
      ? 'the selected escalation(s) cite no references'
      : `their references are not review finding ids: ${refs.join(', ')}`
  return new BuildControlError(
    'no-cited-findings',
    `cannot dismiss findings for build "${slug}": ${detail}. ` +
      `Use ab answer ${slug} <text> for guidance, or ab answer ${slug} for a bare retry.`,
  )
}

export interface ControlBuildOpts {
  store: BuildStore
  /** Canonical main-repository identity stored on BuildRecord.repo. */
  repo: string
  slug: string
  /** Explicit identity for non-CLI callers. CLI adapters may supply env. */
  user?: string
  env?: Record<string, string | undefined>
  /** Delegated-write attribution marker threaded onto every event actor. */
  via?: Via
  action: BuildControlAction
  ticketSource?: () => Promise<TicketSource>
  /** The configured rejected role's state, read when a node's completeness is
   * established; a rejected child does not hold the node open. */
  rejectedState?: () => Promise<string | undefined>
  /** Injected only for --revise-spec-from-ticket. */
  prepareTicketAssets?: (ref: TicketRef, store: BuildStore, repo: string) => Promise<PinnedAsset[]>
  readTicketBody?: (ref: TicketRef, store: BuildStore, repo: string) => Promise<string>
}

/** Apply one control against a freshly reduced build log. */
export async function controlBuild(opts: ControlBuildOpts): Promise<BuildControlResult> {
  const record = await opts.store.getBuild(opts.slug)
  if (record === null) {
    throw new BuildControlError(
      'not-found',
      `no build "${opts.slug}" in this store; run 'ab builds --all' to list builds`,
    )
  }
  if (record.repo !== opts.repo) {
    throw new BuildControlError(
      'wrong-repository',
      `build "${opts.slug}" belongs to repository "${record.repo}", ` + `not "${opts.repo}"`,
    )
  }

  const events = (await readBuildFacts(opts.store, opts.slug)).value
  const state = events.state
  const user = opts.user?.trim() || buildControlUser(opts.env ?? {})

  if (opts.action.kind === 'discard') {
    if (state.status !== 'queued') {
      throw new BuildControlError(
        'inactive',
        `build "${opts.slug}" cannot be discarded (status: ${state.status}); discard requires queued`,
      )
    }
    const existing = events.latestDiscard
    if (existing !== undefined) {
      return { kind: 'command', slug: opts.slug, command: 'discard', event: existing }
    }
    return appendCommand(opts.store, opts.slug, user, 'discard', opts.via)
  }

  if (opts.action.kind === 'abort') {
    const reason = opts.action.reason?.trim()
    if (opts.action.reason !== undefined && (!reason || reason.length > ABORT_REASON_LIMIT))
      throw new BuildControlError(
        'invalid-argument',
        `abort reason must be 1–${ABORT_REASON_LIMIT} characters after trimming; nothing was recorded`,
      )
    const to = opts.action.to
    if (state.status !== 'queued') activeState(opts.slug, state)
    const existing = events.latestAbort
    if (existing !== undefined) {
      // An identical repeat is the same request; a different destination or
      // reason would be silently ignored by cleanup, so it is refused.
      const recordedTo = existing.payload.to ?? 'triage'
      const recordedReason = existing.payload.reason?.trim() || undefined
      if (recordedTo !== (to ?? 'triage') || recordedReason !== reason)
        throw new BuildControlError(
          'abort-pending',
          `build "${opts.slug}" already has an abort request returning its ticket to ` +
            `${recordedTo}${recordedReason ? ` (reason: ${recordedReason})` : ''}; nothing was recorded. ` +
            'An abort request is not revocable or editable.',
        )
      return { kind: 'command', slug: opts.slug, command: 'abort', event: existing }
    }
    const event = await opts.store.appendIfCurrent(opts.slug, state.lastSeq, {
      actor: humanActor(user, opts.via),
      type: 'build.abort-requested',
      payload: {
        ...(to !== undefined ? { to } : {}),
        ...(reason !== undefined ? { reason } : {}),
      },
    })
    if (event === null) return controlBuild(opts)
    return { kind: 'command', slug: opts.slug, command: 'abort', event }
  }

  if (opts.action.kind === 'reopen') return reopenBuild(opts, record, user, opts.action)
  if (opts.action.kind === 'priority') {
    const parsed = buildPrioritySchema.safeParse(opts.action.priority)
    if (!parsed.success)
      throw new BuildControlError(
        'invalid-argument',
        `priority must be urgent, high, normal or low, got "${String(opts.action.priority)}"; nothing was recorded`,
      )
    activeState(opts.slug, state)
    const event = await opts.store.appendIfCurrent(opts.slug, state.lastSeq, {
      actor: humanActor(user, opts.via),
      type: 'build.priority-set',
      payload: prioritySetPayload(parsed.data),
    })
    if (event === null) return controlBuild(opts)
    return { kind: 'command', slug: opts.slug, command: 'priority', event }
  }

  const holdReason = opts.action.kind === 'hold' ? opts.action.reason?.trim() : undefined
  if (
    opts.action.kind === 'hold' &&
    opts.action.reason !== undefined &&
    (!holdReason || holdReason.length > HOLD_REASON_LIMIT)
  )
    throw new BuildControlError(
      'invalid-argument',
      `hold reason must be 1–${HOLD_REASON_LIMIT} characters after trimming; nothing was recorded`,
    )
  if (opts.action.kind === 'answer' && state.status === 'done')
    return acknowledgeDoneEscalations(opts, opts.action, state, user)
  activeState(opts.slug, state)
  switch (opts.action.kind) {
    case 'pause':
    case 'resume':
      return appendCommand(opts.store, opts.slug, user, opts.action.kind, opts.via)

    case 'hold':
    case 'land': {
      while (true) {
        const facts = (await readBuildFacts(opts.store, opts.slug)).value
        const current = facts.state
        activeState(opts.slug, current)
        if (opts.action.kind === 'land' && discardInFlight(current)) throw discardPending(opts.slug)
        if (opts.action.kind === 'land' && opts.action.head !== undefined) {
          const given = parseConsentHead(opts.action.head)
          if (given === undefined) throw new Error('Merge consent head must be a nonblank SHA')
          const live = currentCandidateHead(current)
          if (!candidateHeadMatches(given, live))
            throw new BuildControlError(
              'head-mismatch',
              `Merge consent was not recorded: head ${given} is not the current candidate head of build "${opts.slug}"; the current head is ${live ?? 'not yet recorded'}. Review that head and retry.`,
            )
        }
        const decision = current.landing?.decision
        if (opts.action.kind === 'land') {
          // Stopping an optimization node is not consent, and consent before
          // the stop names what is missing.
          const blocker =
            current.kind === 'node' ? optimizationCompletionBlocker(current) : undefined
          if (blocker !== undefined)
            throw new BuildControlError(
              'node-incomplete',
              `Node is incomplete (${blocker}); ${
                current.optimization?.stopped === undefined
                  ? `stop it with ab objective ${opts.slug} --stop, then run ab merge once it is ready`
                  : 'run ab merge once its attempts settle and it is ready'
              }`,
            )
          const reason = landRefusalReason(current, facts.log.restack)
          if (reason !== undefined)
            throw new BuildControlError(
              'merge-not-ready',
              `Merge is not ready: ${reason}; refresh the build's status and run ab merge once it is ready`,
            )
          if (current.kind === 'node') {
            if (!opts.ticketSource)
              throw new Error('Cannot establish node completeness: ticket source unavailable')
            const source = await opts.ticketSource()
            const rejectedState = await opts.rejectedState?.()
            let failure: { error: unknown } | undefined
            const observed = await observeIntegration(opts.store, source, opts.slug, undefined, {
              ...(rejectedState === undefined ? {} : { rejectedState }),
              onFailure: (error) => {
                failure ??= { error }
              },
            })
            // An observation that could not run is a server fault, not a
            // build-state refusal, so it never becomes node-incomplete.
            if (failure !== undefined)
              throw failure.error instanceof Error
                ? failure.error
                : new Error(String(failure.error))
            if (
              observed.openChildren.length ||
              observed.diagnostics.length ||
              !observed.contributions.length
            )
              throw new BuildControlError(
                'node-incomplete',
                `Node is incomplete${
                  observed.openChildren.length
                    ? ` (open children: ${observed.openChildren.join(', ')})`
                    : ''
                }; wait for its children and verification before running ab merge`,
              )
          }
        }
        const actor = humanActor(user, opts.via)
        const event =
          opts.action.kind === 'hold'
            ? await opts.store.appendIfCurrent(opts.slug, current.lastSeq, {
                actor,
                type: 'build.hold-requested',
                payload: holdReason !== undefined ? { reason: holdReason } : {},
              })
            : await opts.store.appendIfCurrent(opts.slug, current.lastSeq, {
                actor,
                type: 'build.land-requested',
                payload: { decisionSeq: decision!.seq },
              })
        if (event) return { kind: 'command', slug: opts.slug, command: opts.action.kind, event }
      }
      throw new Error('Merge command was not recorded')
    }
    case 'auto-merge-on':
    case 'auto-merge-off':
    case 'toggle-auto-merge':
      throw new Error(
        'Auto-merge controls are retired; use ab hold or ab merge and [[merge]] policy',
      )

    case 'dashboard-pause': {
      const pendingPause = state.pendingCommands.some((command) => command.command === 'pause')
      if (state.status !== 'running') {
        throw new BuildControlError(
          'inactive',
          `build "${opts.slug}" cannot use dashboard pause (status: ${state.status}); ` +
            'dashboard pause requires running or a pending pause',
        )
      }
      // The reducer already makes an opposing command supersede an
      // unacknowledged request. Reuse that durable rule to cancel PAUSING.
      return appendCommand(opts.store, opts.slug, user, pendingPause ? 'resume' : 'pause', opts.via)
    }

    case 'dashboard-resume': {
      // A blocker takes precedence over pause state in the operator flow. The
      // prompt itself is process-local and writes nothing until submitted.
      if (state.openEscalations.length > 0) {
        return {
          kind: 'answer-required',
          slug: opts.slug,
          escalationIds: state.openEscalations.map((item) => item.id),
        }
      }
      const pendingResume = state.pendingCommands.some((command) => command.command === 'resume')
      if (state.status !== 'paused' || pendingResume) {
        throw new BuildControlError(
          'inactive',
          `build "${opts.slug}" cannot use dashboard resume (status: ${state.status}); ` +
            'dashboard resume requires paused with no pending resume',
        )
      }
      return appendCommand(opts.store, opts.slug, user, 'resume', opts.via)
    }

    case 'answer': {
      const captured =
        opts.action.escalationIds === undefined ? undefined : new Set(opts.action.escalationIds)
      // An unblocked node revision is an independent repair operation, not
      // an answer to a historical verifier question.
      if (captured || state.kind !== 'node' || opts.action.resolve?.kind !== 'revise-spec')
        rejectCancelledAnswer(state, captured)
      const guidance = (opts.action.text ?? '').trim()
      const actor = humanActor(user, opts.via)
      const requestedCeiling = opts.action.reviewRoundCeiling

      if (opts.action.resolve?.kind === 'accept-target') {
        if (requestedCeiling !== undefined)
          throw new BuildControlError(
            'incompatible-answer-options',
            'cannot combine a review round ceiling with --accept-target; nothing was recorded',
          )
        if (hasPendingAbort(state)) throw abortPending(opts.slug)
        const selected = selectedAll(state, captured).filter(isTargetRewrite)
        if (selected.length === 0)
          throw new BuildControlError(
            'no-open-escalations',
            `build "${opts.slug}" has no open target-rewritten escalation; --accept-target ` +
              'answers only that escalation',
          )
        const answer = guidance === '' ? ACCEPT_TARGET_ANSWER : guidance
        const alsoPaused = state.status === 'paused'
        let answeredCount = 0
        for (const escalation of selected) {
          for (;;) {
            const fresh = (await readBuildFacts(opts.store, opts.slug)).value.state
            assertStillActive(opts.slug, fresh)
            if (hasPendingAbort(fresh)) throw abortPending(opts.slug)
            if (!fresh.openEscalations.some((item) => item.id === escalation.id)) break
            if (
              await opts.store.appendIfCurrent(opts.slug, fresh.lastSeq, {
                actor,
                type: 'escalation.answered',
                payload: { id: escalation.id, answer, resolution: 'accept-target' },
              })
            ) {
              answeredCount += 1
              break
            }
          }
        }
        if (alsoPaused)
          await opts.store.append(opts.slug, {
            actor,
            type: 'build.resume-requested',
            payload: {},
          })
        return {
          kind: 'answered',
          slug: opts.slug,
          count: answeredCount,
          resolution: 'accept-target',
          resumed: alsoPaused,
        }
      }
      if (state.kind !== 'node') rejectTargetRewriteOnly(opts.slug, state, captured)
      if (
        requestedCeiling !== undefined &&
        (!Number.isInteger(requestedCeiling) || requestedCeiling <= 0)
      ) {
        throw new BuildControlError(
          'review-round-ceiling-unavailable',
          'review round ceiling must be a positive integer; nothing was recorded',
        )
      }
      if (requestedCeiling !== undefined && opts.action.resolve?.kind === 'revise-spec') {
        throw new BuildControlError(
          'incompatible-answer-options',
          'cannot combine a review round ceiling with a spec revision: revision resets the loop round budget on its own; nothing was recorded',
        )
      }
      if (requestedCeiling !== undefined && opts.action.resolve?.kind === 'dismiss-finding') {
        throw new BuildControlError(
          'incompatible-answer-options',
          'cannot combine a review round ceiling with --dismiss; use guidance or a bare retry to answer the review-round-limit escalation; nothing was recorded',
        )
      }
      const ceilingEscalation =
        requestedCeiling === undefined
          ? undefined
          : reviewRoundLimitEscalation(opts.slug, selectedOpen(state, captured))

      if (opts.action.resolve?.kind === 'revise-spec') {
        const nodeRevision =
          state.kind === 'node' &&
          captured === undefined &&
          state.openEscalations.length === 0 &&
          !state.answeredEscalations.some(
            (item) => item.resolution === 'revise-spec' && item.answeredSeq > state.restartSince,
          )
        if (nodeRevision) assertNodeRevisionEligible(opts.slug, state)
        const initial = nodeRevision
          ? { kind: 'node' as const }
          : decideRevise(opts.slug, state, captured)
        if (initial.kind === 'refuse') throwRefusal(initial)

        let artifact: ArtifactRef
        // From-ticket revisions re-pin the ticket's assets; a supplied body
        // leaves the pinned set alone (`undefined`). Sampled once, with the
        // body, and persisted on the answers so a retry reuses it.
        let assets: PinnedAsset[] | undefined
        let authorizedEarlier = initial.kind === 'complete'
        if (initial.kind === 'complete') {
          // Completion rule: recorded authorization wins before the caller's
          // lazy body source is opened, regardless of remaining blockers.
          artifact = initial.artifact
          assets = initial.assets
        } else {
          const prepared = await prepareSpecBody(
            opts,
            record,
            state,
            opts.action.resolve.body,
            'nothing was recorded and the build remains blocked',
          )
          artifact = prepared.artifact
          assets = prepared.assets
        }

        if (nodeRevision) {
          const holder = `spec-revision-${crypto.randomUUID()}`
          if (!(await opts.store.claimNodeWriter(opts.slug, holder, 60_000))) {
            throw new BuildControlError('inactive', 'Node writer is busy; retry the spec revision')
          }
          let runnerLease = false
          try {
            // Fence attachment as well as branch writers while publishing.
            // Lease expiry is evaluated by the store's clock, never client time.
            runnerLease = await opts.store.claimLease(opts.slug, holder, 60_000)
            if (!runnerLease)
              throw new BuildControlError(
                'inactive',
                'Node runner is busy; retry the spec revision',
              )
            const fresh = (await readBuildFacts(opts.store, opts.slug)).value.state
            assertNodeRevisionEligible(opts.slug, fresh)
            // Do not adopt intervening work or an unrelated escalation as authority.
            if (fresh.lastSeq !== state.lastSeq) {
              throw new BuildControlError(
                'inactive',
                'Build changed while preparing the spec; retry. Deposited artifacts remain inert.',
              )
            }
            const published = await opts.store.appendIfCurrent(opts.slug, fresh.lastSeq, {
              actor: KERNEL,
              type: 'spec.revised',
              payload: {
                artifact,
                operator: { user, ...(opts.via ? { via: opts.via } : {}) },
                ...(assets !== undefined ? { assets } : {}),
              },
            })
            if (!published)
              throw new BuildControlError(
                'inactive',
                'Build changed while publishing the spec; retry. Deposited artifacts remain inert.',
              )
            return {
              kind: 'answered',
              slug: opts.slug,
              count: 0,
              resolution: 'revise-spec',
              resumed: false,
              nodeRevision: true,
              specRev: artifact.rev,
            }
          } finally {
            try {
              if (runnerLease) await opts.store.releaseLease(opts.slug, holder)
            } finally {
              await opts.store.releaseNodeWriter(opts.slug, holder)
            }
          }
        }

        // Re-read at the last durable moment. The PR janitor and abort
        // acknowledgement may still write while a blocked build is parked.
        const freshState = (await readBuildFacts(opts.store, opts.slug)).value.state
        assertStillActive(opts.slug, freshState)
        const decision = decideRevise(opts.slug, freshState, captured)
        if (decision.kind === 'refuse') throwRefusal(decision)
        if (decision.kind === 'complete') {
          artifact = decision.artifact
          assets = decision.assets
          authorizedEarlier = true
        }
        const answer =
          guidance === ''
            ? state.kind === 'node'
              ? 'Operator replaced the node spec; recollect and verify'
              : SPEC_REVISION_ANSWER
            : guidance
        const alsoPaused = freshState.status === 'paused'

        // Answers must precede spec.revised: the engine parks an answered
        // revise-spec escalation at awaiting-spec until this kernel fact lands.
        for (const escalation of decision.open) {
          await opts.store.append(opts.slug, {
            actor,
            type: 'escalation.answered',
            payload: {
              id: escalation.id,
              answer,
              resolution: 'revise-spec',
              artifact,
              ...(assets !== undefined ? { assets } : {}),
            },
          })
        }
        if (freshState.verifyStage.concurrent) {
          // Cancellation can supersede the verifier while body preparation or
          // answer writes are in flight. Revalidate effective authorization at
          // the atomic revision boundary, rather than trusting that old read.
          for (;;) {
            const current = (await readBuildFacts(opts.store, opts.slug)).value.state
            const authorization = decideRevise(opts.slug, current, captured)
            if (authorization.kind === 'refuse') throwRefusal(authorization)
            if (authorization.kind !== 'complete')
              throw new BuildControlError(
                'missing-authorization',
                'Spec revision authorization is no longer effective',
              )
            if (
              await opts.store.appendIfCurrent(opts.slug, current.lastSeq, {
                actor: KERNEL,
                type: 'spec.revised',
                payload: {
                  artifact: authorization.artifact,
                  escalation: authorization.escalationSeq,
                  ...(authorization.assets === undefined ? {} : { assets: authorization.assets }),
                },
              })
            )
              break
          }
        } else {
          await opts.store.append(opts.slug, {
            actor: KERNEL,
            type: 'spec.revised',
            payload: {
              artifact,
              escalation: decision.escalationSeq,
              ...(assets !== undefined ? { assets } : {}),
            },
          })
        }
        if (alsoPaused) {
          await opts.store.append(opts.slug, {
            actor,
            type: 'build.resume-requested',
            payload: {},
          })
        }
        const after = (await readBuildFacts(opts.store, opts.slug)).value.state
        const signal = terminalSignal(after)
        return {
          kind: 'answered',
          slug: opts.slug,
          count: decision.open.length,
          resolution: 'revise-spec',
          resumed: alsoPaused,
          ...(state.kind === 'node' ? { nodeRevision: true } : {}),
          ...(after.specRev !== undefined ? { specRev: after.specRev } : {}),
          ...(authorizedEarlier ? { authorizedEarlier: true } : {}),
          ...(signal !== undefined ? { terminalSignal: signal } : {}),
        }
      }

      if (opts.action.resolve?.kind === 'dismiss-finding') {
        if (hasPendingAbort(state)) throw abortPending(opts.slug)
        const initialOpen = selectedOpen(state, captured)
        if (initialOpen.length === 0) {
          throw new BuildControlError(
            'no-open-escalations',
            captured === undefined
              ? `build "${opts.slug}" has no open escalations to answer`
              : `build "${opts.slug}" is no longer blocked by the captured escalation(s)`,
          )
        }
        const initial = dismissPartition(state, captured)
        if (initial.eligible.length === 0) throw noCitedFindings(opts.slug, initialOpen)

        const freshState = (await readBuildFacts(opts.store, opts.slug)).value.state
        assertStillActive(opts.slug, freshState)
        if (hasPendingAbort(freshState)) throw abortPending(opts.slug)
        const freshOpen = selectedOpen(freshState, captured)
        if (freshOpen.length === 0) {
          throw new BuildControlError(
            'no-open-escalations',
            `build "${opts.slug}" has no open escalations to answer`,
          )
        }
        const partition = dismissPartition(freshState, captured)
        if (partition.eligible.length === 0) throw noCitedFindings(opts.slug, freshOpen)
        const answer = guidance === '' ? DISMISSAL_ANSWER : guidance
        for (const escalation of partition.eligible) {
          await opts.store.append(opts.slug, {
            actor,
            type: 'escalation.answered',
            payload: { id: escalation.id, answer, resolution: 'dismiss-finding' },
          })
        }
        const resumed = freshState.status === 'paused' && partition.ineligible.length === 0
        if (resumed) {
          await opts.store.append(opts.slug, {
            actor,
            type: 'build.resume-requested',
            payload: {},
          })
        }
        const after = (await readBuildFacts(opts.store, opts.slug)).value.state
        const signal = terminalSignal(after)
        return {
          kind: 'answered',
          slug: opts.slug,
          count: partition.eligible.length,
          resolution: 'dismiss-finding',
          resumed,
          remainingOpen: partition.ineligible.length,
          ...(signal !== undefined ? { terminalSignal: signal } : {}),
        }
      }

      const open = selectedOpen(state, captured)
      if (open.length === 0) {
        throw new BuildControlError(
          'no-open-escalations',
          captured === undefined
            ? `build "${opts.slug}" has no open escalations to answer`
            : `build "${opts.slug}" is no longer blocked by the captured escalation(s)`,
        )
      }
      const resolution = guidance === '' ? 'retry' : 'guidance'
      const answer = guidance === '' ? BARE_RETRY_ANSWER : guidance
      const alsoPaused = state.status === 'paused'
      // Appends are intentionally one-at-a-time. If an append fails midway, a
      // retry re-reduces the log and filters already answered ids out.
      let answeredCount = 0
      for (const escalation of open) {
        for (;;) {
          const fresh = (await readBuildFacts(opts.store, opts.slug)).value.state
          rejectCancelledAnswer(fresh, new Set([escalation.id]))
          if (!fresh.openEscalations.some((item) => item.id === escalation.id)) break
          if (
            await opts.store.appendIfCurrent(opts.slug, fresh.lastSeq, {
              actor,
              type: 'escalation.answered',
              payload: {
                id: escalation.id,
                answer,
                resolution,
                ...(ceilingEscalation?.id === escalation.id
                  ? { reviewRoundCeiling: requestedCeiling }
                  : {}),
              },
            })
          ) {
            answeredCount += 1
            break
          }
        }
      }
      if (alsoPaused) {
        await opts.store.append(opts.slug, {
          actor,
          type: 'build.resume-requested',
          payload: {},
        })
      }
      return {
        kind: 'answered',
        slug: opts.slug,
        count: answeredCount,
        resolution,
        resumed: alsoPaused,
        ...(ceilingEscalation !== undefined && requestedCeiling !== undefined
          ? {
              reviewRoundCeiling: {
                loop:
                  ceilingEscalation.phase === 'plan-review' ? ('plan' as const) : ('code' as const),
                value: requestedCeiling,
              },
            }
          : {}),
      }
    }
  }
}

/** An escalation raised after completion, such as a post-landing integration
 * audit, is closed by guidance or a bare answer. Nothing else is recorded: a
 * done build never resumes, so modes that change an active build are refused
 * before any write or spec read. */
async function acknowledgeDoneEscalations(
  opts: ControlBuildOpts,
  action: Extract<BuildControlAction, { kind: 'answer' }>,
  state: BuildState,
  user: string,
): Promise<BuildControlResult> {
  if (action.resolve !== undefined || action.reviewRoundCeiling !== undefined)
    throw new BuildControlError(
      'inactive',
      `build "${opts.slug}" is done; an answer can only acknowledge its open escalations ` +
        'with guidance text or a bare answer — --revise-spec, --revise-spec-from-ticket, ' +
        '--dismiss, --accept-target and --review-round-ceiling change an active build; ' +
        'nothing was recorded',
    )
  const captured = action.escalationIds === undefined ? undefined : new Set(action.escalationIds)
  const open = selectedAll(state, captured)
  if (open.length === 0) {
    if (captured === undefined) activeState(opts.slug, state)
    throw new BuildControlError(
      'no-open-escalations',
      `build "${opts.slug}" is no longer blocked by the captured escalation(s)`,
    )
  }
  const guidance = (action.text ?? '').trim()
  const resolution = guidance === '' ? 'retry' : 'guidance'
  const answer = guidance === '' ? DONE_ACKNOWLEDGEMENT_ANSWER : guidance
  const actor = humanActor(user, opts.via)
  let count = 0
  for (const escalation of open) {
    for (;;) {
      const fresh = (await readBuildFacts(opts.store, opts.slug)).value.state
      if (fresh.status !== 'done') activeState(opts.slug, fresh)
      if (!fresh.openEscalations.some((item) => item.id === escalation.id)) break
      if (
        await opts.store.appendIfCurrent(opts.slug, fresh.lastSeq, {
          actor,
          type: 'escalation.answered',
          payload: { id: escalation.id, answer, resolution },
        })
      ) {
        count += 1
        break
      }
    }
  }
  return {
    kind: 'answered',
    slug: opts.slug,
    count,
    resolution,
    resumed: false,
    acknowledged: true,
  }
}

/** Read, validate and deposit a replacement spec body: the supplied file or
 * the build's ticket, which also re-pins the ticket's assets. A supplied body
 * leaves the pinned set alone (`assets` absent). The deposit is inert until a
 * `spec.*` event cites it. `outcome` ends every refusal message. */
async function prepareSpecBody(
  opts: ControlBuildOpts,
  record: BuildRecord,
  state: BuildState,
  source: SpecBodySource,
  outcome: string,
): Promise<{ artifact: ArtifactRef; assets?: PinnedAsset[] }> {
  let body: string
  let assets: PinnedAsset[] | undefined
  if (source.kind === 'supplied') {
    body = await source.read()
  } else {
    if (record.ticket === undefined) {
      throw new BuildControlError(
        'ticket-unavailable',
        `build "${opts.slug}" has no recorded ticket to re-import`,
      )
    }
    if (opts.readTicketBody === undefined) {
      throw new BuildControlError(
        'ticket-unavailable',
        'ticket body reader is unavailable for --revise-spec-from-ticket',
      )
    }
    body = await opts.readTicketBody(record.ticket, opts.store, record.repo)
    if (record.ticket.source === 'hosted' && !opts.prepareTicketAssets) {
      throw new BuildControlError(
        'ticket-unavailable',
        'hosted ticket asset preparation is unavailable',
      )
    }
    assets = opts.prepareTicketAssets
      ? await opts.prepareTicketAssets(record.ticket, opts.store, record.repo)
      : await samplePinnedAssets(opts.store, record.repo, record.ticket.id)
  }
  const conformance = specConformance(body)
  if (!conformance.conforms) {
    throw new BuildControlError(
      'spec-nonconforming',
      `replacement spec from ${source.kind === 'supplied' ? source.origin : 'the build ticket'} ` +
        `does not conform: missing ${conformance.missing.join('; ')}; ${outcome}`,
    )
  }
  await assertObjectiveRevision(opts.store, opts.slug, state, body, outcome)
  // A deposit without a later human authorization is deliberately inert:
  // every consumer reads the revision anchored by a spec.* event.
  const deposited = await opts.store.putArtifact(opts.slug, {
    kind: 'spec',
    content: body,
    ...(record.ticket !== undefined
      ? { metadata: { ticket: record.ticket.id, source: record.ticket.source } }
      : {}),
  })
  return {
    artifact: { kind: 'spec', rev: deposited.revision },
    ...(assets !== undefined ? { assets } : {}),
  }
}

/** Whether this leaf is an optimization attempt, whose node's landing gate
 * owns its lifecycle. One served read of the target node, only for a leaf
 * with a target. */
async function optimizationAttemptBuild(
  store: BuildStore,
  record: BuildRecord,
  state: BuildState,
): Promise<boolean> {
  if (state.attemptMeasurement !== undefined) return true
  if (state.kind === 'node' || state.target === undefined || record.ticket === undefined)
    return false
  const node = (await readBuildFacts(store, state.target.build)).value.state
  return optimizationAttempt(node.optimization, record.ticket) !== undefined
}

/** `ab reopen` (SPEC §15.7): send a settled, unmerged leaf back into
 * execution with operator feedback, a replacement spec, or both. One
 * compare-and-append records `build.reopened`; a spec is then published as
 * the kernel's `spec.revised` by `publishReopenSpec`. */
async function reopenBuild(
  opts: ControlBuildOpts,
  record: BuildRecord,
  user: string,
  action: Extract<BuildControlAction, { kind: 'reopen' }>,
): Promise<BuildControlResult> {
  const feedback = action.feedback?.trim()
  if (action.feedback !== undefined && (!feedback || feedback.length > REOPEN_FEEDBACK_LIMIT))
    throw new BuildControlError(
      'invalid-argument',
      `reopen feedback must be 1–${REOPEN_FEEDBACK_LIMIT} characters after trimming; nothing was recorded`,
    )
  if (feedback === undefined && action.reviseSpec === undefined)
    throw new BuildControlError(
      'invalid-argument',
      'a reopen needs feedback, a replacement spec, or both; nothing was recorded',
    )

  const initial = (await readBuildFacts(opts.store, opts.slug)).value
  // Crash recovery: an earlier reopen was recorded but its spec was not
  // published. Complete that one; the arguments supplied now are not used.
  if (reopenSpecPending(initial.state)) return publishReopenSpec(opts, true)
  const attempt = await optimizationAttemptBuild(opts.store, record, initial.state)
  const guard = (facts: typeof initial): void => {
    const refusal = reopenRefusal(opts.slug, facts.state, {
      attempt,
      restackActive: facts.log.restack.active !== undefined,
    })
    if (refusal) throw new BuildControlError(refusal.code, refusal.message)
  }
  guard(initial)
  const spec =
    action.reviseSpec === undefined
      ? undefined
      : await prepareSpecBody(
          opts,
          record,
          initial.state,
          action.reviseSpec,
          'nothing was recorded',
        )

  for (;;) {
    const current = (await readBuildFacts(opts.store, opts.slug)).value
    if (reopenSpecPending(current.state)) return publishReopenSpec(opts, true)
    guard(current)
    const event = await opts.store.appendIfCurrent(opts.slug, current.state.lastSeq, {
      actor: humanActor(user, opts.via),
      type: 'build.reopened',
      payload: {
        ...(feedback !== undefined ? { feedback } : {}),
        ...(spec !== undefined ? { spec } : {}),
      },
    })
    if (event === null) continue
    if (spec === undefined) return { kind: 'reopened', slug: opts.slug, route: 'implement', event }
    return publishReopenSpec(opts, false)
  }
}

/** Publish the recorded reopen's spec as the kernel's `spec.revised`. Every
 * attempt re-reads and re-guards, and appends only on that same tail, so an
 * abort, discard or ended PR landing after the guard wins. The artifact and
 * assets always come from the reduced reopen, never from the caller. */
async function publishReopenSpec(
  opts: ControlBuildOpts,
  completedEarlier: boolean,
): Promise<BuildControlResult> {
  for (;;) {
    const fresh = (await readBuildFacts(opts.store, opts.slug)).value.state
    const refusal = reopenPublicationRefusal(opts.slug, fresh)
    if (refusal) throw new BuildControlError(refusal.code, refusal.message)
    const reopen = fresh.reopen
    if (!reopenSpecPending(fresh) || reopen?.spec === undefined)
      return {
        kind: 'reopened',
        slug: opts.slug,
        route: 'plan',
        ...(fresh.specRev !== undefined ? { specRev: fresh.specRev } : {}),
        ...(completedEarlier ? { completedEarlier: true as const } : {}),
      }
    const event = await opts.store.appendIfCurrent(opts.slug, fresh.lastSeq, {
      actor: KERNEL,
      type: 'spec.revised',
      payload: {
        artifact: reopen.spec.artifact,
        operator: { user: reopen.user, ...(reopen.via !== undefined ? { via: reopen.via } : {}) },
        ...(reopen.spec.assets !== undefined ? { assets: reopen.spec.assets } : {}),
      },
    })
    if (event === null) continue
    return {
      kind: 'reopened',
      slug: opts.slug,
      route: 'plan',
      event,
      specRev: reopen.spec.artifact.rev,
      ...(completedEarlier ? { completedEarlier: true as const } : {}),
    }
  }
}

function actionLabel(action: BuildControlAction): string {
  switch (action.kind) {
    case 'auto-merge-on':
      return 'enable auto-merge for'
    case 'auto-merge-off':
      return 'disable auto-merge for'
    case 'toggle-auto-merge':
      return 'toggle auto-merge for'
    case 'dashboard-pause':
      return 'pause or cancel pause for'
    case 'dashboard-resume':
      return 'resume'
    case 'discard':
      return 'discard'
    case 'answer':
      return 'answer'
    case 'priority':
      return 'set the priority of'
    default:
      return action.kind
  }
}

/** A phase agent may operate on another build, but never control its own. */
export function refuseOwnSessionControl(
  slug: string,
  action: BuildControlAction,
  env: Record<string, string | undefined>,
): void {
  const session = env.AB_SESSION?.trim()
  const build = env.AB_BUILD?.trim()
  if (session === undefined || session === '' || build !== slug) return
  throw new BuildControlError(
    'own-session',
    `cannot ${actionLabel(action)} build "${slug}" from its own phase session ` +
      '(AB_SESSION/AB_BUILD conflict); run this command outside that build session',
  )
}

export interface AbBuildControlOpts {
  targetRepo: string
  env: Record<string, string | undefined>
  exec: Exec
  slug: string
  action: BuildControlAction
  ticketSource?: () => Promise<TicketSource>
  rejectedState?: () => Promise<string | undefined>
  /** Explicit `--store`; selection remains --store > AB_STORE > repo-local. */
  storeRef?: string
  /** Injected only for --revise-spec-from-ticket. */
  prepareTicketAssets?: (ref: TicketRef, store: BuildStore, repo: string) => Promise<PinnedAsset[]>
  readTicketBody?: (ref: TicketRef, store: BuildStore, repo: string) => Promise<string>
  /** Injectable adapter seam for unit tests. */
  openStore?: StoreOpener
}

/** Sessionless command shell: resolve repository/store, control, always close. */
export async function abBuildControl(opts: AbBuildControlOpts): Promise<BuildControlResult> {
  // Do this before opening a store: the conflict is ambient and no read is
  // needed to know that an own-phase control attempt is forbidden.
  refuseOwnSessionControl(opts.slug, opts.action, opts.env)

  return withSessionlessStore(opts, ({ store, repo }) =>
    controlBuild({
      store,
      repo,
      slug: opts.slug,
      env: opts.env,
      action: opts.action,
      ticketSource: opts.ticketSource,
      ...(opts.rejectedState !== undefined ? { rejectedState: opts.rejectedState } : {}),
      ...(opts.readTicketBody !== undefined ? { readTicketBody: opts.readTicketBody } : {}),
      ...(opts.prepareTicketAssets ? { prepareTicketAssets: opts.prepareTicketAssets } : {}),
    }),
  )
}

/**
 * The objective block is fixed for a build's life (SPEC §13.1): a revision of
 * an optimization node may change the objective but never adds or removes the
 * block, and a plain node or work build never gains one. One spec artifact
 * read, only for a node that has not accepted its objective yet.
 */
async function assertObjectiveRevision(
  store: Pick<BuildStore, 'getArtifact'>,
  slug: string,
  state: BuildState,
  body: string,
  outcome = 'nothing was recorded and the build remains blocked',
): Promise<void> {
  const refuse = (reason: string) => {
    throw new BuildControlError('spec-nonconforming', `replacement spec ${reason}; ${outcome}`)
  }
  const carries = objectiveBlocks(body).length > 0
  let optimization = state.optimization !== undefined
  if (!optimization && state.kind === 'node' && state.specRev !== undefined) {
    const current = await store.getArtifact(slug, 'spec', state.specRev)
    optimization =
      current !== null && objectiveBlocks(new TextDecoder().decode(current.content)).length > 0
  }
  if (optimization && !carries)
    refuse(
      `cannot remove the \`${OBJECTIVE_INFO_STRING}\` block from an optimization node; close it and open a new node`,
    )
  if (!optimization && carries)
    refuse(
      `cannot add an \`${OBJECTIVE_INFO_STRING}\` block: only a node opened with one is an optimization node`,
    )
  if (!carries) return
  const parsed = parseObjective(body)
  if ('refusal' in parsed) refuse(`needs ${parsed.refusal}`)
}
