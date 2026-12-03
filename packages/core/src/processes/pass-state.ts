/**
 * Janitor visit selection and the dispatcher's one pass-state fact (#1493,
 * RFC 0008 §5.4–§5.5). Pure: no IO, no clock. The dispatcher reads the
 * recorded `dispatcher.pass-state` from reduced repository facts, the wake
 * head, wake feed and due builds from the store, and asks this module which
 * builds the janitor visits this pass and which state the next pass inherits.
 *
 * The janitor visits exactly the union of the visits an earlier pass owed
 * (`pending`, and `retry`, served last), the builds woken past the watermark,
 * the integration nodes a woken child targets, an owed sweep over every work
 * build, the builds due by now, and the builds that wait on the forge whose
 * safety poll is due, kept only where the build is still a janitor work
 * entry. Nothing a pass selected and did not finish is ever dropped: it stays
 * in `pending` (in `retry` when its visit started), or in the owed sweep's
 * range when the sweep alone selected it, and a list past its cap becomes an
 * owed full sweep.
 */
import {
  MAX_PASS_STATE_PENDING,
  OWED_PASS_PARTS,
  type RepositoryEventPayload,
  type deferredWorkSchema,
} from '../events/repository'
import type { z } from 'zod'
import type { BuildDigest } from '../store/types'

/** The `dispatcher.pass-state` payload. */
export type PassState = RepositoryEventPayload<'dispatcher.pass-state'>
/** The rehomed deferred-work carries. */
export type DeferredWork = z.infer<typeof deferredWorkSchema>
/** The remaining rotated loops' positions. */
export type PassStateCursors = PassState['cursors']
/** An owed sweep: every work build whose slug sorts after `after`. */
export type OwedSweep = NonNullable<PassState['sweep']>
/** The items the owed loops listed and did not reach (#1510). */
export type PassStateOwed = NonNullable<PassState['owed']>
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
  entries: readonly { slug: string; digest: Pick<BuildDigest, 'terminal'> }[]
  /** Node targets of every listed build, for fan-out from woken children. */
  nodeTargets: (slug: string) => readonly string[]
  /** Builds due by now, in the due answer's order. */
  due: readonly string[]
  /** The hosted identity-coverage key; undefined for a non-hosted source. */
  identity?: IdentityKey
}

export interface JanitorSelection {
  /** The builds the janitor visits, in serving order. */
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

/** Which builds the janitor visits this pass, and in which order: pending,
 * woken, fanned-out nodes, the sweep expansion, due, safety polls, then the
 * visits an earlier pass started and did not finish; deduplicated and kept
 * only where the build is a work entry. */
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
  const order: string[] = []
  const seen = new Set<string>()
  // A visit that keeps running into the deadline is served after every other
  // selected build, the owed sweep's range included, even when it is also
  // woken, due or safety-polled this pass.
  const retry = previous?.retry ?? []
  const tail = new Set(retry)
  const add = (slugs: readonly string[], last = false) => {
    for (const slug of slugs) {
      if (seen.has(slug) || !work.has(slug) || (tail.has(slug) && !last)) continue
      seen.add(slug)
      order.push(slug)
    }
  }
  add(previous?.pending ?? [])
  add(woken)
  add(fanOut)
  const beforeSweep = new Set(seen)
  add(expansion)
  if (degraded) add(sorted)
  const sweepOnly = new Set(order.filter((slug) => !beforeSweep.has(slug)))
  const owned = (slugs: readonly string[]) => {
    for (const slug of slugs) sweepOnly.delete(slug)
  }
  owned(input.due)
  owned(safety)
  add(input.due)
  add(safety)
  add(retry, true)
  const otherwise = new Set([
    ...(previous?.pending ?? []),
    ...retry,
    ...woken,
    ...fanOut,
    ...input.due,
  ])
  const safetyOnly = new Set(safety.filter((slug) => seen.has(slug) && !otherwise.has(slug)))
  return {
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
  /** This pass's selection; undefined when the janitor never planned. */
  plan?: JanitorSelection
  /** Whether the janitor stage started: only then does the pass commit its
   * watermark, sweep, backstop and pending. */
  janitorStarted: boolean
  /** Selected builds whose visit finished this pass. */
  finished: ReadonlySet<string>
  /** Selected builds whose visit started this pass, finished or not. An
   * unfinished one (deferred, or in flight when the pass was abandoned) is
   * owed through `retry`, which the next pass serves after every other
   * selected build, so a visit that keeps running into the deadline never
   * starves the others. */
  started?: ReadonlySet<string>
  now: number
  safetyIntervalMs: number
  /** Work entries that wait on the forge this pass. */
  forgeWaiting: ReadonlySet<string>
  /** Entries actually resolved this pass; absent identities remain unknown.
   * Omission preserves the legacy complete-set caller contract. */
  observed?: ReadonlySet<string>
  /** Each visit's start position this pass: the build's `lastSeq` when its
   * visit first read its facts, keyed by slug (#1509). */
  visitCursors?: ReadonlyMap<string, number>
  deferred: DeferredWork
  cursors: PassStateCursors
  /** The items the owed loops did not reach (#1510); none when absent. */
  owed?: PassStateOwed
  /** The hosted identity-coverage key this pass ran under; undefined for a
   * non-hosted source, which records no coverage. */
  identity?: IdentityKey
}

/** The state the next pass inherits. Without a janitor stage it keeps the
 * recorded watermark, backstop, sweep, pending and retry lists and only
 * rehomes carries. Otherwise `pending` is the selection the pass never
 * started, less what the owed sweep's remaining range still covers; `retry`
 * the selection it started and did not finish; and the sweep advances only
 * over the reached prefix of its expansion. A list past its cap becomes an
 * owed full sweep, never a dropped visit. */
export function nextPassState(outcome: PassOutcome): PassState {
  const { previous, plan } = outcome
  if (!outcome.janitorStarted || plan === undefined)
    return canonicalPassState({
      ...(previous?.watermark !== undefined ? { watermark: previous.watermark } : {}),
      ...(previous?.repositoryWakeSeq !== undefined
        ? { repositoryWakeSeq: previous.repositoryWakeSeq }
        : {}),
      ...(previous?.backstopAt !== undefined ? { backstopAt: previous.backstopAt } : {}),
      pending: [...(previous?.pending ?? [])],
      ...(previous?.retry !== undefined ? { retry: [...previous.retry] } : {}),
      ...(previous?.sweep !== undefined ? { sweep: { ...previous.sweep } } : {}),
      ...(previous?.safetyPolls !== undefined ? { safetyPolls: previous.safetyPolls } : {}),
      deferred: outcome.deferred,
      cursors: outcome.cursors,
      ...(outcome.owed !== undefined ? { owed: outcome.owed } : {}),
      ...(outcome.identity !== undefined && previous?.identity !== undefined
        ? { identity: previous.identity }
        : {}),
    })
  // A started visit that did not finish is owed through `retry`, so the
  // sweep's prefix passes over it and a visit that keeps running into the
  // deadline never pins the sweep, and the next pass serves it last.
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
  const owed = plan.order.filter(
    (slug) =>
      !outcome.finished.has(slug) &&
      (retried(slug) || !(plan.sweepOnly.has(slug) && covered(slug))),
  )
  let pending = owed.filter((slug) => !retried(slug))
  let retry = owed.filter(retried)
  let overflow = false
  if (pending.length > MAX_PASS_STATE_PENDING || retry.length > MAX_PASS_STATE_PENDING) {
    // Every dropped slug is a work build, so a full sweep still owes it.
    overflow = true
    sweep = {}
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
    // Interval polling records each finished visit's start for signal
    // checks. Per-pass polling retains identities without witnesses, as
    // before: the first interval poll after verification starts a witness.
    // An unseen open entry joins the schedule an interval from now.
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
  // Coverage (#1520) holds while wake continuity, the source and the
  // migrations hold, or is earned by draining a sweep planned under this key;
  // a dropped visit (pending overflow) loses it until a sweep drains again.
  const key = outcome.identity
  const identityHeld =
    key !== undefined &&
    !overflow &&
    ((identityCovered(previous, key) && plan.continuity) || drained)
  return canonicalPassState({
    ...(watermark !== undefined ? { watermark } : {}),
    ...(repositoryWakeSeq !== undefined ? { repositoryWakeSeq } : {}),
    ...(backstopAt !== undefined ? { backstopAt } : {}),
    pending,
    ...(retry.length > 0 ? { retry } : {}),
    ...(sweep !== undefined ? { sweep } : {}),
    ...(safetyPolls !== undefined && safetyPolls.length > 0 ? { safetyPolls } : {}),
    deferred: outcome.deferred,
    cursors: outcome.cursors,
    ...(outcome.owed !== undefined ? { owed: outcome.owed } : {}),
    ...(key !== undefined
      ? { identity: { ...key, ...(identityHeld ? { covered: true as const } : {}) } }
      : {}),
  })
}

/** The carries and cursors an upgrade inherits from the legacy facts, once,
 * with no watermark: the first pass that records a pass state is a full pass.
 * Retired cursors are dropped by `canonicalPassState`. */
export function seedPassState(facts: {
  deferredWork?: Partial<DeferredWork> & { seq?: number }
  passCursors?: { cursors: Partial<Record<string, string>> }
}): PassState {
  const legacy = facts.deferredWork
  const cursors = facts.passCursors?.cursors ?? {}
  return canonicalPassState({
    pending: [],
    deferred: {
      builds: legacy?.builds ?? [],
      ...(legacy?.tickets !== undefined ? { tickets: legacy.tickets } : {}),
      ...(legacy?.parked !== undefined ? { parked: legacy.parked } : {}),
      ...(legacy?.starts !== undefined ? { starts: legacy.starts } : {}),
    },
    cursors: cursors as PassStateCursors,
  })
}

/** The state a pass starts from: the recorded one, or one seeded from the
 * legacy facts. A legacy carry or cursor fact newer than the recorded state
 * (an older generation ran after it, as on a rollback) replaces that part. */
export function loadedPassState(facts: {
  passState?: PassState & { seq: number }
  deferredWork?: Partial<DeferredWork> & { seq: number }
  passCursors?: { seq: number; cursors: Partial<Record<string, string>> }
}): PassState {
  const recorded = facts.passState
  if (recorded === undefined) return seedPassState(facts)
  const legacy = seedPassState(facts)
  return canonicalPassState({
    ...recorded,
    ...((facts.deferredWork?.seq ?? -1) > recorded.seq ? { deferred: legacy.deferred } : {}),
    ...((facts.passCursors?.seq ?? -1) > recorded.seq ? { cursors: legacy.cursors } : {}),
  })
}

/** The payload with a fixed key order and no undefined members, so two equal
 * states serialize identically. A reduced fact's `seq` is dropped, and so are
 * all historical cursors and empty owed lists. */
export function canonicalPassState(state: PassState & { seq?: number }): PassState {
  const { deferred } = state
  const cursors: Record<string, string> = {}
  const owed: PassStateOwed = {}
  for (const part of OWED_PASS_PARTS) {
    const slugs = state.owed?.[part]
    if (slugs !== undefined && slugs.length > 0) owed[part] = [...slugs]
  }
  return {
    ...(state.watermark !== undefined ? { watermark: state.watermark } : {}),
    ...(state.repositoryWakeSeq !== undefined
      ? { repositoryWakeSeq: state.repositoryWakeSeq }
      : {}),
    ...(state.backstopAt !== undefined ? { backstopAt: state.backstopAt } : {}),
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
    deferred: {
      builds: deferred.builds.map(({ slug, step, instance }) => ({
        slug,
        step,
        ...(instance !== undefined ? { instance } : {}),
      })),
      ...(deferred.tickets !== undefined && deferred.tickets.length > 0
        ? { tickets: deferred.tickets.map(({ ticket, attempt }) => ({ ticket, attempt })) }
        : {}),
      ...(deferred.parked !== undefined ? { parked: structuredClone(deferred.parked) } : {}),
      ...(deferred.starts !== undefined ? { starts: [...deferred.starts] } : {}),
    },
    cursors: cursors as PassStateCursors,
    ...(Object.keys(owed).length > 0 ? { owed } : {}),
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
 * JSON store may reorder object keys). A retired cursor still recorded
 * counts as a difference, so the next write clears it once. */
export function passStateEqual(a: PassState | undefined, b: PassState | undefined): boolean {
  if (a === undefined || b === undefined) return a === b
  return (
    stableJson(canonicalPassState(a)) === stableJson(canonicalPassState(b)) &&
    stableJson(retiredCursors(a)) === stableJson(retiredCursors(b))
  )
}

function retiredCursors(state: PassState): Record<string, string> {
  return Object.fromEntries(
    Object.entries(state.cursors as Record<string, string | undefined>).filter(
      (entry): entry is [string, string] => entry[1] !== undefined,
    ),
  )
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
