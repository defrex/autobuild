/**
 * The work-build index's per-build projection (RFC 0008 §5.2–§5.3, SPEC
 * §7.2): which duties keep a build in the index, its due-time inputs and its
 * forge mapping fields, folded from the build's events with O(1) work per
 * event. The memory store folds it live; the SQLite and Postgres stores keep
 * the same facts with triggers, and use this fold for their one-time
 * backfill. The shared contract suite holds every adapter to the same
 * answers.
 *
 * Deliberately light: no event catalog and no reducer module, because the
 * SQLite store builds its trigger DDL from these lists at load and must not
 * evaluate the catalogs before a write needs them. The optimization-hours
 * component lives in `dispatch-optimization.ts`.
 */
import { canonical, pollingActivityKind } from '../kernel/node-polling'
import type { WorkBuild, WorkBuildDue, WorkDuty } from './wake-index'

/** Event types the scalar fold reads: the backfills select exactly these
 * (node-poll state is folded from a node's whole log instead). */
export const DISPATCH_FACT_EVENT_TYPES = [
  'build.created',
  'build.completed',
  'build.aborted',
  'pr.merged',
  'workspace.provisioned',
  'workspace.cleanup-required',
  'workspace.released',
  'pr-attachment.hosted',
  'pr-attachment.reclaimed',
  'attempt.settled',
  'attempt.ticket-rejected',
  'execution.started',
  'execution.ended',
  'integration.landed',
  'integration.audited',
  'build.janitor-attempt-failed',
  'build.janitor-recovered',
  'pr.opened',
  'finalize.completed',
  'publication.requested',
  'node.opened',
  'node.rewritten',
  'restack.completed',
  'restack.rewritten',
  'reconcile.rewritten',
  'reconcile.completed',
  'node.parent-accepted',
  'target.moved',
  'target.rewritten',
  'target.rewrite-cleared',
  'wait.requested',
  'wait.refused',
  'wait.entered',
  'wait.ended',
  'escalation.raised',
  'escalation.answered',
  'pr.conflicted',
  'pr.closed',
  'node.parent-requested',
] as const

/** The event types the v3 facts (ticket waits, live PRs, node targets) read:
 * the upgrade backfill from v1 selects exactly these. */
export const DISPATCH_FACT_V3_EVENT_TYPES = [
  'build.created',
  'wait.requested',
  'wait.refused',
  'wait.entered',
  'wait.ended',
  'escalation.raised',
  'escalation.answered',
  'pr.opened',
  'finalize.completed',
  'pr.conflicted',
  'pr.merged',
  'pr.closed',
  'node.parent-requested',
  'node.parent-accepted',
] as const satisfies readonly (typeof DISPATCH_FACT_EVENT_TYPES)[number][]

/** Every type `foldsIntoOptimization` accepts, listed so the SQL triggers and
 * the gap read can name them without loading the catalog; a unit test holds
 * it equal to `EVENT_TYPES.filter(foldsIntoOptimization)`. */
export const OPTIMIZATION_FOLD_EVENT_TYPES = [
  'optimization.objective-accepted',
  'optimization.objective-revised',
  'optimization.baseline-measured',
  'optimization.noise-exceeded',
  'optimization.proposal-requested',
  'optimization.proposal-deferred',
  'optimization.proposal-withdrawn',
  'optimization.attempts-proposed',
  'optimization.progress-measured',
  'attempt.settled',
  'attempt.merged-unmeasured',
  'optimization.stopped',
  'optimization.activity-recorded',
  'attempt.ticket-rejected',
  'attempt.branch-deleted',
  'attempt.branch-cleanup-failed',
  'execution.started',
  'execution.ended',
  'propose.completed',
] as const

/** A node's polling observation of one type: its current canonical payload
 * and the one the latest checkpoint saw (null when it saw none). */
export interface NodePollObservation {
  current: string
  atCheckpoint: string | null
}

/** One build's dispatch facts. Instants are `toISOString()` form. */
export interface DispatchFacts {
  node: boolean
  /** Mirrors open-build membership; set by the adapter, not by the fold. */
  open: boolean
  mergedSeen: boolean
  workspaceOpen: boolean
  terminalSeen: boolean
  executionInstance: string | null
  auditPending: boolean
  /** `pr-attachment.hosted` seqs without a later matching reclaim. */
  pendingAttachments: Set<number>
  /** Settled, non-accepted attempt proposals without a ticket rejection. */
  pendingRejections: Set<string>
  janitorDue: string | null
  nodeIdleDue: string | null
  nodeCommandAt: string | null
  nodeDivergedAt: string | null
  /** At most one entry per polling observation type. */
  observations: Map<string, NodePollObservation>
  /** Set by the adapter from the lease columns. */
  leaseDue: string | null
  /** Set by the optimization fold. */
  optimizationDue: string | null
  prNumber: number | null
  headSha: string | null
  targetBranch: string | null
  /** The build's own branch and claimed ticket, set by the adapter from the
   * build record at creation, like `open`. */
  ownBranch: string | null
  ticketSource: string | null
  ticketId: string | null
  /** Every SHA the kernel published for the build: publication requests,
   * node openings and node rewrites. Kept for the build's life. */
  publishedShas: Set<string>
  /** A ticket wait was requested and has neither been entered nor refused
   * (the digest's `waitPending`). */
  waitPending: boolean
  /** The entered ticket wait that has not ended (the digest's `ticketWait`). */
  waitId: string | null
  waitEscalation: string | null
  /** The latest PR fact leaves a PR open or conflicted. */
  prLive: boolean
  /** The node this build targets now: `build.created`'s `target.build`, moved
   * by a node's accepted reparent; null for a root build. */
  nodeTarget: string | null
  /** Every node any target or parent move has named, insert-only (the
   * digest's `nodeTargets`). */
  nodeTargets: Set<string>
}

export function initialDispatchFacts(): DispatchFacts {
  return {
    node: false,
    open: true,
    mergedSeen: false,
    workspaceOpen: false,
    terminalSeen: false,
    executionInstance: null,
    auditPending: false,
    pendingAttachments: new Set(),
    pendingRejections: new Set(),
    janitorDue: null,
    nodeIdleDue: null,
    nodeCommandAt: null,
    nodeDivergedAt: null,
    observations: new Map(),
    leaseDue: null,
    optimizationDue: null,
    prNumber: null,
    headSha: null,
    targetBranch: null,
    ownBranch: null,
    ticketSource: null,
    ticketId: null,
    publishedShas: new Set(),
    waitPending: false,
    waitId: null,
    waitEscalation: null,
    prLive: false,
    nodeTarget: null,
    nodeTargets: new Set(),
  }
}

/** The slice of an event envelope the fold reads. */
export interface DispatchFactEvent {
  type: string
  seq: number
  ts: string
  payload: unknown
}

/** An instant in `toISOString()` form, or null when it does not parse. */
export function normalizeInstant(value: unknown): string | null {
  if (typeof value !== 'string') return null
  const time = Date.parse(value)
  return Number.isFinite(time) ? new Date(time).toISOString() : null
}

function field(payload: unknown, ...path: string[]): unknown {
  let value = payload
  for (const key of path) {
    if (value === null || typeof value !== 'object') return undefined
    value = (value as Record<string, unknown>)[key]
  }
  return value
}

const text = (value: unknown): string | null =>
  typeof value === 'string' && value !== '' ? value : null

const REJECTION_EXEMPT = new Set(['accepted', 'merged-unmeasured'])

/** The SHA a publication fact says the kernel published, lower-cased, or
 * null for any other event. */
export function publishedShaOf(event: Pick<DispatchFactEvent, 'type' | 'payload'>): string | null {
  const sha =
    event.type === 'publication.requested' || event.type === 'node.opened'
      ? text(field(event.payload, 'sha'))
      : event.type === 'node.rewritten'
        ? text(field(event.payload, 'head'))
        : null
  return sha === null ? null : sha.toLowerCase()
}

/** Record a SHA the kernel published; returns the entries touched. */
function publish(facts: DispatchFacts, event: DispatchFactEvent): number {
  const sha = publishedShaOf(event)
  if (sha === null || facts.publishedShas.has(sha)) return 0
  facts.publishedShas.add(sha)
  return 1
}

const targetBuild = (value: unknown): string | null => {
  const build = field(value, 'target', 'build')
  return typeof build === 'string' ? build : null
}

/** The node slugs one event names, as the digest's `nodeTargets` reads them:
 * a `build.created` target, or either side of a node parent move. */
export function nodeTargetsOf(event: { type: string; payload: unknown }): string[] {
  if (event.type === 'build.created') {
    const build = targetBuild(event.payload)
    return build === null ? [] : [build]
  }
  if (event.type !== 'node.parent-requested' && event.type !== 'node.parent-accepted') return []
  return [
    targetBuild(field(event.payload, 'old')),
    targetBuild(field(event.payload, 'next')),
  ].filter((build): build is string => build !== null)
}

/**
 * Fold one build event into `facts`, in place, in log order. Each event does
 * O(1) work, side sets and the (at most eight) observation entries included.
 * Returns how many pending or observation entries it touched, which the
 * memory store's maintenance counter adds up.
 */
export function foldDispatchEvent(
  facts: DispatchFacts,
  event: DispatchFactEvent,
  opts: { nodePoll?: boolean } = {},
): number {
  const { payload } = event
  let touched = 0
  switch (event.type) {
    case 'build.created':
      facts.node = field(payload, 'kind') === 'node'
      facts.targetBranch = text(field(payload, 'baseBranch')) ?? facts.targetBranch
      facts.nodeTarget = targetBuild(payload)
      break
    case 'build.completed':
      facts.terminalSeen = true
      break
    case 'build.aborted':
      // The first abort ends a janitor failure episode; a later one does not.
      if (!facts.terminalSeen) facts.janitorDue = null
      facts.terminalSeen = true
      break
    case 'pr.merged':
      facts.mergedSeen = true
      facts.prLive = false
      break
    case 'pr.closed':
      facts.prLive = false
      break
    case 'pr.conflicted':
      facts.prLive = true
      break
    // The digest's ticket-wait fold, exactly.
    case 'wait.requested':
      facts.waitPending = true
      break
    case 'wait.refused':
      facts.waitPending = false
      break
    case 'wait.entered': {
      facts.waitPending = false
      const id = field(payload, 'id')
      const escalation = field(payload, 'escalation')
      if (typeof id === 'string' && typeof escalation === 'string') {
        facts.waitId = id
        facts.waitEscalation = escalation
      }
      break
    }
    case 'wait.ended':
      if (facts.waitId !== null && field(payload, 'id') === facts.waitId) {
        facts.waitId = null
        facts.waitEscalation = null
      }
      break
    case 'escalation.answered':
      if (facts.waitEscalation !== null && field(payload, 'id') === facts.waitEscalation) {
        facts.waitId = null
        facts.waitEscalation = null
      }
      break
    case 'escalation.raised':
      if (field(payload, 'policyCause') === 'wait-unresolvable') {
        facts.waitId = null
        facts.waitEscalation = null
      }
      break
    case 'workspace.provisioned':
    case 'workspace.cleanup-required':
      facts.workspaceOpen = true
      break
    case 'workspace.released':
      facts.workspaceOpen = false
      break
    case 'pr-attachment.hosted':
      facts.pendingAttachments.add(event.seq)
      touched++
      break
    case 'pr-attachment.reclaimed': {
      const hostedSeq = field(payload, 'hostedSeq')
      if (typeof hostedSeq === 'number' && event.seq > hostedSeq) {
        facts.pendingAttachments.delete(hostedSeq)
        touched++
      }
      break
    }
    case 'attempt.settled': {
      const proposal = text(field(payload, 'attempt', 'proposal'))
      const outcome = field(payload, 'outcome')
      if (proposal !== null && typeof outcome === 'string' && !REJECTION_EXEMPT.has(outcome)) {
        facts.pendingRejections.add(proposal)
        touched++
      }
      break
    }
    case 'attempt.ticket-rejected': {
      const proposal = text(field(payload, 'proposal'))
      if (proposal !== null) {
        facts.pendingRejections.delete(proposal)
        touched++
      }
      break
    }
    case 'execution.started':
      facts.executionInstance = text(field(payload, 'instance'))
      break
    case 'execution.ended':
      if (
        facts.executionInstance !== null &&
        field(payload, 'instance') === facts.executionInstance
      )
        facts.executionInstance = null
      break
    case 'integration.landed':
      facts.auditPending = text(field(payload, 'operation')) !== null
      break
    case 'integration.audited':
      facts.auditPending = false
      break
    case 'build.janitor-attempt-failed':
      facts.janitorDue = normalizeInstant(field(payload, 'nextAttemptAt'))
      break
    case 'build.janitor-recovered':
      facts.janitorDue = null
      break
    case 'pr.opened':
    case 'finalize.completed': {
      facts.prLive = true
      const number = field(payload, 'pr', 'number')
      if (typeof number === 'number') facts.prNumber = number
      facts.headSha = text(field(payload, 'pr', 'headSha')) ?? facts.headSha
      break
    }
    case 'publication.requested':
    case 'node.opened':
      touched += publish(facts, event)
      facts.headSha = text(field(payload, 'sha')) ?? facts.headSha
      break
    // The facts that move a published head, as the reducer moves `pr.headSha`.
    case 'node.rewritten':
      touched += publish(facts, event)
      facts.headSha = text(field(payload, 'head')) ?? facts.headSha
      break
    case 'restack.completed':
      facts.headSha = text(field(payload, 'headSha')) ?? facts.headSha
      break
    case 'restack.rewritten':
    case 'reconcile.rewritten':
      facts.headSha =
        text(field(payload, 'observedHead')) ?? text(field(payload, 'headSha')) ?? facts.headSha
      break
    case 'reconcile.completed':
      if (!facts.node) facts.headSha = text(field(payload, 'headSha')) ?? facts.headSha
      break
    // A node's accepted reparent moves its destination at once.
    case 'node.parent-accepted':
      if (facts.node) {
        facts.targetBranch = text(field(payload, 'next', 'branch')) ?? facts.targetBranch
        facts.nodeTarget = targetBuild(field(payload, 'next'))
      }
      break
    case 'target.moved':
    case 'target.rewritten':
    case 'target.rewrite-cleared':
      facts.targetBranch = text(field(payload, 'branch')) ?? facts.targetBranch
      break
  }
  for (const node of nodeTargetsOf(event))
    if (!facts.nodeTargets.has(node)) {
      facts.nodeTargets.add(node)
      touched++
    }
  if (facts.node && opts.nodePoll !== false) touched += foldNodePoll(facts, event)
  return touched
}

/** The node idle-poll inputs (SPEC §7.2): the checkpoint's idle deadline, the
 * first command-kind event after it, and when the observation map last
 * diverged from the checkpoint's. */
function foldNodePoll(facts: DispatchFacts, event: DispatchFactEvent): number {
  if (event.type === 'node.poll-checked') {
    for (const observation of facts.observations.values())
      observation.atCheckpoint = observation.current
    facts.nodeCommandAt = null
    facts.nodeDivergedAt = null
    facts.nodeIdleDue = nodeIdleDueAt(event.ts, event.payload)
    return facts.observations.size
  }
  const kind = pollingActivityKind(event.type)
  if (kind === 'command') {
    facts.nodeCommandAt ??= normalizeInstant(event.ts)
    return 0
  }
  if (kind !== 'observation') return 0
  const current = canonical(event.payload)
  const entry = facts.observations.get(event.type)
  if (entry === undefined) facts.observations.set(event.type, { current, atCheckpoint: null })
  else entry.current = current
  let diverged = false
  for (const observation of facts.observations.values())
    if (observation.current !== observation.atCheckpoint) diverged = true
  facts.nodeDivergedAt = diverged ? (facts.nodeDivergedAt ?? normalizeInstant(event.ts)) : null
  return facts.observations.size
}

/** `max(checkedAt + idlePoll, unchangedSince + idleAfter)`: when a checkpoint
 * with unchanged evidence next requires another. */
export function nodeIdleDueAt(checkedAt: string, payload: unknown): string | null {
  const checked = Date.parse(checkedAt)
  const unchanged = Date.parse(String(field(payload, 'unchangedSince')))
  const poll = field(payload, 'nodeIdlePollSeconds')
  const after = field(payload, 'nodeIdleAfterSeconds')
  if (
    !Number.isFinite(checked) ||
    !Number.isFinite(unchanged) ||
    typeof poll !== 'number' ||
    typeof after !== 'number'
  )
    return null
  return new Date(Math.max(checked + poll * 1000, unchanged + after * 1000)).toISOString()
}

/** The build's duties, in `WORK_DUTIES` order; empty when it owes nothing. */
export function workDuties(facts: DispatchFacts): WorkDuty[] {
  const duties: WorkDuty[] = []
  if (facts.open) duties.push('open')
  if (!facts.open && facts.mergedSeen && facts.workspaceOpen) duties.push('workspace-release')
  if (facts.pendingAttachments.size > 0) duties.push('attachment-reclaim')
  if (facts.pendingRejections.size > 0) duties.push('attempt-rejection')
  if (facts.executionInstance !== null) duties.push('execution')
  if (facts.auditPending) duties.push('integration-audit')
  return duties
}

/** The node's idle poll: the earliest of the first command after the
 * checkpoint, the start of the current divergence and the idle deadline. */
export function nodePollDue(
  facts: Pick<DispatchFacts, 'nodeCommandAt' | 'nodeDivergedAt' | 'nodeIdleDue'>,
): string | null {
  return earliestDue([facts.nodeCommandAt, facts.nodeDivergedAt, facts.nodeIdleDue]) ?? null
}

export function dueComponents(facts: DispatchFacts): WorkBuildDue {
  const nodePoll = facts.node ? nodePollDue(facts) : null
  return {
    ...(facts.janitorDue !== null ? { janitor: facts.janitorDue } : {}),
    ...(nodePoll !== null ? { nodePoll } : {}),
    ...(facts.leaseDue !== null ? { lease: facts.leaseDue } : {}),
    ...(facts.optimizationDue !== null ? { optimizationHours: facts.optimizationDue } : {}),
  }
}

/** The earliest non-null instant. */
export function earliestDue(values: readonly (string | null | undefined)[]): string | undefined {
  let earliest: string | undefined
  for (const value of values)
    if (value !== null && value !== undefined && (earliest === undefined || value < earliest))
      earliest = value
  return earliest
}

/** The `listWorkBuilds` entry for a build, or undefined when it owes nothing. */
export function toWorkBuild(
  slug: string,
  facts: DispatchFacts,
  wakePosition: bigint | string,
): WorkBuild | undefined {
  const duties = workDuties(facts)
  if (duties.length === 0) return undefined
  const due = dueComponents(facts)
  const dueAt = earliestDue(Object.values(due))
  return {
    slug,
    wakePosition: wakePosition.toString(),
    duties,
    ...(dueAt !== undefined ? { dueAt, due } : {}),
    ...(facts.prNumber !== null ? { prNumber: facts.prNumber } : {}),
    ...(facts.headSha !== null ? { headSha: facts.headSha } : {}),
    ...(facts.targetBranch !== null ? { targetBranch: facts.targetBranch } : {}),
  }
}

/** The `listWorkBuilds` columns the SQL adapters select, camel-cased. Flags
 * may arrive as 0/1 or booleans, instants as text or `Date`s. */
export interface WorkBuildRow {
  slug: string
  wakePosition: string | number | bigint
  isOpen: unknown
  mergedSeen: unknown
  workspaceOpen: unknown
  reclaimPending: unknown
  rejectionPending: unknown
  executionInstance: string | null
  auditPending: unknown
  node: unknown
  janitorDue: unknown
  nodeIdleDue: unknown
  nodeCommandAt: unknown
  nodeDivergedAt: unknown
  leaseDue: unknown
  optimizationDue: unknown
  prNumber: number | string | null
  headSha: string | null
  targetBranch: string | null
  /** Selected only by `slotCandidates`. */
  changePosition?: string | number | bigint | null
}

/** The SQL select list that yields a `WorkBuildRow` from `build_dispatch_facts`
 * aliased `f`. */
export const WORK_BUILD_COLUMNS = `f.slug AS slug, CAST(f.wake_position AS TEXT) AS "wakePosition",
 f.is_open AS "isOpen", f.merged_seen AS "mergedSeen", f.workspace_open AS "workspaceOpen",
 f.reclaim_pending AS "reclaimPending", f.rejection_pending AS "rejectionPending",
 f.execution_instance AS "executionInstance", f.audit_pending AS "auditPending", f.node AS node,
 f.janitor_due AS "janitorDue", f.node_idle_due AS "nodeIdleDue", f.node_command_at AS "nodeCommandAt",
 f.node_diverged_at AS "nodeDivergedAt", f.lease_due AS "leaseDue", f.optimization_due AS "optimizationDue",
 f.pr_number AS "prNumber", f.head_sha AS "headSha", f.target_branch AS "targetBranch"`

const instant = (value: unknown): string | null =>
  value === null || value === undefined
    ? null
    : value instanceof Date
      ? value.toISOString()
      : normalizeInstant(String(value))

/** A stored facts row as a `WorkBuild`; undefined when it owes nothing. */
export function workBuildFromRow(row: WorkBuildRow): WorkBuild | undefined {
  const facts = initialDispatchFacts()
  facts.open = !!row.isOpen
  facts.mergedSeen = !!row.mergedSeen
  facts.workspaceOpen = !!row.workspaceOpen
  if (row.reclaimPending) facts.pendingAttachments.add(0)
  if (row.rejectionPending) facts.pendingRejections.add('')
  facts.executionInstance = row.executionInstance
  facts.auditPending = !!row.auditPending
  facts.node = !!row.node
  facts.janitorDue = instant(row.janitorDue)
  facts.nodeIdleDue = instant(row.nodeIdleDue)
  facts.nodeCommandAt = instant(row.nodeCommandAt)
  facts.nodeDivergedAt = instant(row.nodeDivergedAt)
  facts.leaseDue = instant(row.leaseDue)
  facts.optimizationDue = instant(row.optimizationDue)
  facts.prNumber = row.prNumber === null ? null : Number(row.prNumber)
  facts.headSha = row.headSha
  facts.targetBranch = row.targetBranch
  const build = toWorkBuild(row.slug, facts, String(row.wakePosition))
  if (build && row.changePosition !== undefined && row.changePosition !== null)
    build.changePosition = String(row.changePosition)
  return build
}

/** Whether a build's facts put it on a ticket wait (`ticketWait` filter). */
export function onTicketWait(facts: Pick<DispatchFacts, 'waitPending' | 'waitId'>): boolean {
  return facts.waitPending || facts.waitId !== null
}

/** Whether a build's facts make it an open root PR candidate (`openPr`). */
export function openRootPrCandidate(
  facts: Pick<DispatchFacts, 'open' | 'prLive' | 'nodeTarget'>,
): boolean {
  return facts.open && facts.prLive && facts.nodeTarget === null
}
