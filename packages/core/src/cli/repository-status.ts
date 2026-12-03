import {
  formatLegacyPassStages,
  formatPassPlaces,
  legacyDeadlineStopDetail,
  placeDeadlineStopDetail,
} from '../processes/pass-stages'
import { formatJanitorPass } from '../processes/janitor-visits'
import { startTierOf, type StartTier } from '../ports/tickets/priority'
import { repositoryReadFactsReducer } from '../kernel/read-facts'
import {
  ticketStartsReducer,
  type SettledTicketStart,
  type TicketStarts,
} from '../kernel/ticket-starts'
import { normalizeEffectiveConfigArtifact } from '../config/effective-artifact'
import { OPERATOR_PRESENCE_TTL_MS, type OperatorPresence } from '../store/operator-presence'
import {
  dispatchUpgradeReducer,
  upgradeRunRecency,
  type DispatchUpgradeState,
  type UpgradeRun,
} from '../kernel/dispatch-upgrade'
import { formatRuntimeIdentity } from '../events/runtime'
import { capacityBuildFromFacts } from '../kernel/capacity-build'
import {
  dispatchCapacity,
  startClaimDemand,
  claimDemand,
  waitingExplanation,
  type DispatchCapacity,
  type CapacityBuild,
  type SlotState,
} from '../kernel/dispatch-capacity'
import { backpressureStatusLine } from '../kernel/open-pr-backpressure'
import {
  activeForgeCredentialLimits,
  forgeCredentialLimitsReducer,
  forgeHealthReducer,
  type ForgeCredentialLimit,
  type ForgeDegradation,
} from '../kernel/forge-health'
import {
  webhookDeliveryHealth,
  webhookDeliveryReducer,
  type UnannouncedChange,
  type WebhookDeliveryValue,
} from '../kernel/webhook-delivery'
import {
  forgeHotspot,
  type ForgeRateLimitSnapshot,
  type ForgeRequestCounts,
} from '../ports/forge-telemetry'
import { configSchema, hooksSchema } from '../config/schema'
import { readHookProgress } from '../processes/hooks'
import type { BuildStore, RepositoryArtifact } from '../store/types'
import type { LocalOverrideRecord } from '../config/local'
import { readBuildFacts } from '../store/reduced-reads'
import {
  foldReportedDispatch,
  forgeReadinessWarnings,
  initialReportedDispatch,
} from '../kernel/dispatch-status'
import { readRepositoryFacts, type RepositoryReadFacts } from '../store/reduced-reads'
import {
  formatDispatcherIdentity,
  projectDispatcherLiveness,
  type DispatcherLiveness,
} from '../kernel/dispatcher-liveness'
import { readDispatcherLiveness } from './dispatcher-liveness'
import {
  reduceTicketSourceHealth,
  type TicketSourceDegradation,
} from '../kernel/ticket-source-health'
import type { RepositoryEvent } from '../events/repository'
import { reduceDispatchSettings, type DispatchSettings } from '../kernel/dispatch-settings'
import { sandboxStates } from '../processes/sandbox-state'
import type { Exec } from '../ports/workspace/git-worktree'
import { withSessionlessStore, type StoreOpener } from './store-opening'

/** Why a status surface reports operator presence as unavailable. */
export const OPERATOR_PRESENCE_UNAVAILABLE =
  'operator presence is loaded only by ab repository status; this surface did not read registrations'

/**
 * Operator presence on a repository status. Only a `loaded` projection read
 * the presence registrations; its empty list is confirmed absence. An
 * `unavailable` projection is not evidence that no operator is present.
 */
export type RepositoryOperatorStatus =
  | { presence: 'loaded'; registrations: Array<OperatorPresence & { heartbeatAgeMs: number }> }
  | { presence: 'unavailable'; reason: string }

type UpgradeOutcome = NonNullable<
  UpgradeRun['completed' | 'failure' | 'handoff' | 'request' | 'prepared' | 'detected']
>

/** One run's upgrade condition. `superseded` marks a failure that later
 * evidence (a different resolved target or a later generation) replaced. */
export interface UpgradeStatusEntry {
  run: string
  resolved?: NonNullable<UpgradeRun['resolved']>['payload']['target']
  outcome?: UpgradeOutcome
  superseded?: true
}

/** The current, actionable upgrade condition: at most the live handoff, the
 * current generation, and the latest settled outcome from an earlier one. */
export interface RepositoryUpgradeStatus {
  handoff?: {
    run: string
    successor: string
    from: string
    to: string
    mode: string
    takenOver: boolean
    draining: Record<string, string>
    deadline?: string
  }
  current?: UpgradeStatusEntry
  previous?: UpgradeStatusEntry
}

/** Conservative running evidence: only durable retirement clears an expired run. */
export function dispatcherRunning(
  dispatcher: DispatcherLiveness,
  upgrades: RepositoryUpgradeStatus,
): boolean {
  return Boolean(dispatcher.holder || dispatcher.expiredHolder || upgrades.handoff)
}

export function projectUpgradeStatus(
  upgrades: DispatchUpgradeState,
  dispatcher: DispatcherLiveness,
): RepositoryUpgradeStatus {
  const runs = Object.entries(upgrades.runs)
  let live: [string, UpgradeRun] | undefined
  for (const entry of runs) {
    const state = entry[1]
    if (!state.handoff || !state.request || state.completed) continue
    if (!live || state.handoff.seq > live[1].handoff!.seq) live = entry
  }
  const currentRun =
    (dispatcher.holder ?? dispatcher.expiredHolder ?? dispatcher.latestRun)?.run ??
    upgrades.authoritativeRun ??
    runs.reduce<[string, UpgradeRun] | undefined>(
      (newest, entry) =>
        !newest || upgradeRunRecency(entry[1]) > upgradeRunRecency(newest[1]) ? entry : newest,
      undefined,
    )?.[0]
  const state = currentRun === undefined ? undefined : upgrades.runs[currentRun]
  const outcome =
    state &&
    (state.completed ??
      state.failure ??
      state.handoff ??
      state.request ??
      state.prepared ??
      state.detected)
  let previous: [string, NonNullable<UpgradeRun['completed' | 'failure']>] | undefined
  for (const [run, entry] of runs) {
    const settled = entry.completed ?? entry.failure
    if (!settled || run === currentRun || run === live?.[0]) continue
    if (!previous || settled.seq > previous[1].seq) previous = [run, settled]
  }
  return {
    ...(live && {
      handoff: {
        run: live[0],
        successor: live[1].request!.payload.successor,
        from: live[1].handoff!.payload.from.version,
        to: live[1].handoff!.payload.to.version,
        mode: live[1].request!.payload.mode,
        takenOver: live[1].takeover !== undefined,
        draining: { ...live[1].outstanding },
        ...(live[1].deadline === undefined ? {} : { deadline: live[1].deadline }),
      },
    }),
    ...(state &&
      currentRun !== undefined && {
        current: {
          run: currentRun,
          ...(state.resolved && { resolved: state.resolved.payload.target }),
          ...(outcome && { outcome }),
          // A failure stays recorded until a preparation or handoff clears it;
          // a later resolution of a different target supersedes it for status.
          ...(outcome?.type === 'dispatcher.upgrade-failed' &&
            state.resolved &&
            state.resolved.seq > outcome.seq &&
            state.resolved.payload.target.key !== outcome.payload.target.key && {
              superseded: true as const,
            }),
        },
      }),
    ...(previous && {
      previous: {
        run: previous[0],
        outcome: previous[1],
        // A later generation exists, so an earlier failure is never current.
        ...(previous[1].type === 'dispatcher.upgrade-failed' && { superseded: true as const }),
      },
    }),
  }
}

/** Script-facing projection returned by `ab repository status`. */
export interface RepositoryStatus extends DispatchSettings {
  dispatcherRunning: boolean
  operator: RepositoryOperatorStatus
  repo: string
  /** Bounded retention window; full history stays in the repository journal. */
  upgrades: DispatchUpgradeState
  upgradeStatus: RepositoryUpgradeStatus
  rollbackHold?: DispatchUpgradeState['lastRollback']
  capacity?: DispatchCapacity
  /** Settings the held dispatcher's effective configuration took from its
   * checkout's local override file (`.autobuild/local.toml`). Absent when the
   * held dispatcher runs without local overrides. */
  localOverrides?: LocalOverrideRecord
  /** Configured hooks of the latest dispatcher run and their delivery
   * progress; set only by `ab repository status`. */
  hooks?: HookStatus[]
  /** Dispatcher startup warnings, then forge readiness warnings. */
  warningLines?: string[]
  /** Standing ticket diagnostics from the latest completed ticket scan — for
   * example an invalid ticket, or a ready ticket whose labels select more than
   * one role profile and is therefore not claimed. */
  ticketDiagnostics?: string[]
  /** Standing dependency/target diagnostics from the latest completed ticket
   * scan — for example a ticket held because its target node is being built
   * by another store. */
  dependencyDiagnostics?: string[]
  missingAccounts?: RepositoryReadFacts['missingAccounts']
  /** Operator single-ticket start requests (`ab start`): pending ones oldest
   * first, then the most recent settlements newest last. Present only when
   * either list is nonempty. */
  ticketStarts?: RepositoryTicketStarts
  dispatcher: DispatcherLiveness
  forgeRequests?: ForgeRequestCounts
  forgeRequestHotspot?: string
  /** Latest observed primary rate limit per forge resource, carried by the
   * last tick sample (`stale` once its window has reset, so the current
   * quota is unknown), and whether the dispatcher's forge landing/polling is
   * paused for a rate-limit cooldown. Absent with no reading and no pause. */
  forgeRateLimit?: {
    limits: Array<ForgeRateLimitSnapshot & { stale?: true }>
    paused: boolean
    pausedUntil?: string
  }
  forgeDegradation?: ForgeDegradation
  /** GitHub webhook delivery health (#1509); absent until the repository has
   * a verified delivery or a degradation. */
  webhookDelivery?: WebhookDeliveryStatus
  /** Active rate limits outside the dispatcher's credential (unauthenticated
   * requests, build runners, phase sessions). They never pause dispatcher
   * forge work; each names the limited process. */
  forgeCredentialLimits?: ForgeCredentialLimit[]
  ticketSourceDegradation?: TicketSourceDegradation
  /** Live operator sandboxes (AUT-340); released environments are omitted. */
  sandboxes: Array<{
    operator: string
    environmentId: string
    provider: string
    state: 'provisioning' | 'live' | 'stopped' | 'failed'
    lastEvidenceAt: string
    /** The failed background attempt's stage and redacted message. */
    failure?: { stage: string; message: string }
  }>
  /** PR-only publications from operator sandboxes (AUT-343), newest first,
   * latest per (operator, branch). */
  publications: Array<{
    operator: string
    branch: string
    sha: string
    prNumber: number
    prUrl: string
    session?: string
    at: string
  }>
}

export interface RepositoryTicketStarts {
  pending: Array<{
    ticket: { source: string; id: string }
    request: number
    /** The request's admission tier (`startTierOf`). */
    priority: StartTier
    requestedAt: string
    by?: string
  }>
  /** Settled or cancelled requests, newest last, each naming its tier. */
  recent: Array<Omit<SettledTicketStart, 'priority' | 'level'> & { priority: StartTier }>
}

function projectTicketStarts(starts: TicketStarts): { ticketStarts?: RepositoryTicketStarts } {
  const pending = Object.values(starts.pending)
    .sort((a, b) => a.seq - b.seq)
    .map((entry) => ({
      ticket: entry.ticket,
      request: entry.seq,
      priority: startTierOf(entry),
      requestedAt: entry.ts,
      ...(entry.by !== undefined ? { by: entry.by } : {}),
    }))
  return pending.length || starts.recent.length
    ? {
        ticketStarts: {
          pending,
          recent: starts.recent.map(({ level: _level, ...entry }) => ({
            ...entry,
            priority: startTierOf({ priority: entry.priority, level: _level }),
          })),
        },
      }
    : {}
}

export interface RepositoryStatusOpts {
  /** The cwd, resolved to the canonical main repository before store access. */
  targetRepo: string
  /** Raw process environment for AB_STORE / AB_TOKEN selection. */
  env: Record<string, string | undefined>
  exec: Exec
  stdout: (line: string) => void
  json?: boolean
  /** Explicit --store reference; precedence is owned by repo-state.ts. */
  storeRef?: string
  now?: () => Date
  openStore?: StoreOpener
}

/** The last tick sample's request counts plus the forge rate-limit view:
 * the readings that sample carries and the dispatcher's own cooldown. */
function forgeRequestStatus(
  dispatcher: DispatcherLiveness,
  degradation: ForgeDegradation | undefined,
  now: Date,
): Pick<RepositoryStatus, 'forgeRequests' | 'forgeRequestHotspot' | 'forgeRateLimit'> {
  const tick = (dispatcher.holder ?? dispatcher.expiredHolder ?? dispatcher.latestRun)?.lastTick
  const forgeRequests =
    tick?.outcome === 'completed' ? tick.counters.forgeRequests : tick?.forgeRequests
  const forgeRateLimit = forgeRateLimitView(forgeRequests, degradation, now)
  return {
    ...(forgeRequests ? { forgeRequests, forgeRequestHotspot: forgeHotspot(forgeRequests) } : {}),
    ...(forgeRateLimit ? { forgeRateLimit } : {}),
  }
}

export function forgeRateLimitView(
  forgeRequests: ForgeRequestCounts | undefined,
  degradation: ForgeDegradation | undefined,
  now: Date,
): RepositoryStatus['forgeRateLimit'] {
  const limits = (forgeRequests?.rateLimits ?? []).map((limit) =>
    Date.parse(limit.resetAt) <= now.getTime() ? { ...limit, stale: true as const } : { ...limit },
  )
  const paused = degradation !== undefined && Date.parse(degradation.resetAt) > now.getTime()
  if (limits.length === 0 && !paused) return undefined
  return { limits, paused, ...(paused ? { pausedUntil: degradation.resetAt } : {}) }
}

export interface WebhookDeliveryStatus {
  status: 'verified' | 'degraded'
  lastDeliveryAt?: string
  degraded?: { since: string; until: string; unannounced: UnannouncedChange[] }
}

function webhookDeliveryStatus(
  value: WebhookDeliveryValue,
  now: Date,
): { webhookDelivery: WebhookDeliveryStatus } | Record<string, never> {
  const health = webhookDeliveryHealth(value, { now: now.getTime(), forge: 'github' })
  if (health.status !== 'verified' && health.status !== 'degraded') return {}
  return {
    webhookDelivery: {
      status: health.status,
      ...(health.latest !== undefined ? { lastDeliveryAt: health.latest.at } : {}),
      ...(health.degraded !== undefined
        ? {
            degraded: {
              since: health.degraded.since,
              until: health.degraded.until,
              unannounced: health.degraded.unannounced,
            },
          }
        : {}),
    },
  }
}

export function projectRepositoryStatus(
  repo: string,
  events: RepositoryEvent[],
  dispatcher = projectDispatcherLiveness(null, [], new Date()),
  now: Date = new Date(),
): RepositoryStatus {
  const credentialLimits = activeForgeCredentialLimits(
    forgeCredentialLimitsReducer.reduce(events),
    now,
  )
  const publications: RepositoryStatus['publications'] = []
  for (const event of events) {
    if (event.type !== 'orchestrator.sandbox.published') continue
    const payload = event.payload
    // Latest per (operator, branch): a later fact for the same pair
    // supersedes the earlier one.
    const index = publications.findIndex(
      (entry) => entry.operator === payload.operator && entry.branch === payload.branch,
    )
    if (index !== -1) publications.splice(index, 1)
    publications.push({
      operator: payload.operator,
      branch: payload.branch,
      sha: payload.sha,
      prNumber: payload.pr.number,
      prUrl: payload.pr.url,
      ...(payload.session !== undefined ? { session: payload.session } : {}),
      at: event.ts,
    })
  }
  publications.reverse()
  const active = reduceTicketSourceHealth(events)
  const reported = initialReportedDispatch()
  for (const event of events) foldReportedDispatch(reported, event)
  const runStatus = reported.run ? reported.status : undefined
  const warningLines = runStatus
    ? [...runStatus.roleWarnings, ...forgeReadinessWarnings(runStatus)]
    : []
  const latestScan = events.findLast((event) => event.type === 'dispatcher.ticket-scan-completed')
  const dependencyDiagnostics =
    latestScan?.type === 'dispatcher.ticket-scan-completed'
      ? latestScan.payload.dependencyDiagnostics
      : []
  const ticketDiagnostics =
    latestScan?.type === 'dispatcher.ticket-scan-completed'
      ? latestScan.payload.ticketDiagnostics
      : []
  const upgradeStatus = projectUpgradeStatus(dispatchUpgradeReducer.reduce(events), dispatcher)
  return {
    ...(forgeHealthReducer.reduce(events)
      ? { forgeDegradation: forgeHealthReducer.reduce(events) }
      : {}),
    ...(credentialLimits.length ? { forgeCredentialLimits: credentialLimits } : {}),
    ...webhookDeliveryStatus(webhookDeliveryReducer.reduce(events), now),
    ...(active === undefined ? {} : { ticketSourceDegradation: active }),
    ...(Object.keys(repositoryReadFactsReducer.reduce(events).missingAccounts).length
      ? { missingAccounts: repositoryReadFactsReducer.reduce(events).missingAccounts }
      : {}),
    ...projectTicketStarts(ticketStartsReducer.reduce(events)),
    repo,
    operator: { presence: 'unavailable', reason: OPERATOR_PRESENCE_UNAVAILABLE },
    upgrades: dispatchUpgradeReducer.reduce(events),
    upgradeStatus,
    dispatcherRunning: dispatcherRunning(dispatcher, upgradeStatus),
    rollbackHold: effectiveRollbackHold(dispatchUpgradeReducer.reduce(events), dispatcher),
    ...(warningLines.length ? { warningLines } : {}),
    ...(ticketDiagnostics.length ? { ticketDiagnostics: [...ticketDiagnostics] } : {}),
    ...(dependencyDiagnostics.length ? { dependencyDiagnostics: [...dependencyDiagnostics] } : {}),
    dispatcher,
    ...forgeRequestStatus(dispatcher, forgeHealthReducer.reduce(events), now),
    ...reduceDispatchSettings(events),
    sandboxes: sandboxStates(events)
      .filter((state) => state.state !== 'released')
      .map((state) => ({
        operator: state.operator,
        environmentId: state.environmentId,
        provider: state.provider,
        state: state.state === 'released' ? ('stopped' as const) : state.state,
        lastEvidenceAt: state.lastEvidenceTs,
        ...(state.failure !== undefined ? { failure: { ...state.failure } } : {}),
      })),
    publications,
  }
}

export function repositoryStatusFromFacts(
  repo: string,
  facts: RepositoryReadFacts,
  dispatcher: DispatcherLiveness,
  now: Date = new Date(),
): RepositoryStatus {
  const upgradeStatus = projectUpgradeStatus(facts.upgrades, dispatcher)
  const credentialLimits = activeForgeCredentialLimits(facts.forgeCredentialLimits, now)
  const warningLines = facts.status
    ? [...facts.status.roleWarnings, ...forgeReadinessWarnings(facts.status)]
    : []
  const dependencyDiagnostics = facts.scan?.dependencyDiagnostics ?? []
  const ticketDiagnostics = facts.scan?.ticketDiagnostics ?? []
  return {
    ...(Object.keys(facts.missingAccounts).length
      ? { missingAccounts: facts.missingAccounts }
      : {}),
    ...projectTicketStarts(facts.ticketStarts),
    repo,
    operator: { presence: 'unavailable', reason: OPERATOR_PRESENCE_UNAVAILABLE },
    upgrades: facts.upgrades,
    upgradeStatus,
    dispatcherRunning: dispatcherRunning(dispatcher, upgradeStatus),
    rollbackHold: effectiveRollbackHold(facts.upgrades, dispatcher),
    ...(warningLines.length ? { warningLines } : {}),
    ...(ticketDiagnostics.length ? { ticketDiagnostics: [...ticketDiagnostics] } : {}),
    ...(dependencyDiagnostics.length ? { dependencyDiagnostics: [...dependencyDiagnostics] } : {}),
    dispatcher,
    ...forgeRequestStatus(dispatcher, facts.forgeHealth, now),
    ...facts.settings,
    ...(facts.forgeHealth ? { forgeDegradation: facts.forgeHealth } : {}),
    ...(credentialLimits.length ? { forgeCredentialLimits: credentialLimits } : {}),
    ...webhookDeliveryStatus(facts.webhookDelivery, now),
    ...(facts.health === undefined ? {} : { ticketSourceDegradation: facts.health }),
    sandboxes: facts.sandboxes
      .filter((state) => state.state !== 'released')
      .map((state) => ({
        operator: state.operator,
        environmentId: state.environmentId,
        provider: state.provider,
        state: state.state === 'released' ? ('stopped' as const) : state.state,
        lastEvidenceAt: state.lastEvidenceTs,
        ...(state.failure !== undefined ? { failure: { ...state.failure } } : {}),
      })),
    publications: [...facts.publications].reverse().map((event) => ({
      operator: event.payload.operator,
      branch: event.payload.branch,
      sha: event.payload.sha,
      prNumber: event.payload.pr.number,
      prUrl: event.payload.pr.url,
      ...(event.payload.session !== undefined ? { session: event.payload.session } : {}),
      at: event.ts,
    })),
  }
}

function effectiveRollbackHold(upgrades: DispatchUpgradeState, dispatcher: DispatcherLiveness) {
  const run = dispatcher.holder ?? dispatcher.expiredHolder ?? dispatcher.latestRun
  const lineage = run && upgrades.lineages[run.run]
  return lineage ? upgrades.holds[lineage] : undefined
}

function formatRepositoryDispatcherIdentity(
  run: NonNullable<DispatcherLiveness['latestRun']>,
): string {
  return `${formatDispatcherIdentity(run)}; ${formatRuntimeIdentity(run.runtime)}`
}

function renderUpgradeOutcome(entry: UpgradeStatusEntry): string[] {
  const event = entry.outcome
  if (!event) return []
  const target = event.payload.target
  const type = `${event.type.slice('dispatcher.'.length)}${entry.superseded ? ' (superseded)' : ''}`
  return [
    `upgrade ${entry.run}: ${type}; ${target.mode} ${target.version ?? target.source}; source ${target.source}${target.sha ? ` at ${target.sha}` : ''}${event.type === 'dispatcher.upgrade-failed' ? `; ${event.payload.reason}` : ''}`,
  ]
}

function renderUpgradeStatus({ handoff, current, previous }: RepositoryUpgradeStatus): string[] {
  const resolved = current?.resolved
  return [
    ...(handoff
      ? [
          `handoff ${handoff.run} (${handoff.from}) → ${handoff.successor} (${handoff.to}): ${handoff.mode}; ${handoff.takenOver ? 'taken over' : 'awaiting takeover'}; draining ${
            Object.entries(handoff.draining)
              .map(([slug, instance]) => `${slug} (${instance})`)
              .join(', ') || 'none'
          }; deadline ${handoff.deadline ?? 'unknown'}`,
        ]
      : []),
    ...(current && resolved
      ? [
          `resolved target ${current.run}: ${resolved.mode}; base ${resolved.base ?? '-'}; source ${resolved.source}${resolved.sha ? ` at ${resolved.sha}` : ''}`,
        ]
      : []),
    ...(current ? renderUpgradeOutcome(current) : []),
    ...(previous ? renderUpgradeOutcome(previous) : []),
  ]
}

/** The latest bounded pass's per-place time and started/finished/carried
 * counts (#1495), falling back to legacy `counters.stages` for historical ticks. */
function passStagesStatus(
  tick: NonNullable<RepositoryStatus['dispatcher']['latestRun']>['lastTick'] | undefined,
): string[] {
  if (tick?.outcome !== 'completed') return []
  const places = tick.counters.places
  if (places !== undefined && places.length > 0) {
    const stop = placeDeadlineStopDetail(places)
    return [
      `last pass stages: ${formatPassPlaces(places)}${stop === undefined ? '' : `; stopped by the work deadline during ${stop}`}`,
    ]
  }
  const stages = tick.counters.stages
  if (stages === undefined || stages.length === 0) return []
  const stop = legacyDeadlineStopDetail(stages)
  return [
    `last pass stages: ${formatLegacyPassStages(stages)}${stop === undefined ? '' : `; stopped by the work deadline during ${stop}`}`,
  ]
}

/** The latest pass's janitor breakdown per operation (#1481). */
function passJanitorStatus(
  tick: NonNullable<RepositoryStatus['dispatcher']['latestRun']>['lastTick'] | undefined,
): string[] {
  const janitor = tick?.outcome === 'completed' ? tick.counters.janitor : undefined
  return janitor === undefined ? [] : [`last pass janitor: ${formatJanitorPass(janitor)}`]
}

function renderWebhookDelivery(delivery: WebhookDeliveryStatus | undefined): string[] {
  if (delivery === undefined) return []
  if (delivery.degraded === undefined)
    return [
      `webhook delivery: verified${delivery.lastDeliveryAt ? ` (last delivery ${delivery.lastDeliveryAt})` : ''}; forge safety poll on its interval`,
    ]
  const { since, until, unannounced } = delivery.degraded
  return [
    `webhook delivery: degraded since ${since} — ${unannounced.length} unannounced changes within 24h (${unannounced.map((change) => `${change.slug}: ${change.changes.join(', ')}`).join('; ')}); forge safety poll every pass until a delivery after ${until}`,
  ]
}

export function renderRepositoryStatus(status: RepositoryStatus): string[] {
  const tick = (
    status.dispatcher.holder ??
    status.dispatcher.expiredHolder ??
    status.dispatcher.latestRun
  )?.lastTick
  const requests = tick?.outcome === 'completed' ? tick.counters.forgeRequests : tick?.forgeRequests
  const hotspot = forgeHotspot(requests)
  const setting = (enabled: boolean): string => (enabled ? 'ON' : 'OFF')
  const active = status.ticketSourceDegradation
  return [
    ...Object.values(status.missingAccounts ?? {}).map(
      (account) => `Missing credentials: ${account.remedy} [${account.source}]`,
    ),
    status.operator.presence === 'unavailable'
      ? 'operator: unavailable (presence not loaded)'
      : status.operator.registrations.length
        ? `operator: present (${status.operator.registrations.length} registrations)`
        : 'operator: absent',
    ...(status.upgrades.lastRollback
      ? [
          `runtime rollback: ${status.upgrades.lastRollback.payload.failed.version} → ${status.upgrades.lastRollback.payload.restored.version}; ${status.upgrades.lastRollback.payload.reason}`,
        ]
      : []),
    ...(status.rollbackHold
      ? [
          `held runtime: ${status.rollbackHold.payload.failed.version}; target ${status.rollbackHold.payload.target.key}`,
        ]
      : []),
    ...renderUpgradeStatus(status.upgradeStatus),
    requests
      ? `forge requests: ${requests.total}${requests.restPrimary === undefined ? '' : `; REST primary ${requests.restPrimary}`}${requests.restNotModified === undefined ? '' : `; REST 304 ${requests.restNotModified}`}${requests.graphql === undefined ? '' : `; GraphQL ${requests.graphql}`} (${requests.unattributed} unattributed)${hotspot ? `; hotspot ${hotspot}` : ''}`
      : 'forge requests: unavailable',
    ...(status.forgeRateLimit?.limits ?? []).map(
      (limit) =>
        `forge rate limit ${limit.resource}: ${limit.remaining}/${limit.limit} remaining; resets ${limit.resetAt} (observed ${limit.observedAt})${limit.stale ? '; window since reset, current quota unknown' : ''}`,
    ),
    ...(status.forgeRateLimit?.paused
      ? [
          `forge landing/polling paused until ${status.forgeRateLimit.pausedUntil} (rate-limit cooldown)`,
        ]
      : []),
    ...(status.forgeDegradation
      ? [
          `forge ${status.forgeDegradation.forge}: degraded — ${status.forgeDegradation.message}; reset ${status.forgeDegradation.resetAt}`,
        ]
      : []),
    ...renderWebhookDelivery(status.webhookDelivery),
    ...(status.forgeCredentialLimits ?? []).map(
      (limit) =>
        `forge ${limit.forge}: ${limit.process} rate-limited (${limit.credential}${limit.missingCredential ? `: ${limit.missingCredential}` : ''}) until ${limit.resetAt}; dispatcher forge work is not paused`,
    ),
    ...(active === undefined
      ? []
      : [
          `ticket source ${active.source}: ${active.cause} (${active.operation}) — ${active.message}${'resetAt' in active ? `; reset ${active.resetAt}` : ''}`,
        ]),
    `repository: ${status.repo}`,
    ...(status.capacity
      ? [
          `capacity: ${status.capacity.occupied}/${status.capacity.configured}${status.capacity.waitingNodes?.length || status.capacity.waitingBuilds?.length || status.capacity.urgentClaims || status.capacity.highClaims || status.capacity.normalClaims || status.capacity.startRequests ? `; ${waitingExplanation(status.capacity, { requests: true })}` : ''}`,
        ]
      : []),
    ...(status.capacity?.slots ? [slotsStatusLine(status.capacity.slots)] : []),
    ...(status.capacity?.backpressure
      ? [backpressureStatusLine(status.capacity.backpressure)]
      : []),
    ...(status.warningLines ?? []),
    ...(status.hooks ?? []).map(renderHookStatus),
    `dispatcher: ${status.dispatcher.state}${status.dispatcher.holder ? ` — ${formatRepositoryDispatcherIdentity(status.dispatcher.holder)}` : ' — no dispatcher holds the repository'}`,
    ...(status.localOverrides
      ? [
          `dispatcher local overrides (${status.localOverrides.file}): ${status.localOverrides.settings.join(', ')}`,
        ]
      : []),
    ...(status.dispatcher.expiredHolder
      ? [
          `expired dispatcher: ${formatRepositoryDispatcherIdentity(status.dispatcher.expiredHolder)}`,
        ]
      : []),
    ...[status.dispatcher.holder ?? status.dispatcher.expiredHolder].flatMap((run) =>
      run
        ? [
            `last tick: ${run.lastTickAt ?? 'unknown'} (${run.lastTickAgeMs ?? 'unknown'}ms ago); ${JSON.stringify(run.lastTick)}`,
          ]
        : [],
    ),
    ...passStagesStatus(tick),
    ...passJanitorStatus(tick),
    ...(status.dispatcher.latestStoppedRun
      ? [
          `last dispatcher stop: ${status.dispatcher.latestStoppedRun.stoppedAt}; ${status.dispatcher.latestStoppedRun.stop?.outcome}; signal ${status.dispatcher.latestStoppedRun.stop?.signal ?? 'none'}`,
        ]
      : []),
    `intake: ${setting(status.intake)}`,
    `repository pause: ${setting(status.paused)}`,
    `default auto-merge: ${setting(status.defaultAutoMerge)}`,
    ...(status.ticketStarts?.pending ?? []).map(
      (entry) =>
        `start request ${entry.ticket.id} (${entry.priority}): pending since ${entry.requestedAt}${entry.by !== undefined ? ` (by ${entry.by})` : ''}`,
    ),
    ...(status.ticketStarts?.recent ?? []).map(
      (entry) =>
        `start request ${entry.ticket.id} (${entry.priority}): ${entry.outcome}${entry.slug !== undefined ? ` → build ${entry.slug}` : ''}${entry.detail !== undefined ? ` — ${entry.detail.replace(/\s+/g, ' ')}` : ''} (${entry.at})`,
    ),
    ...(status.ticketDiagnostics ?? []).map((line) => `queue: ${line}`),
    ...(status.dependencyDiagnostics ?? []).map((line) => `queue: ${line}`),
    ...status.sandboxes.map(
      (sandbox) =>
        `operator sandbox ${sandbox.environmentId} (${sandbox.provider}) — ${sandbox.state}${sandbox.failure !== undefined ? ` (${sandbox.failure.stage}: ${sandbox.failure.message.replace(/\s+/g, ' ')})` : ''}, idle since ${sandbox.lastEvidenceAt}`,
    ),
    ...status.publications.map(
      (publication) =>
        `publication by ${publication.operator} — ${publication.branch} at ${publication.sha.slice(0, 8)} → PR #${publication.prNumber} (${publication.prUrl})`,
    ),
  ]
}

/** One configured hook's delivery status, from its durable progress. */
export interface HookStatus {
  name: string
  command: string | null
  url: string | null
  lastSuccessAt: string | null
  /** Records queued (including one in flight) at the last progress write. */
  backlog: number
  caughtUp: boolean
  failing: { since: string; attempts: number; error: string; reported: boolean } | null
  updatedAt: string | null
}

/**
 * Hooks configured by the latest dispatcher run's effective config, each
 * with its progress artifact: one artifact read plus one per hook. Only the
 * `hooks` field is parsed, so unrelated drift never fails status.
 */
export async function readRepositoryHooks(
  store: BuildStore,
  repo: string,
  facts: RepositoryReadFacts,
): Promise<HookStatus[]> {
  const ref = facts.status?.effectiveConfig
  if (!ref) return []
  const artifact = await store.getRepoArtifact(repo, ref.kind, ref.rev)
  if (!artifact) return []
  let raw: unknown
  try {
    raw = (JSON.parse(new TextDecoder().decode(artifact.content)) as { hooks?: unknown }).hooks
  } catch {
    return []
  }
  const parsed = hooksSchema.safeParse(raw ?? {})
  if (!parsed.success) return []
  const hooks: HookStatus[] = []
  for (const [name, hook] of Object.entries(parsed.data)) {
    const progress = await readHookProgress(store, repo, name)
    const backlog = progress?.pending ?? 0
    hooks.push({
      name,
      command: hook.command ?? null,
      url: hook.url ?? null,
      lastSuccessAt: progress?.lastSuccessAt ?? null,
      backlog,
      caughtUp: backlog === 0 && progress?.failing === undefined,
      failing: progress?.failing ?? null,
      updatedAt: progress?.updatedAt ?? null,
    })
  }
  return hooks
}

export function renderHookStatus(hook: HookStatus): string {
  return `hook ${hook.name} — last delivered ${hook.lastSuccessAt ?? 'never'} — ${
    hook.backlog === 0 ? 'caught up' : `${hook.backlog} pending`
  }${hook.failing ? ` — failing since ${hook.failing.since}: ${hook.failing.error}` : ''}`
}

/** The held dispatcher's effective-config artifact: one artifact read when a
 * dispatcher holds the repository and recorded its configuration, else none. */
export async function readHeldEffectiveConfig(
  store: BuildStore,
  repo: string,
  facts: RepositoryReadFacts,
  dispatcher: DispatcherLiveness,
): Promise<RepositoryArtifact | undefined> {
  if (
    dispatcher.state === 'held' &&
    facts.status?.effectiveConfig &&
    facts.status.run === dispatcher.holder?.run
  ) {
    const ref = facts.status.effectiveConfig
    return (await store.getRepoArtifact(repo, ref.kind, ref.rev)) ?? undefined
  }
  return undefined
}

/** The local-override record an effective-config artifact's metadata carries;
 * anything malformed reads as none. */
export function localOverridesFromArtifact(
  artifact: Pick<RepositoryArtifact, 'meta'> | undefined,
): LocalOverrideRecord | undefined {
  const raw = artifact?.meta.metadata.localOverrides
  if (raw === null || typeof raw !== 'object' || Array.isArray(raw)) return undefined
  const { file, settings } = raw as { file?: unknown; settings?: unknown }
  if (typeof file !== 'string') return undefined
  if (!Array.isArray(settings) || !settings.every((entry) => typeof entry === 'string'))
    return undefined
  return { file, settings: [...settings] }
}

/** Capacity is optional when no held dispatcher has a retrievable configuration
 * (`artifact` comes from `readHeldEffectiveConfig`). */
/** Every reported build's slot state, grouped held, requested and none,
 * each group sorted by slug; `none` when no build is reported. Builds whose
 * state is unknown are not listed. */
function slotsStatusLine(slots: Record<string, SlotState>): string {
  const entries = Object.entries(slots).sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))
  const label = (slug: string, slot: SlotState) =>
    slot.state === 'requested'
      ? `${slug} (${slot.request}${slot.priority !== undefined ? `, ${slot.priority}` : ''})`
      : slug
  const clauses = (['held', 'requested', 'none'] as const).flatMap((state) => {
    const members = entries.filter(([, slot]) => slot.state === state)
    return members.length
      ? [`${state} ${members.map(([slug, slot]) => label(slug, slot)).join(', ')}`]
      : []
  })
  return `slots: ${clauses.length ? clauses.join('; ') : 'none'}`
}

export async function readRepositoryCapacity(
  store: BuildStore,
  repo: string,
  facts: RepositoryReadFacts,
  artifact: RepositoryArtifact | undefined,
  now: Date,
): Promise<DispatchCapacity | undefined> {
  if (!artifact) return undefined
  const config = configSchema.parse(
    normalizeEffectiveConfigArtifact(JSON.parse(new TextDecoder().decode(artifact.content))),
  )
  const builds: CapacityBuild[] = []
  // Only nonterminal builds hold capacity; the open listing never reads a
  // settled build, so this read stays flat as history accumulates.
  for (const { record, digest } of await store.listOpenBuilds(repo)) {
    if (digest.terminal) continue
    builds.push(capacityBuildFromFacts(record, (await readBuildFacts(store, record.slug)).value))
  }
  return dispatchCapacity(builds, config.capacity, now, {
    claims: claimDemand(facts),
    startRequests: startClaimDemand(facts),
    openPrs: { policy: config.policy, engaged: facts.openPrBackpressure !== undefined },
  })
}

/**
 * `ab repository status` — read the durable dispatcher controls without
 * creating a repository stream or starting any dispatcher work.
 */
export async function abRepositoryStatus(opts: RepositoryStatusOpts): Promise<void> {
  await withSessionlessStore(opts, async ({ store, repo }) => {
    // A fresh store has no repository row. Do not call ensureRepo: this query's
    // empty-stream defaults must remain a genuinely read-only operation.
    const observedAt = opts.now?.() ?? new Date()
    const { dispatcher } = await readDispatcherLiveness(store, repo, observedAt)
    const facts = (await readRepositoryFacts(store, repo)).value
    const status = repositoryStatusFromFacts(repo, facts, dispatcher, observedAt)
    status.operator = {
      presence: 'loaded',
      registrations: (await store.listOperatorPresence(repo))
        .map((row) => ({
          ...row,
          heartbeatAgeMs: Math.max(0, observedAt.getTime() - Date.parse(row.heartbeatAt)),
        }))
        .filter((row) => row.heartbeatAgeMs < OPERATOR_PRESENCE_TTL_MS),
    }
    const held = await readHeldEffectiveConfig(store, repo, facts, dispatcher)
    const capacity = await readRepositoryCapacity(store, repo, facts, held, observedAt)
    if (capacity) status.capacity = capacity
    const localOverrides = localOverridesFromArtifact(held)
    if (localOverrides) status.localOverrides = localOverrides
    status.hooks = await readRepositoryHooks(store, repo, facts)
    if (opts.json === true) {
      opts.stdout(JSON.stringify(status, null, 2))
      return
    }
    for (const line of renderRepositoryStatus(status)) opts.stdout(line)
  })
}
