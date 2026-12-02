/**
 * Per-operation cost of every janitor visit (#1481).
 *
 * A visit runs inside one ambient `AsyncLocalStorage` scope, the technique
 * `ports/forge-request-context.ts` already uses. The janitor names the
 * operation in progress with `enterJanitorOperation`, which closes the
 * previous span, so a visit's time is fully partitioned across its
 * operations. Ports are wrapped once by counting proxies (`meterPort`,
 * `meterExec`) that charge each call to the operation current when it is
 * attempted. Outside a visit every helper is a no-op, so the proxies change
 * nothing else.
 *
 * The meter never calls a port: recording adds no store read. A pass's
 * aggregate rides the tick's existing completion, and its per-build samples
 * go to one retention-managed repository artifact a pass.
 */
import { AsyncLocalStorage } from 'node:async_hooks'
import {
  JANITOR_OPERATION_NAMES,
  MAX_JANITOR_VISITS_PER_DEPOSIT,
  type JanitorCallKind,
  type JanitorCalls,
  type JanitorOperationName,
  type JanitorPassRecord,
  type JanitorVisitSample,
} from '../events/repository'
import { FORGE_CAPABILITIES } from '../cli/repo-lease'
import type { Forge, TicketSource, WorkspaceProvider } from '../ports/types'
import type { Exec } from '../ports/workspace/git-worktree'

export type { JanitorOperationName, JanitorPassRecord, JanitorVisitSample }

interface OperationTally {
  ms: number
  calls: JanitorCalls
  changed: boolean
}

const addCalls = (into: JanitorCalls, from: JanitorCalls): void => {
  for (const [kind, count] of Object.entries(from) as [JanitorCallKind, number][])
    into[kind] = (into[kind] ?? 0) + count
}

/** One visit segment: the operation in progress, the time each operation
 * held, and the calls charged to it. */
export class JanitorVisitMeter {
  private readonly ops = new Map<JanitorOperationName, OperationTally>()
  private current: JanitorOperationName = 'build read'
  private spanStart: number
  private closed = false
  private failedVisit = false
  readonly at: number

  constructor(
    readonly slug: string,
    private readonly clock: () => number,
  ) {
    this.at = clock()
    this.spanStart = this.at
  }

  private tally(op: JanitorOperationName): OperationTally {
    let tally = this.ops.get(op)
    if (tally === undefined) {
      tally = { ms: 0, calls: {}, changed: false }
      this.ops.set(op, tally)
    }
    return tally
  }

  /** Charge the open span to the current operation. The implicit opening
   * `build read` appears only once it holds time or calls. */
  private closeSpan(): void {
    const now = this.clock()
    const ms = Math.max(0, now - this.spanStart)
    if (ms > 0 || this.ops.has(this.current)) this.tally(this.current).ms += ms
    this.spanStart = now
  }

  /** Close the current span and start `op`; returns the prior operation so a
   * caller can restore it. Undefined once the visit closed. */
  enter(op: JanitorOperationName): JanitorOperationName | undefined {
    if (this.closed) return undefined
    const prior = this.current
    this.closeSpan()
    this.current = op
    this.tally(op)
    return prior
  }

  /** Charge one attempted call to the current operation. The returned
   * closure marks the issuing operation changed; call it only once the call
   * is known to have committed a write. */
  note(kind: JanitorCallKind): () => void {
    if (this.closed) return NOOP
    const op = this.current
    const calls = this.tally(op).calls
    calls[kind] = (calls[kind] ?? 0) + 1
    return () => this.changed(op)
  }

  changed(op: JanitorOperationName): void {
    if (this.closed) return
    this.tally(op).changed = true
  }

  fail(): void {
    if (!this.closed) this.failedVisit = true
  }

  get failed(): boolean {
    return this.failedVisit
  }

  /** The segment so far, without closing it. */
  snapshot(): JanitorVisitSample {
    const ops = new Map(
      [...this.ops].map(([op, tally]) => [op, { ...tally, calls: { ...tally.calls } }]),
    )
    let ms = 0
    if (!this.closed) {
      const open = Math.max(0, this.clock() - this.spanStart)
      const tally = ops.get(this.current)
      if (tally !== undefined) tally.ms += open
      else if (open > 0) ops.set(this.current, { ms: open, calls: {}, changed: false })
    }
    for (const tally of ops.values()) ms += tally.ms
    return sampleOf(this.slug, this.at, ms, this.failedVisit, ops)
  }

  /** Close the segment; later notes are ignored. */
  finish(): JanitorVisitSample {
    if (!this.closed) {
      this.closeSpan()
      this.closed = true
    }
    return this.snapshot()
  }
}

const NOOP = (): void => {}

function sampleOf(
  slug: string,
  at: number,
  ms: number,
  failed: boolean,
  ops: Map<JanitorOperationName, OperationTally>,
): JanitorVisitSample {
  return {
    slug,
    at: new Date(at).toISOString(),
    ms: Math.round(ms),
    ...(failed ? { failed: true as const } : {}),
    operations: JANITOR_OPERATION_NAMES.flatMap((op) => {
      const tally = ops.get(op)
      if (tally === undefined) return []
      return [
        {
          op,
          ms: Math.round(tally.ms),
          calls: { ...tally.calls },
          ...(tally.changed ? { changed: true as const } : {}),
        },
      ]
    }),
  }
}

const scope = new AsyncLocalStorage<JanitorVisitMeter>()

export function withJanitorVisit<T>(meter: JanitorVisitMeter, work: () => T): T {
  return scope.run(meter, work)
}

/** Name the operation in progress; returns the prior one, or undefined
 * outside a visit. */
export function enterJanitorOperation(op: JanitorOperationName): JanitorOperationName | undefined {
  return scope.getStore()?.enter(op)
}

/** Charge one attempted call to the current visit's current operation; a
 * no-op outside a visit. See {@link JanitorVisitMeter.note}. */
export function noteJanitorCall(kind: JanitorCallKind): () => void {
  return scope.getStore()?.note(kind) ?? NOOP
}

/** Mark the current visit failed; a no-op outside a visit. */
export function failJanitorVisit(): void {
  scope.getStore()?.fail()
}

function mergeSamples(into: JanitorVisitSample, from: JanitorVisitSample): JanitorVisitSample {
  const ops = new Map<JanitorOperationName, OperationTally>()
  for (const sample of [into, from])
    for (const entry of sample.operations) {
      let tally = ops.get(entry.op)
      if (tally === undefined) {
        tally = { ms: 0, calls: {}, changed: false }
        ops.set(entry.op, tally)
      }
      tally.ms += entry.ms
      addCalls(tally.calls, entry.calls)
      tally.changed ||= entry.changed === true
    }
  return sampleOf(
    into.slug,
    Date.parse(into.at),
    into.ms + from.ms,
    into.failed === true || from.failed === true,
    ops,
  )
}

/** One tick's janitor visits: one sample per build, however many segments
 * its visits ran in (the unbounded receipt sweep and the build's own visit
 * are two segments of one sample; the gap between them is not counted). */
export class JanitorPassMeter {
  private readonly finished = new Map<string, JanitorVisitSample>()
  private readonly active = new Set<JanitorVisitMeter>()

  constructor(private readonly clock: () => number) {}

  async visit<T>(slug: string, work: () => Promise<T>): Promise<T> {
    const meter = new JanitorVisitMeter(slug, this.clock)
    this.active.add(meter)
    try {
      return await withJanitorVisit(meter, work)
    } finally {
      this.active.delete(meter)
      const segment = meter.finish()
      const prior = this.finished.get(slug)
      this.finished.set(slug, prior === undefined ? segment : mergeSamples(prior, segment))
    }
  }

  /** Every build's sample, an in-flight segment included. Never mutates. */
  samples(): JanitorVisitSample[] {
    const samples = new Map(this.finished)
    for (const meter of this.active) {
      const segment = meter.snapshot()
      const prior = samples.get(meter.slug)
      samples.set(meter.slug, prior === undefined ? segment : mergeSamples(prior, segment))
    }
    return [...samples.values()]
  }

  /** The pass aggregated per operation; undefined when no visit ran. */
  summary(): JanitorPassRecord | undefined {
    const samples = this.samples()
    if (samples.length === 0) return undefined
    const totals = new Map<
      JanitorOperationName,
      { ms: number; visits: number; changed: number; calls: JanitorCalls }
    >()
    let ms = 0
    let failed = 0
    for (const sample of samples) {
      ms += sample.ms
      if (sample.failed) failed += 1
      for (const entry of sample.operations) {
        let total = totals.get(entry.op)
        if (total === undefined) {
          total = { ms: 0, visits: 0, changed: 0, calls: {} }
          totals.set(entry.op, total)
        }
        total.ms += entry.ms
        total.visits += 1
        if (entry.changed) total.changed += 1
        addCalls(total.calls, entry.calls)
      }
    }
    return {
      visits: samples.length,
      ms,
      ...(failed > 0 ? { failed } : {}),
      operations: JANITOR_OPERATION_NAMES.flatMap((op) => {
        const total = totals.get(op)
        return total === undefined ? [] : [{ op, ...total }]
      }),
    }
  }
}

/** Visits waiting for a deposit: the newest sample per build, at most
 * {@link MAX_JANITOR_VISITS_PER_DEPOSIT} builds, the oldest evicted. */
export class JanitorVisitBuffer {
  private readonly visits = new Map<string, JanitorVisitSample>()

  push(samples: readonly JanitorVisitSample[]): void {
    for (const sample of samples) {
      this.visits.delete(sample.slug)
      this.visits.set(sample.slug, sample)
      while (this.visits.size > MAX_JANITOR_VISITS_PER_DEPOSIT) {
        const oldest = this.visits.keys().next().value as string
        this.visits.delete(oldest)
      }
    }
  }

  get size(): number {
    return this.visits.size
  }

  clear(): void {
    this.visits.clear()
  }

  take(): { visits: JanitorVisitSample[]; builds: string[] } | undefined {
    if (this.visits.size === 0) return undefined
    const visits = [...this.visits.values()]
    return { visits, builds: visits.map((visit) => visit.slug) }
  }
}

// ── Counting proxies ──────────────────────────────────────────────────────

export interface MeterOptions {
  /** Count each method call as one call of the port's kind. Default true. A
   * forge whose wire requests are observed counts those instead. */
  countMethods?: boolean
  /** A method that writes: it marks its operation changed once its promise
   * resolves to a non-null value. */
  write?: (name: string) => boolean
  /** Object-valued members metered as nested capabilities, with the kind and
   * options each is metered under. */
  nested?: Readonly<Record<string, { kind: JanitorCallKind; opts?: MeterOptions }>>
  /** Members that are never counted (pure scoping or observation hooks). */
  skip?: readonly string[]
}

const proxies = new Map<JanitorCallKind, WeakMap<object, object>>()
const raws = new WeakMap<object, object>()

/** The raw target of a metered handle, or the handle itself. */
export function unmeter<T>(handle: T): T {
  return (
    handle !== null && typeof handle === 'object' ? (raws.get(handle) ?? handle) : handle
  ) as T
}

/** A view of `target` whose method calls are charged to the current janitor
 * operation. Idempotent: the same raw target always yields the same proxy
 * for a kind, and a metered handle is returned unchanged. Modeled on
 * `fenceForgeObject`: an empty facade (no Proxy invariants on frozen ports),
 * the target's prototype (keeps `instanceof`), members read at call time,
 * and methods applied with `this` as the target (private fields work). */
export function meterPort<T extends object>(
  target: T,
  kind: JanitorCallKind,
  opts: MeterOptions = {},
): T {
  if (raws.has(target)) return target
  let cache = proxies.get(kind)
  if (cache === undefined) {
    cache = new WeakMap()
    proxies.set(kind, cache)
  }
  const existing = cache.get(target)
  if (existing !== undefined) return existing as T
  const countMethods = opts.countMethods ?? true
  const skip = new Set(opts.skip ?? [])
  const wrappers = new Map<PropertyKey, { raw: unknown; wrapped: unknown }>()
  const proxy = new Proxy(Object.create(null) as T, {
    getPrototypeOf: () => Reflect.getPrototypeOf(target),
    has: (_facade, key) => Reflect.has(target, key),
    ownKeys: () => Reflect.ownKeys(target),
    getOwnPropertyDescriptor: (_facade, key) => {
      const descriptor = Reflect.getOwnPropertyDescriptor(target, key)
      return descriptor ? { ...descriptor, configurable: true } : undefined
    },
    set: (_facade, key, value) => Reflect.set(target, key, value, target),
    defineProperty: (_facade, key, descriptor) => Reflect.defineProperty(target, key, descriptor),
    deleteProperty: (_facade, key) => Reflect.deleteProperty(target, key),
    get(_facade, key) {
      const value: unknown = Reflect.get(target, key, target)
      if (value === null || (typeof value !== 'object' && typeof value !== 'function')) return value
      const cached = wrappers.get(key)
      if (cached !== undefined && cached.raw === value) return cached.wrapped
      const name = String(key)
      let wrapped: unknown = value
      const inner = typeof key === 'string' ? opts.nested?.[key] : undefined
      if (typeof value === 'object') {
        if (inner !== undefined) wrapped = meterPort(value, inner.kind, inner.opts)
      } else if (name === 'kernelExec') {
        wrapped = meterExec((value as Exec).bind(target))
      } else {
        const fn = value as (...args: unknown[]) => unknown
        const counted = countMethods && typeof key === 'string' && !skip.has(name)
        const writes = counted && opts.write?.(name) === true
        wrapped = !counted
          ? fn.bind(target)
          : (...args: unknown[]) => {
              const commit = noteJanitorCall(kind)
              const result = fn.apply(target, args)
              if (writes && commit !== NOOP && isThenable(result))
                result.then(
                  (resolved) => {
                    if (resolved !== null) commit()
                  },
                  () => {},
                )
              return result
            }
      }
      wrappers.set(key, { raw: value, wrapped })
      return wrapped
    },
  })
  cache.set(target, proxy)
  raws.set(proxy, target)
  return proxy
}

function isThenable(value: unknown): value is PromiseLike<unknown> {
  return (
    value !== null &&
    (typeof value === 'object' || typeof value === 'function') &&
    typeof (value as { then?: unknown }).then === 'function'
  )
}

const execWrappers = new WeakMap<Exec, Exec>()
const execMetered = new WeakSet<Exec>()

/** `exec` charging each `git` process to the current operation as `git`;
 * other commands are not counted. Idempotent. */
export function meterExec(exec: Exec): Exec {
  if (execMetered.has(exec)) return exec
  const existing = execWrappers.get(exec)
  if (existing !== undefined) return existing
  const wrapped: Exec = (cmd, opts) => {
    const program = cmd[0] ?? ''
    if (program.slice(program.lastIndexOf('/') + 1) === 'git') noteJanitorCall('git')
    return exec(cmd, opts)
  }
  execWrappers.set(exec, wrapped)
  execMetered.add(wrapped)
  return wrapped
}

/** Forge members that are scoping or observation hooks, never requests. */
const FORGE_UNCOUNTED = ['withReadScope', 'observeRequests']

/** The forge metered: wire requests are counted by the dispatcher's request
 * observer where the forge offers one, port methods otherwise. Its rewrite
 * capabilities count as kernel git; `kernelExec` counts its git processes. */
export function meterForge(forge: Forge): Forge {
  const raw = unmeter(forge)
  const countMethods = raw.observeRequests === undefined
  const nested: Record<string, { kind: JanitorCallKind; opts?: MeterOptions }> = {}
  for (const capability of FORGE_CAPABILITIES)
    nested[capability] =
      capability === 'prAttachments' ? { kind: 'forge', opts: { countMethods } } : { kind: 'git' }
  return meterPort(forge, 'forge', { countMethods, nested, skip: FORGE_UNCOUNTED })
}

/** Workspace-provider capabilities whose methods are provider calls. */
const PROVIDER_CAPABILITIES = [
  'buildExecution',
  'harvestExecution',
  'orchestratorSandbox',
  'publication',
  'sandboxPublication',
  'recovery',
] as const

export function meterWorkspaces(provider: WorkspaceProvider): WorkspaceProvider {
  const nested: Record<string, { kind: JanitorCallKind }> = {}
  for (const capability of PROVIDER_CAPABILITIES) nested[capability] = { kind: 'provider' }
  return meterPort(provider, 'provider', { nested })
}

export function meterTickets(tickets: TicketSource): TicketSource {
  return meterPort(tickets, 'tracker')
}

/** The backing store a `RepoViewStore` reads through: every backing call
 * counts; an event append marks its operation changed once it committed. */
export function meterStore<T extends object>(store: T): T {
  return meterPort(store, 'store', {
    write: (name) => name.startsWith('append') && name !== 'appendStreamParts',
  })
}

/** The dispatch session's shared handles, metered once so the session and
 * its Dispatcher hold the same counting proxies. */
export function meterDispatchHandles<
  H extends {
    forge: Forge
    workspaces: WorkspaceProvider
    tickets: TicketSource
    exec: Exec
    retiredWorkspaces?: readonly WorkspaceProvider[]
  },
>(handles: H): H {
  return {
    ...handles,
    forge: meterForge(handles.forge),
    workspaces: meterWorkspaces(handles.workspaces),
    tickets: meterTickets(handles.tickets),
    exec: meterExec(handles.exec),
    ...(handles.retiredWorkspaces === undefined
      ? {}
      : { retiredWorkspaces: handles.retiredWorkspaces.map(meterWorkspaces) }),
  }
}
