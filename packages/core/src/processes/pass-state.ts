/**
 * Janitor visit selection and the dispatcher's one pass-state fact (#1493,
 * #1495, RFC 0008 §5.4–§5.5, §8). Pure: no IO, no clock. The dispatcher reads
 * the recorded `dispatcher.pass-state` from reduced repository facts, the wake
 * head, wake feed and due builds from the store, and asks this module which
 * builds Place 5 (`woken`) and Place 6 (`due`) visit this pass and which
 * unified pending state the next pass inherits.
 *
 * Place 5 (`woken`) visits previously carried `placePending.woken` builds
 * first, then newly woken builds and fanned-out `nodeTargets` ordered by build
 * priority (`urgent → high → normal → low`, preserving wake order within each
 * priority tier). Place 6
 * (`due`) visits previously carried `pending` builds, due builds, forge safety
 * polls, an owed full-pass or backstop sweep, and unfinished `retry` visits
 * last. Nothing a pass selected and did not finish is ever dropped.
 */
import {
  MAX_DEFERRED_WORK,
  MAX_PASS_STATE_PENDING,
  type RepositoryEventPayload,
  type deferredWorkSchema,
} from '../events/repository'
import type { z } from 'zod'
import { priorityRank } from '../ports/tickets/priority'
import type { BuildDigest } from '../store/types'

/** The `dispatcher.pass-state` payload. */
export type PassState = RepositoryEventPayload<'dispatcher.pass-state'>
/** Legacy deferred-work payload (replay/migration only). */
export type DeferredWork = z.infer<typeof deferredWorkSchema>
/** Per-place pending work cut by a place limit or work deadline (#1495). */
export type PlacePending = NonNullable<PassState['placePending']>
export type StoreSettlementPending = NonNullable<PlacePending['storeSettlement']>[number]
export type ContinuationPending = NonNullable<PlacePending['continuations']>[number]
export type SettlementPending = NonNullable<PlacePending['settlement']>[number]
/** An owed sweep: every work build whose slug sorts after `after`. */
export type OwedSweep = NonNullable<PassState['sweep']>
/** The hosted identity-coverage key (#1520): the configured ticket source
 * and the recorded migration count. Undefined for a non-hosted source. */
export type IdentityKey = { source: string; migrations: number }

/** Whether the recorded state holds hosted identity coverage for `key`: one
 * drained janitor sweep projected every open hosted build's identity under
 * this source and these migrations, and wake continuity held since. */
export function identityCovered(state: PassState | undefined, key: IdentityKey): boolean {
  const identity = state?.identity
  return (
    identity?.covered === true &&
    identity.source === key.source &&
    identity.migrations === key.migrations
  )
}

const sameIdentityKey = (state: PassState | undefined, key: IdentityKey) =>
  state?.identity?.source === key.source && state.identity.migrations === key.migrations

/** How often the dispatcher pings the hosted webhook (SPEC §8.10). */
export const WEBHOOK_PING_INTERVAL_MS = 24 * 60 * 60 * 1000

/** Whether a webhook ping is due: no reservation recorded (or an unparsable
 * one), the latest at least a day old, or more than a day in the future
 * (clock skew). */
export function webhookPingDue(reservedAt: string | undefined, now: number): boolean {
  if (reservedAt === undefined) return true
  const at = Date.parse(reservedAt)
  if (!Number.isFinite(at)) return true
  return now - at >= WEBHOOK_PING_INTERVAL_MS || at - now > WEBHOOK_PING_INTERVAL_MS
}

/** A build that waits on the forge: an open PR, or a target that can move.
 * Every open build's janitor visit observes its target, distance and PR, and
 * the digest cannot tell a queued build from a running one, so every
 * nonterminal build qualifies. */
export function waitsOnForge(digest: Pick<BuildDigest, 'terminal'>): boolean {
  return digest.terminal === undefined
}

/** What the wake reads answered this pass. `builds` is the wake feed past the
 * recorded watermark, in feed order (empty when the head had not moved or no
 * feed was read); `position` the watermark the pass may commit. */
export type JanitorWake =
  | { head: string; builds: readonly string[]; position: string }
  | 'unavailable'

export interface JanitorSelectionInput {
  /** The recorded state; undefined when no pass recorded one. */
  previous?: PassState
  wake: JanitorWake
  /** The latest repository wake fact's seq. */
  repositoryWakeSeq?: number
  now: number
  backstopMs: number
  safetyIntervalMs: number
  /** The janitor's work entries, in listing order. */
  entries: readonly { slug: string; digest: Pick<BuildDigest, 'terminal' | 'priority'> }[]
  /** Node targets of every listed build, for fan-out from woken children. */
  nodeTargets: (slug: string) => readonly string[]
  /** Builds due by now, in the due answer's order. */
  due: readonly string[]
  /** The hosted identity-coverage key; undefined for a non-hosted source. */
  identity?: IdentityKey
}

export interface JanitorSelection {
  /** Builds Place 5 (`woken`) visits: previously carried `placePending.woken`
   * first, then newly woken + fanned-out `nodeTargets` by priority (preserving
   * wake order within each priority tier). */
  wokenOrder: string[]
  /** Slugs in `wokenOrder` that came from the previous pass's carried
   * `placePending.woken` prefix (always served before fresh wakes). */
  carriedWoken: ReadonlySet<string>
  /** Builds Place 6 (`due`) visits: previously carried `pending`, due, safety,
   * sweep/degraded expansion, then `retry` last; deduplicated against `wokenOrder`. */
  dueOrder: string[]
  /** Combined serving order (`[...wokenOrder, ...dueOrder]`), used by unbounded
   * passes and identity checks. */
  order: string[]
  /** A full pass: a sweep over every work build is newly owed. */
  full: boolean
  /** The backstop came due this pass. */
  backstop: boolean
  /** The wake reads failed: every work entry is selected, and the watermark
   * stays where it was. */
  degraded: boolean
  /** The sweep this pass serves, owed before or newly. */
  sweep?: OwedSweep
  /** The sweep's expansion: work entries past `sweep.after`, in slug order. */
  expansion: string[]
  /** Selected builds the sweep or the degraded expansion alone selected. */
  sweepOnly: ReadonlySet<string>
  /** Builds selected for their forge safety poll. */
  safety: string[]
  /** Selected builds the safety poll alone selected (an owed sweep may also
   * cover them): not pending, retried, woken, fanned out or due. Only their
   * visits are checked for unannounced forge changes (#1509). */
  safetyOnly: ReadonlySet<string>
  nextWatermark?: string
  nextBackstopAt?: string
  nextRepositoryWakeSeq?: number
  /** No wake can have been missed since the recorded state: the watermark
   * was present and the head had not regressed below it (a degraded read
   * keeps the watermark, so it keeps continuity too). Repository wakes and
   * backstops keep it. */
  continuity: boolean
}

const bySlug = (a: string, b: string) => (a < b ? -1 : a > b ? 1 : 0)

/** Which builds Place 5 (`woken`) and Place 6 (`due`) visit this pass, and in
 * which order:
 * - `wokenOrder`: carried `placePending.woken` first, then newly woken and
 *   fanned-out `nodeTargets` sorted by priority (`urgent → high → normal → low`,
 *   preserving wake order within each priority tier), excluding builds in
 *   `retry`.
 * - `dueOrder`: carried `pending`, due, safety polls, sweep/degraded expansion,
 *   then `retry` last, deduplicated against `wokenOrder`. */
export function planJanitorSelection(input: JanitorSelectionInput): JanitorSelection {
  const { previous, wake } = input
  const degraded = wake === 'unavailable'
  const priorSeq = previous?.repositoryWakeSeq ?? -1
  const repositoryWoke = (input.repositoryWakeSeq ?? -1) > priorSeq
  const full =
    !degraded &&
    (previous?.watermark === undefined ||
      BigInt(wake.head) < BigInt(previous.watermark) ||
      repositoryWoke)
  const backstopAt =
    previous?.backstopAt === undefined ? undefined : Date.parse(previous.backstopAt)
  const backstop =
    backstopAt === undefined ||
    Number.isNaN(backstopAt) ||
    input.now - backstopAt >= input.backstopMs
  // Hosted identity coverage (#1520) is earned only by a sweep drained under
  // the current key: without it, a fresh sweep is owed. A sweep owed under
  // another key (or by a writer that recorded none) restarts.
  const uncovered = input.identity !== undefined && !identityCovered(previous, input.identity)
  const restart =
    uncovered && (previous?.sweep === undefined || !sameIdentityKey(previous, input.identity!))
  const sweep: OwedSweep | undefined = full || backstop || restart ? {} : previous?.sweep
  const continuity =
    degraded ||
    (previous?.watermark !== undefined && BigInt(wake.head) >= BigInt(previous.watermark))
  const work = new Map(input.entries.map((entry) => [entry.slug, entry.digest]))
  const sorted = [...work.keys()].sort(bySlug)
  const after = sweep?.after
  const expansion =
    sweep === undefined ? [] : sorted.filter((slug) => after === undefined || slug > after)
  const woken = degraded ? [] : wake.builds
  const fanOut: string[] = []
  for (const slug of woken) for (const node of input.nodeTargets(slug)) fanOut.push(node)
  const safetyDue = new Map((previous?.safetyPolls ?? []).map(({ slug, at }) => [slug, at]))
  const safety = sorted.filter((slug) => {
    if (!waitsOnForge(work.get(slug)!)) return false
    if (input.safetyIntervalMs <= 0) return true
    const at = safetyDue.get(slug)
    return at === undefined || Date.parse(at) <= input.now
  })
  const retry = previous?.retry ?? []
  const tail = new Set(retry)
  const seen = new Set<string>()
  const wokenOrder: string[] = []
  const dueOrder: string[] = []

  // Place 5 (`woken`): previously carried woken builds first, then newly woken
  // + fanned-out nodes sorted by build priority (preserving wake arrival order
  // within each priority tier).
  const addWoken = (slugs: readonly string[]) => {
    for (const slug of slugs) {
      if (seen.has(slug) || !work.has(slug) || tail.has(slug)) continue
      seen.add(slug)
      wokenOrder.push(slug)
    }
  }
  const carriedWoken = previous?.placePending?.woken ?? []
  addWoken(carriedWoken)
  const carriedWokenSet = new Set(wokenOrder)
  const freshWoken = [...new Set([...woken, ...fanOut])]
    .filter((slug) => !seen.has(slug) && work.has(slug) && !tail.has(slug))
    .sort(
      (a, b) =>
        priorityRank(work.get(a)?.priority ?? 'normal') -
        priorityRank(work.get(b)?.priority ?? 'normal'),
    )
  addWoken(freshWoken)

  // Place 6 (`due`): previously carried pending, due, safety polls, sweep/degraded
  // expansion, then unfinished retries last.
  const addDue = (slugs: readonly string[], last = false) => {
    for (const slug of slugs) {
      if (seen.has(slug) || !work.has(slug) || (tail.has(slug) && !last)) continue
      seen.add(slug)
      dueOrder.push(slug)
    }
  }
  addDue(previous?.pending ?? [])
  addDue(input.due)
  addDue(safety)
  const beforeSweep = new Set(seen)
  addDue(expansion)
  if (degraded) addDue(sorted)
  const sweepOnly = new Set(dueOrder.filter((slug) => !beforeSweep.has(slug)))
  addDue(retry, true)

  const order = [...wokenOrder, ...dueOrder]
  const otherwise = new Set([
    ...carriedWoken,
    ...(previous?.pending ?? []),
    ...retry,
    ...woken,
    ...fanOut,
    ...input.due,
  ])
  const safetyOnly = new Set(safety.filter((slug) => seen.has(slug) && !otherwise.has(slug)))
  return {
    wokenOrder,
    carriedWoken: carriedWokenSet,
    dueOrder,
    order,
    full,
    backstop,
    degraded,
    ...(sweep !== undefined ? { sweep } : {}),
    expansion,
    sweepOnly,
    safety,
    safetyOnly,
    continuity,
    ...(degraded
      ? {}
      : {
          nextWatermark: wake.position,
          ...(input.repositoryWakeSeq !== undefined
            ? { nextRepositoryWakeSeq: input.repositoryWakeSeq }
            : {}),
        }),
    ...(full || backstop ? { nextBackstopAt: new Date(input.now).toISOString() } : {}),
  }
}

export interface PassOutcome {
  previous?: PassState
  /** This pass's selection; undefined when neither woken nor due planned. */
  plan?: JanitorSelection
  /** Whether the janitor selection ran (Place 5/6 or unbounded janitor): only
   * then does the pass commit its watermark, sweep, backstop, woken and due pending. */
  janitorStarted: boolean
  /** Selected builds whose visit finished this pass. */
  finished: ReadonlySet<string>
  /** Selected builds whose visit started this pass, finished or not. An
   * unfinished one is owed through `retry`, served last in Place 6 next pass. */
  started?: ReadonlySet<string>
  now: number
  safetyIntervalMs: number
  /** Work entries that wait on the forge this pass. */
  forgeWaiting: ReadonlySet<string>
  /** Entries actually resolved this pass; absent identities remain unknown. */
  observed?: ReadonlySet<string>
  /** Each visit's start position this pass: the build's `lastSeq` when its
   * visit first read its facts, keyed by slug (#1509). */
  visitCursors?: ReadonlyMap<string, number>
  /** Per-place pending items for places 1–5 (`woken` is merged with unstarted `plan.wokenOrder`). */
  placePending?: PlacePending
  /** Ticket-wait scan timestamp, when open ticket waits exist. */
  waitsCheckedAt?: string
  /** Carried ticket-preparation attempts. */
  tickets?: PassState['tickets']
  /** Carried parked admissions. */
  parked?: PassState['parked']
  /** Carried start requests. */
  starts?: PassState['starts']
  /** The hosted identity-coverage key this pass ran under; undefined for a
   * non-hosted source, which records no coverage. */
  identity?: IdentityKey
}

/** The state the next pass inherits. Without a janitor plan it keeps the
 * recorded watermark, backstop, sweep, pending, retry and `placePending.woken`
 * and updates the other per-place pending lists and carries. Otherwise
 * unstarted `wokenOrder` stays in `placePending.woken`, unstarted `dueOrder`
 * (less what the remaining sweep covers) stays in `pending`, started-unfinished
 * visits stay in `retry`, and the sweep advances over its reached prefix. */
export function nextPassState(outcome: PassOutcome): PassState {
  const { previous, plan } = outcome
  if (!outcome.janitorStarted || plan === undefined) {
    const prevWoken = previous?.placePending?.woken
    const extraWoken = outcome.placePending?.woken
    const woken =
      prevWoken !== undefined || extraWoken !== undefined
        ? [...new Set([...(prevWoken ?? []), ...(extraWoken ?? [])])].slice(
            0,
            MAX_PASS_STATE_PENDING,
          )
        : undefined
    return canonicalPassState({
      ...(previous?.watermark !== undefined ? { watermark: previous.watermark } : {}),
      ...(previous?.repositoryWakeSeq !== undefined
        ? { repositoryWakeSeq: previous.repositoryWakeSeq }
        : {}),
      ...(previous?.backstopAt !== undefined ? { backstopAt: previous.backstopAt } : {}),
      ...(outcome.waitsCheckedAt !== undefined ? { waitsCheckedAt: outcome.waitsCheckedAt } : {}),
      pending: [...(previous?.pending ?? [])],
      ...(previous?.retry !== undefined ? { retry: [...previous.retry] } : {}),
      ...(previous?.sweep !== undefined ? { sweep: { ...previous.sweep } } : {}),
      ...(previous?.safetyPolls !== undefined ? { safetyPolls: previous.safetyPolls } : {}),
      placePending: {
        ...outcome.placePending,
        ...(woken !== undefined && woken.length > 0 ? { woken } : {}),
      },
      ...(outcome.tickets !== undefined ? { tickets: outcome.tickets } : {}),
      ...(outcome.parked !== undefined ? { parked: outcome.parked } : {}),
      ...(outcome.starts !== undefined ? { starts: outcome.starts } : {}),
      ...(outcome.identity !== undefined && previous?.identity !== undefined
        ? { identity: previous.identity }
        : {}),
    })
  }
  const started = outcome.started ?? new Set<string>()
  const retried = (slug: string) => started.has(slug) && !outcome.finished.has(slug)
  let sweep: OwedSweep | undefined = plan.sweep
  let drained = false
  if (sweep !== undefined) {
    let last: string | undefined
    let reachedAll = true
    for (const slug of plan.expansion) {
      if (!outcome.finished.has(slug) && !retried(slug)) {
        reachedAll = false
        break
      }
      last = slug
    }
    if (reachedAll) {
      sweep = undefined
      drained = true
    } else if (last !== undefined) sweep = { after: last }
  }
  const covered = (slug: string) =>
    sweep !== undefined && (sweep.after === undefined || slug > sweep.after)

  let wokenPending = [
    ...new Set([
      ...plan.wokenOrder.filter((slug) => !outcome.finished.has(slug) && !retried(slug)),
      ...(outcome.placePending?.woken ?? []).filter(
        (slug) => !outcome.finished.has(slug) && !retried(slug),
      ),
    ]),
  ]
  const wokenSet = new Set(wokenPending)
  let pending = plan.dueOrder.filter(
    (slug) =>
      !outcome.finished.has(slug) &&
      !retried(slug) &&
      !wokenSet.has(slug) &&
      !(plan.sweepOnly.has(slug) && covered(slug)),
  )
  let retry = [...new Set(plan.order.filter(retried))]
  let overflow = false
  if (
    wokenPending.length > MAX_PASS_STATE_PENDING ||
    pending.length > MAX_PASS_STATE_PENDING ||
    retry.length > MAX_PASS_STATE_PENDING
  ) {
    overflow = true
    sweep = {}
    wokenPending = wokenPending.slice(0, MAX_PASS_STATE_PENDING)
    pending = pending.slice(0, MAX_PASS_STATE_PENDING)
    retry = retry.slice(0, MAX_PASS_STATE_PENDING)
  }

  let safetyPolls: PassState['safetyPolls']
  {
    type Poll = NonNullable<PassState['safetyPolls']>[number]
    const polls = new Map((previous?.safetyPolls ?? []).map((poll) => [poll.slug, { ...poll }]))
    const next = new Date(outcome.now + outcome.safetyIntervalMs).toISOString()
    for (const slug of plan.safety)
      if (outcome.finished.has(slug) && outcome.safetyIntervalMs > 0)
        polls.set(slug, { ...polls.get(slug), slug, at: next })
    for (const [slug, seq] of outcome.visitCursors ?? []) {
      if (!outcome.finished.has(slug) || !outcome.forgeWaiting.has(slug)) continue
      const poll: Poll = polls.get(slug) ?? { slug, at: next }
      polls.set(slug, outcome.safetyIntervalMs > 0 ? { ...poll, seq } : { slug, at: poll.at })
    }
    for (const slug of outcome.forgeWaiting)
      if (!polls.has(slug)) polls.set(slug, { slug, at: next })
    safetyPolls = [...polls.values()]
      .filter(
        ({ slug }) =>
          outcome.forgeWaiting.has(slug) ||
          (outcome.observed !== undefined && !outcome.observed.has(slug)),
      )
      .sort((a, b) => bySlug(a.slug, b.slug))
    if (safetyPolls.length > MAX_PASS_STATE_PENDING) {
      overflow = true
      sweep = {}
      safetyPolls = safetyPolls.slice(0, MAX_PASS_STATE_PENDING)
    }
  }
  const watermark = plan.nextWatermark ?? previous?.watermark
  const repositoryWakeSeq = plan.nextRepositoryWakeSeq ?? previous?.repositoryWakeSeq
  const backstopAt = plan.nextBackstopAt ?? previous?.backstopAt
  const key = outcome.identity
  const identityHeld =
    key !== undefined &&
    !overflow &&
    ((identityCovered(previous, key) && plan.continuity) || drained)
  const placePending: PlacePending = {
    ...(outcome.placePending?.storeSettlement !== undefined
      ? { storeSettlement: outcome.placePending.storeSettlement }
      : {}),
    ...(outcome.placePending?.continuations !== undefined
      ? { continuations: outcome.placePending.continuations }
      : {}),
    ...(outcome.placePending?.settlement !== undefined
      ? { settlement: outcome.placePending.settlement }
      : {}),
    ...(outcome.placePending?.waits !== undefined ? { waits: outcome.placePending.waits } : {}),
    ...(wokenPending.length > 0 ? { woken: wokenPending } : {}),
  }
  return canonicalPassState({
    ...(watermark !== undefined ? { watermark } : {}),
    ...(repositoryWakeSeq !== undefined ? { repositoryWakeSeq } : {}),
    ...(backstopAt !== undefined ? { backstopAt } : {}),
    ...(outcome.waitsCheckedAt !== undefined ? { waitsCheckedAt: outcome.waitsCheckedAt } : {}),
    pending,
    ...(retry.length > 0 ? { retry } : {}),
    ...(sweep !== undefined ? { sweep } : {}),
    ...(safetyPolls !== undefined && safetyPolls.length > 0 ? { safetyPolls } : {}),
    ...(Object.keys(placePending).length > 0 ? { placePending } : {}),
    ...(outcome.tickets !== undefined ? { tickets: outcome.tickets } : {}),
    ...(outcome.parked !== undefined ? { parked: outcome.parked } : {}),
    ...(outcome.starts !== undefined ? { starts: outcome.starts } : {}),
    ...(key !== undefined
      ? { identity: { ...key, ...(identityHeld ? { covered: true as const } : {}) } }
      : {}),
  })
}

function migrateLegacyDeferred(legacy?: Partial<DeferredWork>): {
  storeSettlement: StoreSettlementPending[]
  continuations: ContinuationPending[]
  tickets?: PassState['tickets']
  parked?: PassState['parked']
  starts?: PassState['starts']
} {
  const storeSettlement: StoreSettlementPending[] = []
  const continuations: ContinuationPending[] = []
  for (const entry of legacy?.builds ?? []) {
    if (entry.step === 'launch' && entry.instance !== undefined) {
      storeSettlement.push({ slug: entry.slug, instance: entry.instance })
    } else {
      continuations.push({
        slug: entry.slug,
        step: entry.step,
        ...(entry.instance !== undefined ? { instance: entry.instance } : {}),
      })
    }
  }
  return {
    storeSettlement,
    continuations,
    ...(legacy?.tickets !== undefined && legacy.tickets.length > 0
      ? { tickets: legacy.tickets }
      : {}),
    ...(legacy?.parked !== undefined ? { parked: legacy.parked } : {}),
    ...(legacy?.starts !== undefined && legacy.starts.length > 0 ? { starts: legacy.starts } : {}),
  }
}

function migrateLegacyOwed(owed?: PassState['owed']): {
  settlement: SettlementPending[]
  pending: string[]
} {
  if (owed === undefined) return { settlement: [], pending: [] }
  const settlement: SettlementPending[] = [
    ...(owed.executions ?? []).map((id) => ({ kind: 'execution' as const, id })),
    ...(owed.harvest ?? []).map((id) => ({ kind: 'harvest' as const, id })),
    ...(owed.sandboxes ?? []).map((id) => ({ kind: 'sandbox' as const, id })),
    ...(owed.handbacks ?? []).map((id) => ({ kind: 'handback' as const, id })),
  ]
  const pending = [...(owed.dispatches ?? []), ...(owed.resume ?? []), ...(owed.sweep ?? [])]
  return { settlement, pending }
}

/** The carries an upgrade inherits from legacy facts, once, with no watermark:
 * the first pass that records a pass state is a full pass. Retired cursors are
 * dropped. */
export function seedPassState(facts: {
  deferredWork?: Partial<DeferredWork> & { seq?: number }
  passCursors?: { cursors: Partial<Record<string, string>> }
}): PassState {
  const migrated = migrateLegacyDeferred(facts.deferredWork)
  return canonicalPassState({
    pending: [],
    placePending: {
      ...(migrated.storeSettlement.length > 0 ? { storeSettlement: migrated.storeSettlement } : {}),
      ...(migrated.continuations.length > 0 ? { continuations: migrated.continuations } : {}),
    },
    ...(migrated.tickets !== undefined ? { tickets: migrated.tickets } : {}),
    ...(migrated.parked !== undefined ? { parked: migrated.parked } : {}),
    ...(migrated.starts !== undefined ? { starts: migrated.starts } : {}),
  })
}

/** The state a pass starts from: the recorded one (migrating any legacy
 * `deferred`/`owed` fields into unified `placePending`/top-level carries and
 * dropping retired `cursors`), or one seeded from legacy `dispatcher.work-deferred`.
 * A legacy carry fact newer than the recorded state (an older generation ran
 * after it, as on a rollback) replaces the migrated carries. */
export function loadedPassState(facts: {
  passState?: PassState & { seq: number }
  deferredWork?: Partial<DeferredWork> & { seq: number }
  passCursors?: { seq: number; cursors: Partial<Record<string, string>> }
}): PassState {
  const recorded = facts.passState
  if (recorded === undefined) return seedPassState(facts)
  const newerLegacy = (facts.deferredWork?.seq ?? -1) > recorded.seq
  const deferredSource = newerLegacy ? facts.deferredWork : recorded.deferred
  const migratedDeferred =
    deferredSource !== undefined ? migrateLegacyDeferred(deferredSource) : undefined
  const migratedOwed = migrateLegacyOwed(recorded.owed)

  const storeSettlement = dedupeBy(
    [
      ...(recorded.placePending?.storeSettlement ?? []),
      ...(migratedDeferred?.storeSettlement ?? []),
    ],
    (item) => `${item.slug}\u0000${item.instance ?? ''}`,
  ).slice(0, MAX_DEFERRED_WORK)
  const continuations = dedupeBy(
    [...(recorded.placePending?.continuations ?? []), ...(migratedDeferred?.continuations ?? [])],
    (item) => item.slug,
  ).slice(0, MAX_DEFERRED_WORK)
  const settlement = dedupeBy(
    [...(recorded.placePending?.settlement ?? []), ...migratedOwed.settlement],
    (item) => `${item.kind}\u0000${item.id}`,
  ).slice(0, MAX_PASS_STATE_PENDING)
  const pending = [...new Set([...recorded.pending, ...migratedOwed.pending])].slice(
    0,
    MAX_PASS_STATE_PENDING,
  )
  const tickets = newerLegacy
    ? migratedDeferred?.tickets
    : (recorded.tickets ?? migratedDeferred?.tickets)
  const parked = newerLegacy
    ? migratedDeferred?.parked
    : (recorded.parked ?? migratedDeferred?.parked)
  const starts = newerLegacy
    ? migratedDeferred?.starts
    : (recorded.starts ?? migratedDeferred?.starts)

  return canonicalPassState({
    ...recorded,
    pending,
    placePending: {
      ...(storeSettlement.length > 0 ? { storeSettlement } : {}),
      ...(continuations.length > 0 ? { continuations } : {}),
      ...(settlement.length > 0 ? { settlement } : {}),
      ...(recorded.placePending?.waits !== undefined ? { waits: recorded.placePending.waits } : {}),
      ...(recorded.placePending?.woken !== undefined ? { woken: recorded.placePending.woken } : {}),
    },
    ...(tickets !== undefined ? { tickets } : {}),
    ...(parked !== undefined ? { parked } : {}),
    ...(starts !== undefined ? { starts } : {}),
  })
}

function dedupeBy<T>(items: readonly T[], key: (item: T) => string): T[] {
  const seen = new Set<string>()
  const out: T[] = []
  for (const item of items) {
    const id = key(item)
    if (seen.has(id)) continue
    seen.add(id)
    out.push(item)
  }
  return out
}

/** The canonical payload with a fixed key order and no undefined members, so
 * two equal states serialize identically. A reduced fact's `seq` is dropped,
 * and retired `deferred`, `cursors` and `owed` are never emitted. */
export function canonicalPassState(state: PassState & { seq?: number }): PassState {
  const rawPlace = state.placePending
  const placePending: PlacePending = {}
  if (rawPlace?.storeSettlement !== undefined && rawPlace.storeSettlement.length > 0)
    placePending.storeSettlement = rawPlace.storeSettlement.map(({ slug, instance }) => ({
      slug,
      ...(instance !== undefined ? { instance } : {}),
    }))
  if (rawPlace?.continuations !== undefined && rawPlace.continuations.length > 0)
    placePending.continuations = rawPlace.continuations.map(({ slug, step, instance }) => ({
      slug,
      ...(step !== undefined ? { step } : {}),
      ...(instance !== undefined ? { instance } : {}),
    }))
  if (rawPlace?.settlement !== undefined && rawPlace.settlement.length > 0)
    placePending.settlement = rawPlace.settlement.map(({ kind, id, step }) => ({
      kind,
      id,
      ...(step !== undefined ? { step } : {}),
    }))
  if (rawPlace?.waits !== undefined && rawPlace.waits.length > 0)
    placePending.waits = [...rawPlace.waits]
  if (rawPlace?.woken !== undefined && rawPlace.woken.length > 0)
    placePending.woken = [...rawPlace.woken]

  return {
    ...(state.watermark !== undefined ? { watermark: state.watermark } : {}),
    ...(state.repositoryWakeSeq !== undefined
      ? { repositoryWakeSeq: state.repositoryWakeSeq }
      : {}),
    ...(state.backstopAt !== undefined ? { backstopAt: state.backstopAt } : {}),
    ...(state.waitsCheckedAt !== undefined ? { waitsCheckedAt: state.waitsCheckedAt } : {}),
    pending: [...state.pending],
    ...(state.retry !== undefined && state.retry.length > 0 ? { retry: [...state.retry] } : {}),
    ...(state.sweep !== undefined
      ? { sweep: state.sweep.after !== undefined ? { after: state.sweep.after } : {} }
      : {}),
    ...(state.safetyPolls !== undefined && state.safetyPolls.length > 0
      ? {
          safetyPolls: state.safetyPolls.map(({ slug, at, seq }) => ({
            slug,
            at,
            ...(seq !== undefined ? { seq } : {}),
          })),
        }
      : {}),
    ...(Object.keys(placePending).length > 0 ? { placePending } : {}),
    ...(state.tickets !== undefined && state.tickets.length > 0
      ? { tickets: state.tickets.map(({ ticket, attempt }) => ({ ticket, attempt })) }
      : {}),
    ...(state.parked !== undefined ? { parked: structuredClone(state.parked) } : {}),
    ...(state.starts !== undefined && state.starts.length > 0 ? { starts: [...state.starts] } : {}),
    ...(state.identity !== undefined
      ? {
          identity: {
            source: state.identity.source,
            migrations: state.identity.migrations,
            ...(state.identity.covered === true ? { covered: true as const } : {}),
          },
        }
      : {}),
  }
}

/** Where `slug`'s latest finished janitor visit started, as the recorded
 * state names it; undefined when unknown (#1509). */
export function previousVisitSeq(state: PassState, slug: string): number | undefined {
  return state.safetyPolls?.find((poll) => poll.slug === slug)?.seq
}

/** Whether two states record the same thing, whatever their key order (a
 * JSON store may reorder object keys). Any retired `deferred`, `cursors`, or
 * `owed` key still recorded counts as a difference, so the next write clears
 * it once. */
export function passStateEqual(a: PassState | undefined, b: PassState | undefined): boolean {
  if (a === undefined || b === undefined) return a === b
  return (
    stableJson(canonicalPassState(a)) === stableJson(canonicalPassState(b)) &&
    stableJson(legacyFields(a)) === stableJson(legacyFields(b))
  )
}

function legacyFields(state: PassState): Record<string, unknown> {
  return {
    ...(state.deferred !== undefined ? { deferred: state.deferred } : {}),
    ...(state.cursors !== undefined ? { cursors: state.cursors } : {}),
    ...(state.owed !== undefined ? { owed: state.owed } : {}),
  }
}

function stableJson(value: unknown): string {
  if (Array.isArray(value)) return `[${value.map(stableJson).join(',')}]`
  if (value !== null && typeof value === 'object')
    return `{${Object.keys(value)
      .filter((key) => (value as Record<string, unknown>)[key] !== undefined)
      .sort()
      .map((key) => `${JSON.stringify(key)}:${stableJson((value as Record<string, unknown>)[key])}`)
      .join(',')}}`
  return JSON.stringify(value)
}
