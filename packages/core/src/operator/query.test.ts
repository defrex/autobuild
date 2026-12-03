import { OPERATOR_PRESENCE_UNAVAILABLE } from '../cli/repository-status'
import { historicalEffectiveConfig } from '../config/effective-artifact.fixture'
import {
  decodeEffectiveConfig,
  orchestratorConfig,
  readOrchestratorGate,
  sandboxToolsListed,
} from './query'
import { describe, expect, test } from 'bun:test'
import { composeBuildConfig } from '../config/live'
import { parseConfig } from '../config/load'
import type { Config } from '../config/schema'
import { agentActor, DISPATCHER, humanActor, KERNEL } from '../events/envelope'
import { detail as projectDetail, statusFilter, summarize, type BuildSummary } from '../cli/status'
import { reduceBuild } from '../kernel/reducer'
import { capacityExplanation } from '../kernel/dispatch-capacity'
import {
  BUILD_EFFECTIVE_CONFIG_ARTIFACT,
  effectiveBuildConfigContent,
  parseBuildConfigMetadata,
  parseEffectiveBuildConfig,
} from '../processes/build-execution-state'
import { MemoryBuildStore } from '../store/memory'
import { readRepositoryFacts } from '../store/reduced-reads'
import { repositoryReadFactsReducer } from '../kernel/read-facts'
import { repositoryQueueDepth } from '../cli/dashboard/header'
import { repositoryDashboardHeader } from '../cli/dashboard/poll'
import { projectRepositoryFrame } from '../web/repository-source'
import type { Artifact, BuildStore, Clock } from '../store/types'
import {
  buildDashboardFromProjected,
  projectBuild,
  type DashboardBuild,
} from '../cli/dashboard/model'
import type { PipelineSourceMeta } from '../config/pipeline-source'
import {
  effectiveConfig,
  getHarvestStatus,
  getOperatorBuild,
  getOperatorDashboard,
  getRepositoryStatus,
  listOperatorBuilds,
  OperatorQueryError,
  type BuildListScope,
  type OperatorDashboardSnapshot,
} from './query'

const REPO = '/repo'
let now = new Date('2026-09-02T00:00:00.000Z')
const clock = () => now
const counters = {
  merged: 0,
  closed: 0,
  conflicted: 0,
  abandoned: 0,
  discarded: 0,
  janitorFailed: 0,
  recovered: 0,
  dispatchFailed: 0,
  resumed: 0,
  swept: 0,
  dispatched: 0,
  authored: 0,
  bounced: 0,
  claimRaces: 0,
  invalidTickets: 0,
  dependencyBlocked: 0,
  harvestStarted: 0,
  harvestResumed: 0,
  harvestCompleted: 0,
  harvestEscalated: 0,
  harvestFailed: 0,
}

function config(capacity: number, harvestThreshold: number) {
  return parseConfig(`
capacity = ${capacity}
[tickets]
source = "file"
readyState = "ready"
[policy]
harvestThreshold = ${harvestThreshold}
[verify]
steps = []
[finalize]
steps = []
`)
}

function configContent(value: ReturnType<typeof config>): string {
  const { verify, finalize, ...root } = value
  return JSON.stringify({
    ...root,
    verify: { steps: verify.steps, ...verify.stepConfigs },
    finalize: { steps: finalize.steps, ...finalize.stepConfigs },
  })
}

async function publishRun(
  store: MemoryBuildStore,
  run: string,
  value: ReturnType<typeof config>,
  roleWarnings: string[] = [],
): Promise<void> {
  await store.ensureRepo(REPO)
  const artifact = await store.putRepoArtifact(REPO, {
    kind: 'dispatcher-effective-config',
    content: configContent(value),
  })
  await store.appendRepo(REPO, {
    actor: DISPATCHER,
    type: 'dispatcher.run-started',
    payload: {
      run,
      pid: run === 'old' ? 100 : 200,
      effectiveConfig: { kind: artifact.kind, rev: artifact.revision },
      roleWarnings,
    },
  })
}

/** The ticket scan a dispatcher records before it publishes a tick: the
 * repository's queue depth, whichever run recorded it. */
async function recordTicketScan(store: MemoryBuildStore, queued: number): Promise<void> {
  await store.appendRepo(REPO, {
    actor: DISPATCHER,
    type: 'dispatcher.ticket-scan-completed',
    payload: {
      startedAt: clock().toISOString(),
      readinessFingerprint: 'ready',
      criteriaFingerprint: 'criteria',
      mode: 'admission',
      queued,
      invalidTickets: 0,
      ticketDiagnostics: [],
      dependencyBlocked: 0,
      dependencyDiagnostics: [],
      creationWithheld: 0,
      creationDiagnostics: [],
    },
  })
}

async function createBuild(
  store: MemoryBuildStore,
  slug: string,
  state: 'queued' | 'active' | 'done',
) {
  await store.createBuild({ slug, repo: REPO })
  if (state === 'queued') return
  await store.append(slug, {
    actor: KERNEL,
    type: 'runner.attached',
    payload: { instance: `${slug}-runner`, host: 'host' },
  })
  if (state === 'done') {
    await store.append(slug, {
      actor: DISPATCHER,
      type: 'build.completed',
      payload: { outcome: 'merged' },
    })
  }
}

describe('operator query wiring', () => {
  test('build scopes match CLI semantics and sort by updatedAt descending', async () => {
    const store = new MemoryBuildStore({ clock })
    now = new Date('2026-09-02T00:00:01.000Z')
    await createBuild(store, 'queued', 'queued')
    now = new Date('2026-09-02T00:00:02.000Z')
    await createBuild(store, 'active', 'active')
    now = new Date('2026-09-02T00:00:03.000Z')
    await createBuild(store, 'done', 'done')

    expect(
      (await listOperatorBuilds({ store, repo: REPO, scope: 'active', now })).map((b) => b.slug),
    ).toEqual(['active'])
    expect(
      (await listOperatorBuilds({ store, repo: REPO, scope: 'queued', now })).map((b) => b.slug),
    ).toEqual(['active', 'queued'])
    expect(
      (await listOperatorBuilds({ store, repo: REPO, scope: 'all', now })).map((b) => b.slug),
    ).toEqual(['done', 'active', 'queued'])
  })

  // AUT-488, #1230: the active and queued listings read one open-build
  // listing and no settled build, so their store cost stays flat as finished builds
  // accumulate. The old algorithm is computed inline in each test so the
  // output equivalence is pinned against the pre-change behavior, not against
  // a re-derivation of the new gate.
  async function seedFinished(
    store: MemoryBuildStore,
    slug: string,
    kind: 'done' | 'aborted',
  ): Promise<void> {
    await createBuild(store, slug, 'active')
    await store.append(
      slug,
      kind === 'done'
        ? { actor: DISPATCHER, type: 'build.completed', payload: { outcome: 'merged' } }
        : { actor: KERNEL, type: 'build.aborted', payload: {} },
    )
  }

  /** The pre-change listing algorithm, computed against the raw store. */
  async function legacyList(
    store: MemoryBuildStore,
    scope: BuildListScope,
  ): Promise<BuildSummary[]> {
    const statuses = new Set(statusFilter(scope === 'all', scope === 'queued'))
    const output: BuildSummary[] = []
    for (const record of await store.listBuilds()) {
      if (record.repo !== REPO) continue
      const projected = summarize(record, await store.getEvents(record.slug), now)
      if (statuses.has(projected.status)) output.push(projected)
    }
    return output.sort((a, b) => b.updatedAt.localeCompare(a.updatedAt))
  }

  test('active and queued listings pay one open-build listing and skip finished histories', async () => {
    for (const finishedCount of [3, 8]) {
      const store = new MemoryBuildStore({ clock })
      now = new Date('2026-09-02T00:00:01.000Z')
      await createBuild(store, 'queued-1', 'queued')
      await createBuild(store, 'active-1', 'active')
      await createBuild(store, 'active-2', 'active')
      const finishedSlugs: string[] = []
      for (let i = 0; i < finishedCount; i++) {
        const slug = `finished-${i}`
        finishedSlugs.push(slug)
        // Alternate done and aborted so both terminal kinds are skipped.
        await seedFinished(store, slug, i % 2 === 0 ? 'done' : 'aborted')
      }
      for (const scope of ['active', 'queued'] as const) {
        const counting = countingStore(store)
        const summaries = await listOperatorBuilds({
          store: counting.store,
          repo: REPO,
          scope,
          now,
        })
        // The bound: exactly one open-build listing, no full listing or
        // digest batch, and no history read for a done build — identical at
        // both finished-build counts.
        expect(counting.counts.get('listOpenBuilds')).toBe(1)
        expect(counting.counts.get('listBuilds') ?? 0).toBe(0)
        expect(counting.counts.get('getRepoBuildDigests') ?? 0).toBe(0)
        for (const slug of finishedSlugs.filter((_, at) => at % 2 === 0)) {
          expect(counting.eventSlugs).not.toContain(slug)
        }
        expect(summaries).toEqual(await legacyList(store, scope))
      }
    }
  })

  test('the all scope lists every build and reads each history at most once', async () => {
    const store = new MemoryBuildStore({ clock })
    now = new Date('2026-09-02T00:00:01.000Z')
    await createBuild(store, 'queued-1', 'queued')
    await createBuild(store, 'active-1', 'active')
    await seedFinished(store, 'done-1', 'done')
    await seedFinished(store, 'aborted-1', 'aborted')
    const counting = countingStore(store)
    const summaries = await listOperatorBuilds({
      store: counting.store,
      repo: REPO,
      scope: 'all',
      now,
    })
    // Explicit listing stays complete without an eager digest-map read.
    // A snapshot-less cold start reads each build history once.
    expect(counting.counts.get('getRepoBuildDigests')).toBeUndefined()
    expect(new Set(counting.eventSlugs).size).toBe(4)
    expect(summaries).toEqual(await legacyList(store, 'all'))
  })

  test('empty repository status and Harvest status are read-only defaults', async () => {
    const raw = new MemoryBuildStore({ clock })
    const counting = countingStore(raw)
    expect(await getRepositoryStatus(counting.store, REPO)).toEqual({
      repo: REPO,
      dispatcherRunning: false,
      intake: true,
      paused: false,
      defaultAutoMerge: false,
      dispatcher: {
        state: 'absent',
        holder: null,
        expiredHolder: null,
        latestRun: null,
        latestStoppedRun: null,
      },
      operator: { presence: 'unavailable', reason: OPERATOR_PRESENCE_UNAVAILABLE },
      sandboxes: [],
      upgrades: { runs: {}, holds: {}, lineages: {}, rollbackIds: [] },
      upgradeStatus: {},
      publications: [],
    })
    expect(await getHarvestStatus(counting.store, REPO)).toMatchObject({
      repo: REPO,
      status: 'idle',
      paused: false,
      runs: [],
      observations: 0,
    })
    // The missing-record journal read must stay write-free (the shared
    // AUT-524 helper's contract): no repository record is materialized and
    // no mutating store method is touched by either status read.
    for (const method of MUTATING_STORE_METHODS) {
      expect(counting.counts.get(method) ?? 0).toBe(0)
    }
    expect(await raw.getRepo(REPO)).toBeNull()
  })

  test('Harvest status projects gate and concrete run state', async () => {
    const store = new MemoryBuildStore({ clock })
    await store.ensureRepo(REPO)
    await store.appendRepo(REPO, {
      actor: KERNEL,
      type: 'harvest.started',
      payload: {
        run: 'harvest-1',
        observations: [{ build: 'source', seq: 3 }],
        scan: { kind: 'harvest-scan', rev: 0 },
      },
    })
    await store.appendRepo(REPO, {
      actor: humanActor('operator'),
      type: 'harvest.pause-requested',
      payload: {},
    })
    await store.appendRepo(REPO, { actor: KERNEL, type: 'harvest.paused', payload: {} })
    expect(await getHarvestStatus(store, REPO)).toMatchObject({
      repo: REPO,
      run: 'harvest-1',
      status: 'paused',
      runStatus: 'running',
      paused: true,
      observations: 1,
      runs: [{ run: 'harvest-1', status: 'running' }],
    })
  })

  test('dashboard selects the newest run config and mirrors rows, timing, Harvest, settings, and headers', async () => {
    const store = new MemoryBuildStore({ clock })
    await publishRun(store, 'old', config(1, 2), ['old warning'])
    await publishRun(store, 'new', config(7, 11), ['role warning'])
    await recordTicketScan(store, 4)
    await store.appendRepo(REPO, {
      actor: DISPATCHER,
      type: 'dispatcher.tick-completed',
      payload: {
        run: 'new',
        queued: 4,
        triage: 9,
        counters,
        janitorDiagnostics: [],
        ticketDiagnostics: [],
        creationDiagnostics: [],
        dependencyDiagnostics: [],
      },
    })
    await store.appendRepo(REPO, {
      actor: DISPATCHER,
      type: 'dispatcher.upgrade-available',
      payload: { run: 'new', version: '9.9.9' },
    })
    await store.appendRepo(REPO, {
      actor: humanActor('operator'),
      type: 'dispatcher.operator-reported',
      payload: { run: 'new', level: 'warning', message: 'operator warning' },
    })
    for (const [type, enabled] of [
      ['dispatcher.intake-set', false],
      ['dispatcher.pause-set', true],
      ['dispatcher.auto-merge-default-set', true],
    ] as const) {
      await store.appendRepo(REPO, { actor: humanActor('operator'), type, payload: { enabled } })
    }
    await store.appendRepo(REPO, {
      actor: KERNEL,
      type: 'harvest.started',
      payload: {
        run: 'harvest-1',
        observations: [{ build: 'claimed-elsewhere', seq: 1 }],
        scan: { kind: 'harvest-scan', rev: 0 },
      },
    })
    await store.appendRepo(REPO, {
      actor: humanActor('operator'),
      type: 'harvest.pause-requested',
      payload: {},
    })
    await store.appendRepo(REPO, { actor: KERNEL, type: 'harvest.paused', payload: {} })

    await createBuild(store, 'active', 'active')
    now = new Date('2026-09-02T00:00:10.000Z')
    await store.append('active', { actor: KERNEL, type: 'plan.started', payload: { round: 1 } })
    await store.append('active', {
      actor: agentActor('implement', 'observation-session'),
      type: 'observation.recorded',
      payload: { id: 'obs-1', kind: 'followup', summary: 'one unclaimed observation' },
    })
    await createBuild(store, 'queued', 'queued')
    await createBuild(store, 'done', 'done')

    now = new Date('2026-09-02T00:00:20.000Z')
    const snapshot = await getOperatorDashboard({ store, repo: REPO, clock })
    expect(snapshot.generatedAt).toBe(now.toISOString())
    expect(snapshot.model).toMatchObject({
      repo: REPO,
      triage: 9,
      queued: 4,
      active: { current: 2, limit: 7 },
      drained: true,
      repositoryPaused: true,
      defaultAutoMerge: true,
      harvestPaused: true,
      availableUpgrade: '9.9.9',
      warningLines: ['role warning', 'operator warning'],
      harvest: { run: 'harvest-1', status: 'paused', observations: 1 },
    })
    expect(snapshot.settingsHeader).toEqual({
      intake: false,
      repositoryPaused: true,
      defaultAutoMerge: true,
      harvestPaused: true,
    })
    expect(snapshot.model.builds.map((build) => build.slug)).toEqual(['active', 'queued'])
    const events = await store.getEvents('active')
    const expected = projectBuild(
      (await store.getBuild('active'))!,
      reduceBuild(events),
      config(7, 11),
      events,
    )
    expect(expected).not.toBeNull()
    expect(snapshot.model.builds[0]).toEqual(expected!)
    expect(snapshot.model.builds[0]?.steps[0]?.timing).toEqual({
      accumulatedMs: 0,
      runningSince: Date.parse('2026-09-02T00:00:10.000Z'),
    })
  })

  test('the operator dashboard reports open-PR backpressure from the effective policy', async () => {
    const store = new MemoryBuildStore({ clock })
    const value = parseConfig(`
capacity = 4
[tickets]
source = "file"
readyState = "ready"
[policy]
maxOpenPrs = 2
[verify]
steps = []
[finalize]
steps = []
`)
    await publishRun(store, 'new', value)
    for (const slug of ['open-a', 'open-b']) {
      await createBuild(store, slug, 'active')
      await store.append(slug, {
        actor: KERNEL,
        type: 'finalize.completed',
        payload: { pr: { number: 1, url: `https://example.test/${slug}`, headSha: 'head' } },
      })
    }
    const snapshot = await getOperatorDashboard({ store, repo: REPO, clock })
    expect(snapshot.model.capacity?.backpressure).toEqual({
      active: true,
      openPrs: 2,
      maxOpenPrs: 2,
      resumeOpenPrs: 1,
      excludeHeld: false,
    })
    expect(capacityExplanation(snapshot.model.capacity)).toContain(
      'open-PR backpressure: 2 open root PRs ≥ maxOpenPrs 2; high, normal and low claims paused until ≤ 1',
    )
  })

  test('a pinned build projects its own pipeline and carries pipeline-source metadata', async () => {
    // AUT-366 on the hosted surface: the live base-branch snapshot has an
    // empty verify universe, but the build's artifact pins a pipeline with an
    // always-on step. The row's steps must come from the pinned pipeline, and
    // the row must say which autobuild.toml it runs under (SPEC §16.1).
    const store = new MemoryBuildStore({ clock })
    await publishRun(store, 'new', config(7, 11))
    await createBuild(store, 'active', 'active')
    const pinnedConfig = parseConfig(`
[tickets]
source = "file"
readyState = "ready"

[commands]
postgres = "pg-ready"

[verify]
steps = ["postgres"]

[verify.postgres]
kind = "check"
command = "postgres"
`)
    await store.putArtifact('active', {
      kind: BUILD_EFFECTIVE_CONFIG_ARTIFACT,
      content: effectiveBuildConfigContent(pinnedConfig),
      metadata: {
        revision: 3,
        run: 'new',
        pipelineSource: { ref: 'branch-head', commit: 'a'.repeat(40) },
      },
    })

    now = new Date('2026-09-02T00:00:20.000Z')
    const snapshot = await getOperatorDashboard({ store, repo: REPO, clock })
    const row = snapshot.model.builds[0]!
    expect(row.steps.map((step) => step.label)).toContain('verify:postgres')
    expect(row.effectiveConfigRev).toBe(3)
    expect(row.pipelineSource).toEqual({ ref: 'branch-head', commit: 'a'.repeat(40) })

    // AUT-496: one getOperatorBuild call on a row-rendering build reads the
    // pinned artifact exactly once.
    const counting = countingStore(store)
    const view = await getOperatorBuild({ store: counting.store, repo: REPO, slug: 'active', now })
    expect(counting.counts.get('getArtifact')).toBe(1)
    expect(counting.artifactSlugs).toEqual(['active'])
    expect(view.dashboardRow!.steps.map((step) => step.label)).toContain('verify:postgres')
    expect(view.dashboardRow!.effectiveConfigRev).toBe(3)
    expect(view.dashboardRow!.pipelineSource).toEqual({
      ref: 'branch-head',
      commit: 'a'.repeat(40),
    })
  })

  test('a malformed pinned artifact degrades to the live config but keeps its metadata', async () => {
    const store = new MemoryBuildStore({ clock })
    await publishRun(store, 'new', config(7, 11))
    await createBuild(store, 'active', 'active')
    await store.putArtifact('active', {
      kind: BUILD_EFFECTIVE_CONFIG_ARTIFACT,
      content: '{not json',
      metadata: {
        revision: 2,
        run: 'new',
        pipelineSource: { ref: 'base', commit: 'b'.repeat(40) },
      },
    })

    now = new Date('2026-09-02T00:00:20.000Z')
    const snapshot = await getOperatorDashboard({ store, repo: REPO, clock })
    const row = snapshot.model.builds[0]!
    // The unparsable pipeline cannot be projected; the live snapshot's (empty)
    // verify universe is the pre-pin degradation, but the metadata still says
    // which source the build is pinned to.
    expect(row.steps.map((step) => step.label)).not.toContain('verify:postgres')
    expect(row.effectiveConfigRev).toBe(2)
    expect(row.pipelineSource).toEqual({ ref: 'base', commit: 'b'.repeat(40) })
  })

  // ── AUT-486 characterization fixtures ────────────────────────────────────
  //
  // `legacySnapshot` below is a verbatim copy of today's `getOperatorDashboard`
  // body (and of its module-private `readPinnedConfig`/`decorateWithPinnedMeta`
  // helpers): the legacy algorithm whose output the snapshot rewrite must not
  // change. It reads the same exported seams the real query reads
  // (`effectiveConfig`, `projectBuild`,
  // `buildDashboardFromProjected`) so the differential test survives the
  // refactor unchanged.
  // ── AUT-486 counting fixtures ───────────────────────────────────────
  //
  // A Proxy that counts every invoked method of the memory store. Each method
  // is applied bound to the raw instance, so internal adapter calls are not
  // double-counted and the counts name exactly the store calls one snapshot
  // makes (ACs 2–5).
  const MUTATING_STORE_METHODS = [
    'ensureRepo',
    'createBuild',
    'append',
    'appendIfCurrent',
    'appendWithArtifacts',
    'putArtifact',
    'claimLease',
    'heartbeat',
    'releaseLease',
    'appendRepo',
    'appendRepoWithArtifacts',
    'putRepoArtifact',
    'claimRepoLease',
    'beginRepoTick',
    'finishRepoTick',
    'heartbeatRepo',
    'releaseRepoLease',
    'createSession',
    'appendSessionEvent',
    'appendSessionWithArtifacts',
    'putSessionArtifact',
    'createStream',
    'appendStreamParts',
    'closeStream',
  ] as const

  function countingStore(store: MemoryBuildStore): {
    store: BuildStore
    counts: Map<string, number>
    eventSlugs: string[]
    artifactSlugs: string[]
  } {
    const counts = new Map<string, number>()
    const eventSlugs: string[] = []
    const artifactSlugs: string[] = []
    const target = store as unknown as Record<string, unknown>
    const proxy = new Proxy(target, {
      get(t, prop) {
        if (typeof prop === 'symbol') return Reflect.get(t, prop, t)
        const value = t[prop]
        if (typeof value !== 'function') return value
        return (...args: unknown[]) => {
          counts.set(prop, (counts.get(prop) ?? 0) + 1)
          if (
            prop === 'getReducerValue' &&
            (args[1] as { reducer: string }).reducer === 'buildReadFacts'
          )
            eventSlugs.push((args[0] as { slug: string }).slug)
          if (prop === 'getArtifact') artifactSlugs.push(args[0] as string)
          return (value as (...a: unknown[]) => unknown).apply(t, args)
        }
      },
    })
    return { store: proxy as unknown as BuildStore, counts, eventSlugs, artifactSlugs }
  }

  interface PinnedProjection {
    config: Config
    revision?: number
    pipelineSource?: PipelineSourceMeta
  }

  async function legacyReadPinnedConfig(
    store: BuildStore,
    slug: string,
    live: Config,
  ): Promise<PinnedProjection> {
    let artifact: Artifact | null
    try {
      artifact = await store.getArtifact(slug, BUILD_EFFECTIVE_CONFIG_ARTIFACT)
    } catch {
      artifact = null
    }
    if (artifact === null) return { config: live }
    let config: Config
    try {
      config = composeBuildConfig(parseEffectiveBuildConfig(artifact), live)
    } catch {
      config = live
    }
    return { config, ...parseBuildConfigMetadata(artifact) }
  }

  function legacyDecorate(row: DashboardBuild, pinned: PinnedProjection): DashboardBuild {
    if (pinned.revision !== undefined) row.effectiveConfigRev = pinned.revision
    if (pinned.pipelineSource !== undefined) row.pipelineSource = pinned.pipelineSource
    return row
  }

  async function legacySnapshot(opts: {
    store: BuildStore
    repo: string
    clock: Clock
  }): Promise<OperatorDashboardSnapshot> {
    const { config, repositoryEvents, status } = await effectiveConfig(opts.store, opts.repo)
    const projected: DashboardBuild[] = []
    let activeCount = 0
    for (const record of await opts.store.listBuilds()) {
      if (record.repo !== opts.repo) continue
      const events = await opts.store.getEvents(record.slug)
      const state = reduceBuild(events)
      if (state.status !== 'done' && state.status !== 'aborted') activeCount += 1
      const pinned = await legacyReadPinnedConfig(opts.store, record.slug, config)
      const row = projectBuild(record, state, config, events, undefined, pinned.config)
      if (row !== null) projected.push(legacyDecorate(row, pinned))
    }
    const warningLines = [
      ...status.roleWarnings,
      ...(status.warningNotice !== undefined ? [status.warningNotice] : []),
    ]
    const model = buildDashboardFromProjected(
      projected,
      {
        repo: opts.repo,
        queued: repositoryEvents.scan?.queued ?? 0,
        activeCount,
        capacity: config.capacity,
        ...(status.triage !== undefined ? { triage: status.triage } : {}),
        ...(status.availableUpgrade !== undefined
          ? { availableUpgrade: status.availableUpgrade }
          : {}),
        ...(warningLines.length > 0 ? { warningLines } : {}),
      },
      repositoryEvents,
    )
    return {
      generatedAt: opts.clock().toISOString(),
      model,
      settingsHeader: {
        intake: !model.drained,
        repositoryPaused: model.repositoryPaused,
        defaultAutoMerge: model.defaultAutoMerge,
        harvestPaused: model.harvestPaused,
      },
    }
  }

  function pinnedPipelineConfig() {
    return parseConfig(`
[tickets]
source = "file"
readyState = "ready"

[commands]
postgres = "pg-ready"

[verify]
steps = ["postgres"]

[verify.postgres]
kind = "check"
command = "postgres"
`)
  }

  async function recordObservation(
    store: MemoryBuildStore,
    slug: string,
    id: string,
    summary: string,
  ): Promise<number> {
    await store.append(slug, {
      actor: agentActor('implement', `observation-${id}`),
      type: 'observation.recorded',
      payload: { id, kind: 'followup', summary },
    })
    const events = await store.getEvents(slug)
    return events.findLast((event) => event.type === 'observation.recorded')!.seq
  }

  /** Running, blocked, queued, merged (terminal, no row), and aborted builds
   * with claimed and unclaimed observations, a pinned pipeline, journal
   * warnings, and settings facts: every lifecycle shape the snapshot's store
   * traffic touches. The open harvest run claims one observation. */
  async function seedDashboardStore(extraDoneBuilds = 0): Promise<MemoryBuildStore> {
    const store = new MemoryBuildStore({ clock })
    await publishRun(store, 'new', config(7, 11), ['role warning'])
    await recordTicketScan(store, 2)
    await store.appendRepo(REPO, {
      actor: DISPATCHER,
      type: 'dispatcher.tick-completed',
      payload: {
        run: 'new',
        queued: 2,
        triage: 6,
        counters,
        janitorDiagnostics: [],
        ticketDiagnostics: [],
        creationDiagnostics: [],
        dependencyDiagnostics: [],
      },
    })
    await store.appendRepo(REPO, {
      actor: humanActor('operator'),
      type: 'dispatcher.operator-reported',
      payload: { run: 'new', level: 'warning', message: 'operator warning' },
    })
    await store.appendRepo(REPO, {
      actor: humanActor('operator'),
      type: 'dispatcher.auto-merge-default-set',
      payload: { enabled: true },
    })

    // Running build: one unclaimed observation, and a pinned effective-config
    // artifact so a rendered row carries pinned pipeline metadata.
    await createBuild(store, 'running', 'active')
    await store.putArtifact('running', {
      kind: BUILD_EFFECTIVE_CONFIG_ARTIFACT,
      content: effectiveBuildConfigContent(pinnedPipelineConfig()),
      metadata: {
        revision: 3,
        run: 'new',
        pipelineSource: { ref: 'branch-head', commit: 'a'.repeat(40) },
      },
    })
    await store.append('running', { actor: KERNEL, type: 'plan.started', payload: { round: 1 } })
    await recordObservation(store, 'running', 'obs-running', 'unclaimed on the running build')

    // Blocked build: its observation is claimed by the open harvest run below.
    await createBuild(store, 'blocked', 'active')
    await store.append('blocked', {
      actor: KERNEL,
      type: 'escalation.raised',
      payload: { id: 'esc-1', phase: 'plan', source: 'agent', question: 'which spec scope?' },
    })
    const claimedSeq = await recordObservation(
      store,
      'blocked',
      'obs-claimed',
      'claimed by the open run',
    )

    // Queued build: one unclaimed observation.
    await createBuild(store, 'queued', 'queued')
    await recordObservation(store, 'queued', 'obs-queued', 'unclaimed on the queued build')

    // Merged build: terminal `done`, renders no row.
    await createBuild(store, 'merged', 'done')

    // Aborted build: renders as `cleaning`, carries an unclaimed observation.
    await createBuild(store, 'aborted', 'active')
    await store.append('aborted', { actor: KERNEL, type: 'build.aborted', payload: {} })
    await recordObservation(store, 'aborted', 'obs-aborted', 'unclaimed after abort')

    // Finished builds with observations: one unclaimed (must still be counted
    // even though its history is never read) and one claimed by the harvest
    // run below (must not be counted).
    await createBuild(store, 'done-unclaimed', 'done')
    await recordObservation(store, 'done-unclaimed', 'obs-done1', 'unclaimed on a finished build')
    await createBuild(store, 'done-claimed', 'done')
    const doneClaimedSeq = await recordObservation(
      store,
      'done-claimed',
      'obs-done2',
      'claimed on a finished build',
    )

    let finishedClaimedSeq: number | undefined
    for (let index = 1; index <= extraDoneBuilds; index += 1) {
      const slug = `finished-${index}`
      await createBuild(store, slug, 'done')
      if (index === 2) {
        finishedClaimedSeq = await recordObservation(
          store,
          slug,
          'obs-fin2',
          'claimed on a finished build',
        )
      }
    }

    const harvestObservations: { build: string; seq: number }[] = [
      { build: 'blocked', seq: claimedSeq },
      { build: 'done-claimed', seq: doneClaimedSeq },
    ]
    if (finishedClaimedSeq !== undefined) {
      harvestObservations.push({ build: 'finished-2', seq: finishedClaimedSeq })
    }
    await store.appendRepo(REPO, {
      actor: KERNEL,
      type: 'harvest.started',
      payload: {
        run: 'harvest-1',
        observations: harvestObservations,
        scan: { kind: 'harvest-scan', rev: 0 },
      },
    })
    return store
  }

  test('the dashboard snapshot is byte-identical to the legacy algorithm over every lifecycle shape', async () => {
    // Finished builds with observations ride in the fixtures: the legacy
    // algorithm still reads every history, so it remains the oracle for rows
    // even as finished builds accumulate (AC 3).
    const store = await seedDashboardStore(3)
    const legacy = await legacySnapshot({ store, repo: REPO, clock })
    const snapshot = await getOperatorDashboard({ store, repo: REPO, clock })
    // The blocked build holds no slot (SPEC §12 "What holds a slot"). The
    // fixtures carry no `build.created`, as an older server's would: every
    // slot state is unknown.
    expect(snapshot.model.capacity).toEqual({
      configured: 7,
      occupied: 2,
      effective: 7,
      borrowingNodes: [],
      slots: {},
    })
    // The legacy oracle has no capacity projection: its active counter is
    // every nonterminal build, the blocked one included.
    expect(legacy.model.active).toEqual({ current: 3, limit: 7 })
    expect(snapshot.model.active).toEqual({ current: 2, limit: 7 })
    expect(snapshot).toEqual({
      ...legacy,
      model: {
        ...legacy.model,
        active: snapshot.model.active,
        capacity: snapshot.model.capacity,
      },
    })

    // Explicit assertions on the snapshot's shape, so a future change that
    // makes BOTH paths drift together still fails here (AC 1).
    expect(snapshot.generatedAt).toBe(now.toISOString())
    expect(snapshot.settingsHeader).toEqual({
      intake: true,
      repositoryPaused: false,
      defaultAutoMerge: true,
      harvestPaused: false,
    })
    expect(snapshot.model.builds.map((build) => build.slug)).toEqual([
      'aborted',
      'blocked',
      'queued',
      'running',
    ])
    expect(snapshot.model.queued).toBe(2)
    expect(snapshot.model.triage).toBe(6)
    expect(snapshot.model).not.toHaveProperty('observations')
    expect(snapshot.model.warningLines).toEqual(['role warning', 'operator warning'])
    const statuses = new Map(snapshot.model.builds.map((build) => [build.slug, build.status]))
    expect(statuses.get('running')).toBe('running')
    expect(statuses.get('blocked')).toBe('blocked')
    expect(statuses.get('queued')).toBe('queued')
    expect(statuses.get('aborted')).toBe('cleaning')
    const pinnedRow = snapshot.model.builds.find((build) => build.slug === 'running')!
    expect(pinnedRow.effectiveConfigRev).toBe(3)
    expect(pinnedRow.pipelineSource).toEqual({ ref: 'branch-head', commit: 'a'.repeat(40) })
    expect(pinnedRow.steps.map((step) => step.label)).toContain('verify:postgres')
    expect(snapshot.model.builds.find((build) => build.slug === 'blocked')?.blockers).toEqual([
      'which spec scope?',
    ])
    expect(snapshot.model.builds.find((build) => build.slug === 'merged')).toBeUndefined()
  })

  test('one snapshot reads persisted row facts, repository facts, one open-build listing, and writes nothing', async () => {
    // More finished builds than rendered rows: seven `done` builds, one of
    // them carrying a pinned artifact that must NOT be fetched.
    const raw = await seedDashboardStore(4)
    await raw.putArtifact('finished-1', {
      kind: BUILD_EFFECTIVE_CONFIG_ARTIFACT,
      content: effectiveBuildConfigContent(pinnedPipelineConfig()),
      metadata: { revision: 5, run: 'new' },
    })
    const rowBuilds = ['aborted', 'blocked', 'queued', 'running']

    const counting = countingStore(raw)
    counting.counts.clear() // seeding used the raw store; count the snapshot only
    const snapshot = await getOperatorDashboard({ store: counting.store, repo: REPO, clock })
    expect(snapshot.model.builds.map((build) => build.slug)).toEqual(rowBuilds)

    // Fixed metadata reads plus one persisted repository projection and one
    // persisted fact read per rendered build. Pinned-config reads stay gated
    // to those same builds; actual SQL row costs are checked separately.
    expect(counting.counts.get('listBuilds') ?? 0).toBe(0)
    expect(counting.counts.get('getRepo')).toBe(1)
    expect(counting.counts.get('getRepoStateEvents') ?? 0).toBe(0)
    expect(counting.counts.get('getRepoArtifact')).toBe(1)
    expect(counting.counts.get('getRepoBuildDigests') ?? 0).toBe(0)
    expect(counting.counts.get('listOpenBuilds')).toBe(1)
    expect(counting.eventSlugs).toHaveLength(rowBuilds.length)
    expect([...counting.eventSlugs].sort()).toEqual(rowBuilds)
    expect(counting.counts.get('getArtifact')).toBe(rowBuilds.length)
    expect([...counting.artifactSlugs].sort()).toEqual(rowBuilds)
    // The done build's pinned artifact is never fetched.
    expect(counting.artifactSlugs).not.toContain('finished-1')

    // No store writes, including creating or locking the repository record (AC 5).
    for (const method of MUTATING_STORE_METHODS) {
      expect(counting.counts.get(method) ?? 0).toBe(0)
    }
  })

  test('a build in its abort-cleanup window renders a cleaning row; once cleanup is recorded the snapshot never reads it', async () => {
    const raw = await seedDashboardStore(0)
    const before = countingStore(raw)
    const cleaning = await getOperatorDashboard({ store: before.store, repo: REPO, clock })
    expect(cleaning.model.builds.find((build) => build.slug === 'aborted')?.status).toBe('cleaning')
    expect(before.eventSlugs).toContain('aborted')

    await raw.append('aborted', {
      actor: DISPATCHER,
      type: 'build.completed',
      payload: { outcome: 'abandoned' },
    })
    const after = countingStore(raw)
    const settled = await getOperatorDashboard({ store: after.store, repo: REPO, clock })
    expect(settled.model.builds.find((build) => build.slug === 'aborted')).toBeUndefined()
    expect(after.eventSlugs).not.toContain('aborted')
  })

  test('adding finished builds does not increase the snapshot store round trips (AUT-487)', async () => {
    // AC 1: with a fixed set of row-rendering builds, adding done builds
    // that carry no unclaimed observations must not increase the number of
    // store calls one snapshot makes.
    const run = async (extraDone: number) => {
      const raw = await seedDashboardStore(extraDone)
      const counting = countingStore(raw)
      counting.counts.clear() // seeding used the raw store; count the snapshot only
      const snapshot = await getOperatorDashboard({ store: counting.store, repo: REPO, clock })
      return { counting, snapshot }
    }
    const small = await run(0)
    const large = await run(4)

    // Same store contents for the visible dashboard: rows and the
    // triage count are unchanged (AC 3).
    expect(large.snapshot.model.builds.map((build) => build.slug)).toEqual(
      small.snapshot.model.builds.map((build) => build.slug),
    )
    expect(large.snapshot.model.triage).toBe(small.snapshot.model.triage)

    // Per-method call counts are identical across the two finished-build
    // counts, including the single open-build listing.
    const methods = new Set([...small.counting.counts.keys(), ...large.counting.counts.keys()])
    for (const method of methods) {
      expect(large.counting.counts.get(method) ?? 0).toBe(small.counting.counts.get(method) ?? 0)
    }
    expect(small.counting.counts.get('listOpenBuilds')).toBe(1)
    expect(large.counting.counts.get('listOpenBuilds')).toBe(1)
    // Finished builds never have their history read.
    expect(small.counting.eventSlugs).not.toContain('finished-1')
    expect(large.counting.eventSlugs).not.toContain('finished-4')
  })

  test('a terminal done build skips the pinned effective-config read in getOperatorBuild', async () => {
    // AUT-496 (AC 1): a terminal build whose dashboardRow is null must not
    // read its pinned effective-config artifact — the read's result could
    // never be surfaced. The visible result (detail) is identical to today's.
    const raw = await seedDashboardStore()
    await raw.putArtifact('merged', {
      kind: BUILD_EFFECTIVE_CONFIG_ARTIFACT,
      content: effectiveBuildConfigContent(pinnedPipelineConfig()),
      metadata: { revision: 5, run: 'new' },
    })
    const counting = countingStore(raw) // seeding used the raw store; counts start empty

    const view = await getOperatorBuild({ store: counting.store, repo: REPO, slug: 'merged', now })
    expect(view.dashboardRow).toBeNull()

    // The pinned artifact is never fetched.
    expect(counting.counts.get('getArtifact') ?? 0).toBe(0)
    expect(counting.artifactSlugs).not.toContain('merged')

    // The visible result is identical to the legacy projection: the detail is
    // the plain status projection, and nothing else about it changed.
    const record = (await raw.getBuild('merged'))!
    const events = await raw.getEvents('merged')
    expect(view.detail).toEqual(projectDetail(record, events, now))

    // Full read budget for one getOperatorBuild call on a done build.
    expect(counting.counts.get('getBuild')).toBe(1)
    expect(counting.counts.get('getEvents') ?? 0).toBe(0)
    expect(counting.counts.get('getRepo') ?? 0).toBe(1)
    expect(counting.counts.get('getRepoStateEvents') ?? 0).toBe(0)
    expect(counting.counts.get('getRepoArtifact')).toBe(1)
    for (const method of MUTATING_STORE_METHODS) {
      expect(counting.counts.get(method) ?? 0).toBe(0)
    }
  })

  test('a terminal aborted build still reads and surfaces its pinned config in getOperatorBuild', async () => {
    // AUT-496 (AC 2 boundary): aborted builds are terminal but project a
    // non-null `cleaning` row, so the gate must NOT skip their pinned read.
    const raw = await seedDashboardStore()
    await raw.putArtifact('aborted', {
      kind: BUILD_EFFECTIVE_CONFIG_ARTIFACT,
      content: effectiveBuildConfigContent(pinnedPipelineConfig()),
      metadata: {
        revision: 5,
        run: 'new',
        pipelineSource: { ref: 'base', commit: 'b'.repeat(40) },
      },
    })
    const counting = countingStore(raw)

    const view = await getOperatorBuild({ store: counting.store, repo: REPO, slug: 'aborted', now })
    // An aborted build renders a cleaning row with no steps at all
    // (`projectBuild`'s abortProgress early return), so a pinned-step
    // assertion here can never pass — the decoration is the visible proof.
    expect(view.dashboardRow).not.toBeNull()
    expect(view.dashboardRow!.status).toBe('cleaning')
    expect(view.dashboardRow!.steps).toEqual([])
    expect(view.dashboardRow!.effectiveConfigRev).toBe(5)
    expect(view.dashboardRow!.pipelineSource).toEqual({ ref: 'base', commit: 'b'.repeat(40) })

    // The boundary guard: the pinned artifact was read exactly once.
    expect(counting.counts.get('getArtifact')).toBe(1)
    expect(counting.artifactSlugs).toEqual(['aborted'])
  })

  test('a snapshot for a repository the store has never seen answers the no-run state and writes nothing', async () => {
    const raw = new MemoryBuildStore({ clock })
    const counting = countingStore(raw)
    const snapshot = await getOperatorDashboard({ store: counting.store, repo: REPO, clock })
    expect(snapshot.model.configuration).toBe('no-dispatcher-run')
    expect(snapshot.model.builds).toEqual([])
    expect(snapshot.model.queued).toBe(0)
    expect(counting.counts.get('getRepoArtifact') ?? 0).toBe(0)
    for (const method of MUTATING_STORE_METHODS) {
      expect(counting.counts.get(method) ?? 0).toBe(0)
    }
    expect(await raw.getRepo(REPO)).toBeNull()
  })

  test('a repository with no dispatcher run keeps its journal-reduced controls', async () => {
    const store = new MemoryBuildStore({ clock })
    await store.ensureRepo(REPO)
    await store.appendRepo(REPO, {
      actor: humanActor('operator'),
      type: 'dispatcher.pause-set',
      payload: { enabled: true },
    })
    await store.appendRepo(REPO, {
      actor: humanActor('operator'),
      type: 'dispatcher.intake-set',
      payload: { enabled: false },
    })
    const snapshot = await getOperatorDashboard({ store, repo: REPO, clock })
    expect(snapshot.model.configuration).toBe('no-dispatcher-run')
    expect(snapshot.settingsHeader).toEqual({
      intake: false,
      repositoryPaused: true,
      defaultAutoMerge: false,
      harvestPaused: snapshot.model.harvestPaused,
    })
  })

  describe('queue count (#1278)', () => {
    /** Every surface's queue count for the repository's current facts: the
     * shared helper, the terminal/overview header, the web repository frame,
     * and the operator dashboard. */
    async function queueCounts(store: MemoryBuildStore): Promise<number[]> {
      const facts = (await readRepositoryFacts(store, REPO)).value
      return [
        repositoryQueueDepth(facts),
        repositoryDashboardHeader({
          repo: REPO,
          status: facts.status!,
          config: config(7, 11),
          repositoryFacts: facts,
          capacityBuilds: [],
          states: [],
          now,
        }).queued,
        projectRepositoryFrame(REPO, facts).frame.repository?.queued ?? -1,
        (await getOperatorDashboard({ store, repo: REPO, clock })).model.queued,
      ]
    }

    async function tick(store: MemoryBuildStore, run: string, queued: number) {
      await store.appendRepo(REPO, {
        actor: DISPATCHER,
        type: 'dispatcher.tick-completed',
        payload: {
          run,
          queued,
          counters,
          janitorDiagnostics: [],
          ticketDiagnostics: [],
          creationDiagnostics: [],
          dependencyDiagnostics: [],
        },
      })
    }

    test('a run that starts, yields, and stops cannot displace the lease holder’s scan', async () => {
      const store = new MemoryBuildStore({ clock })
      await publishRun(store, 'holder', config(7, 11))
      await recordTicketScan(store, 11)
      await tick(store, 'holder', 11)
      await publishRun(store, 'yielded', config(7, 11))
      await store.appendRepo(REPO, {
        actor: DISPATCHER,
        type: 'dispatcher.tick-yielded',
        payload: { run: 'yielded', holder: 'holder' },
      })
      await store.appendRepo(REPO, {
        actor: DISPATCHER,
        type: 'dispatcher.run-stopped',
        payload: { run: 'yielded', outcome: 'normal' },
      })
      // Since #1279 the reduced status also stays on the holder; the queue
      // depth no longer depends on it either way.
      expect((await readRepositoryFacts(store, REPO)).value.status?.run).toBe('holder')
      expect(await queueCounts(store)).toEqual([11, 11, 11, 11])

      // A later scan, as after a claim, is what every surface reports next.
      await recordTicketScan(store, 10)
      expect(await queueCounts(store)).toEqual([10, 10, 10, 10])
    })

    test('a repository with no recorded ticket scan reports 0, whatever a tick published', async () => {
      expect(repositoryQueueDepth(repositoryReadFactsReducer.reduce([]))).toBe(0)
      const store = new MemoryBuildStore({ clock })
      await publishRun(store, 'holder', config(7, 11))
      await tick(store, 'holder', 5)
      expect(await queueCounts(store)).toEqual([0, 0, 0, 0])
    })
  })

  test('reads that need configuration refuse a repository with no run as no-dispatcher-run', async () => {
    const store = new MemoryBuildStore({ clock })
    await createBuild(store, 'early', 'queued')
    const error = await getOperatorBuild({ store, repo: REPO, slug: 'early', now }).catch(
      (caught) => caught,
    )
    expect(error).toBeInstanceOf(OperatorQueryError)
    expect(error).toMatchObject({
      code: 'no-dispatcher-run',
      message: `effective config unavailable for repository "${REPO}": no dispatcher run is recorded`,
    })
    const { buildRegistry } = await import('./registry')
    const failure = await buildRegistry({ store, clock })
      .call('builds.get', { repo: REPO, slug: 'early' })
      .catch((caught) => caught)
    expect((failure as { body: unknown }).body).toMatchObject({
      kind: 'conflict',
      code: 'no-dispatcher-run',
    })
  })

  test('dashboard reports every durable effective-config failure as a typed query error', async () => {
    const noRun = new MemoryBuildStore({ clock })
    expect((await getOperatorDashboard({ store: noRun, repo: REPO, clock })).model).toMatchObject({
      configuration: 'no-dispatcher-run',
    })

    for (const content of [undefined, '{not json', JSON.stringify({ capacity: 'wrong' })]) {
      const store = new MemoryBuildStore({ clock })
      await store.ensureRepo(REPO)
      if (content !== undefined) {
        await store.putRepoArtifact(REPO, { kind: 'dispatcher-effective-config', content })
      }
      await store.appendRepo(REPO, {
        actor: DISPATCHER,
        type: 'dispatcher.run-started',
        payload: {
          run: 'new',
          pid: 200,
          effectiveConfig: { kind: 'dispatcher-effective-config', rev: 0 },
          roleWarnings: [],
        },
      })
      const error = await getOperatorDashboard({ store, repo: REPO, clock }).catch(
        (caught) => caught,
      )
      expect(error).toBeInstanceOf(OperatorQueryError)
      expect(error).toMatchObject({ code: 'effective-config-unavailable' })
      if (content === undefined) expect(error.message).toContain('is not retrievable')
    }
  })
})

test('operator build detail exposes dispatcher execution-no-progress escalation', async () => {
  const store = new MemoryBuildStore()
  await publishRun(store, 'guard-run', config(2, 5))
  await createBuild(store, 'empty', 'active')
  const question = '3 empty executions; dispatcher expected verify:unit'
  await store.append('empty', {
    actor: DISPATCHER,
    type: 'escalation.raised',
    payload: {
      id: 'empty-guard',
      phase: 'setup',
      source: 'policy',
      policyCause: 'execution-no-progress',
      question,
    },
  })
  const result = await getOperatorBuild({ store, repo: REPO, slug: 'empty', now: new Date() })
  expect(result.dashboardRow).toMatchObject({ status: 'blocked', blockers: [question] })
  expect(JSON.stringify(result)).toContain(question)
})

test('operator dashboard recovers every forge failure from the journal after routine notices', async () => {
  const store = new MemoryBuildStore({ clock })
  await publishRun(store, 'new', config(1, 5))
  for (const check of ['squash', 'rebase'] as const)
    await store.appendRepo(REPO, {
      actor: DISPATCHER,
      type: 'dispatcher.forge-readiness-failed',
      payload: {
        run: 'new',
        forge: 'github',
        rootBranch: 'main',
        check,
        detail: `${check} disabled`,
        remediation: `Enable ${check}`,
      },
    })
  await store.appendRepo(REPO, {
    actor: humanActor('operator'),
    type: 'dispatcher.operator-reported',
    payload: { run: 'new', level: 'info', message: 'routine notice' },
  })
  const result = await getOperatorDashboard({ store, repo: REPO, clock })
  const json = JSON.stringify(result)
  expect(json).toContain('Enable squash')
  expect(json).toContain('Enable rebase')
  const { buildRegistry } = await import('./registry')
  const registry = buildRegistry({ store, clock })
  const response = await registry.call('repository.status', { repo: REPO })
  expect(JSON.stringify(response)).toContain('Enable squash')
  expect(JSON.stringify(response)).toContain('Enable rebase')
})

test('operator integration counts agree with terminal polling without completed history reads', async () => {
  const { DashboardBuildPollCache } = await import('../cli/dashboard/poll')
  const store = new MemoryBuildStore({ clock })
  const cfg = config(4, 5)
  await publishRun(store, 'integration-run', cfg)
  const ticket = { source: 'file', id: 'NODE' }
  await store.createBuild({
    slug: 'node',
    repo: REPO,
    ticket,
    created: {
      actor: DISPATCHER,
      type: 'build.created',
      payload: { repo: REPO, ticket, kind: 'node', baseBranch: 'main' },
    },
  })
  await store.append('node', {
    actor: DISPATCHER,
    type: 'integration.observed',
    payload: { openChildren: ['CHILD'], contributions: ['landed'], diagnostics: [] },
  })
  await store.createBuild({
    slug: 'landed',
    repo: REPO,
    ticket: { source: 'file', id: 'LANDED', title: 'Completed contribution' },
  })
  await store.append('landed', {
    actor: DISPATCHER,
    type: 'build.completed',
    payload: { outcome: 'merged' },
  })
  await store.createBuild({
    slug: 'child',
    repo: REPO,
    ticket: { source: 'file', id: 'CHILD', title: 'Child title' },
    created: {
      actor: DISPATCHER,
      type: 'build.created',
      payload: {
        repo: REPO,
        ticket: { source: 'file', id: 'CHILD', title: 'Child title' },
        kind: 'work',
        baseBranch: 'ab-node/node',
        target: { ticket, build: 'node' },
      },
    },
  })
  const cache = new DashboardBuildPollCache(store, REPO, cfg)
  for (const started of [false, true]) {
    if (started)
      await store.append('child', {
        actor: KERNEL,
        type: 'runner.attached',
        payload: { instance: 'child', host: 'test' },
      })
    const terminal = await cache.refresh()
    const operator = await getOperatorDashboard({ store, repo: REPO, clock })
    const expected = terminal.builds.find((b) => b.slug === 'node')!.integrationRow!
    expect(operator.model.builds.find((b) => b.slug === 'node')!.integrationRow).toEqual(expected)
    expect(operator.model.builds.find((b) => b.slug === 'node')!.integrationDetail).toEqual(
      terminal.builds.find((b) => b.slug === 'node')!.integrationDetail,
    )
    expect(
      terminal.builds
        .find((b) => b.slug === 'node')!
        .integrationDetail?.children.find((c) => c.landed),
    ).toMatchObject({ id: 'LANDED', title: 'Completed contribution', state: 'merged' })
    const expanded = await getOperatorBuild({ store, repo: REPO, slug: 'node', now: clock() })
    expect(expanded.dashboardRow?.integrationDetail).toEqual(
      operator.model.builds.find((b) => b.slug === 'node')?.integrationDetail,
    )
    expect(expanded.dashboardRow?.integrationRow).toEqual(expected)
    if (started)
      expect(
        expanded.dashboardRow?.integrationDetail?.children.find((c) => c.id === 'CHILD')?.title,
      ).toBe('Child title')
    expect(expected.children).toMatchObject({
      known: true,
      building: started ? 1 : 0,
      queued: started ? 0 : 1,
    })
  }
  const detail = await getOperatorBuild({ store, repo: REPO, slug: 'node', now: clock() })
  expect(detail.dashboardRow!.tree!.children).toEqual(['CHILD'])
  expect(detail.dashboardRow!.steps.map((s) => s.label)).toContain('merge')
})

test('operator reduced attention exposes own-build read gates without a raw-event filter', async () => {
  const store = new MemoryBuildStore()
  await publishRun(store, 'read-gate-run', config(2, 5))
  await createBuild(store, 'read-gate', 'active')
  const question = 'Repair CLI/store access then retry'
  await store.append('read-gate', {
    actor: KERNEL,
    type: 'phase.deferral-escalated',
    payload: {
      id: 'esc_read',
      session: 's_read',
      phase: 'plan',
      round: 1,
      evidenceSeq: 1,
      refs: ['own-build-read:1'],
      question,
    },
  })
  const result = await getOperatorBuild({ store, repo: REPO, slug: 'read-gate', now: new Date() })
  expect(result.dashboardRow).toMatchObject({ status: 'blocked', blockers: [question] })
  expect(JSON.stringify(result)).toContain(question)
})

test('repository-only handoff settlement and completion agree in snapshot and detail', async () => {
  const { handoffEvents } = await import('../../../../tools/handoff-capture')
  const store = new MemoryBuildStore({ clock })
  await publishRun(store, 'dispatch', config(4, 5))
  await createBuild(store, 'active', 'active')
  const append = async (event: ReturnType<typeof handoffEvents>[number]) => {
    await store.appendRepo(REPO, {
      actor: event.actor,
      type: event.type,
      payload: event.payload,
    } as import('../events/repository').RepositoryEventWrite)
  }
  for (const event of handoffEvents('active')) await append(event)
  for (const stage of ['active', 'settled', 'completed'] as const) {
    if (stage !== 'active') await append(handoffEvents('active', stage).at(-1)!)
    const snapshot = await getOperatorDashboard({ store, repo: REPO, clock })
    const detail = await getOperatorBuild({ store, repo: REPO, slug: 'active', now })
    expect(detail.dashboardRow?.draining).toBe(stage === 'active' ? true : undefined)
    expect(snapshot.model.builds[0]?.draining).toBe(detail.dashboardRow?.draining)
    expect(snapshot.model.handoffs?.length).toBe(stage === 'completed' ? undefined : 1)
    expect(detail.dashboardRow?.status).toBe('running')
  }
})

for (const enabled of [false, true]) {
  test(`both operator config readers accept historical snapshots enabled=${enabled}`, async () => {
    const store = new MemoryBuildStore()
    await store.ensureRepo(REPO)
    const input = historicalEffectiveConfig(enabled)
    const content = JSON.stringify(input)
    await store.putRepoArtifact(REPO, { kind: 'dispatcher-effective-config', content })
    expect(
      decodeEffectiveConfig(new TextEncoder().encode(content), 'legacy').orchestrator.enabled,
    ).toBe(enabled)
    const sandbox = await orchestratorConfig(store, REPO, 'hosted')
    expect(sandbox?.orchestrator.enabled ?? false).toBe(enabled)
    if (sandbox) expect(sandbox.orchestrator.sandbox.idleMinutes).toBe(7)
    expect(
      new TextDecoder().decode(
        (await store.getRepoArtifact(REPO, 'dispatcher-effective-config'))!.content,
      ),
    ).toBe(content)
    ;(input.orchestrator as Record<string, unknown>).typo = true
    await store.putRepoArtifact(REPO, {
      kind: 'dispatcher-effective-config',
      content: JSON.stringify(input),
    })
    expect(() =>
      decodeEffectiveConfig(new TextEncoder().encode(JSON.stringify(input)), 'bad'),
    ).toThrow('invalid')
    await expect(orchestratorConfig(store, REPO, 'hosted')).rejects.toThrow('invalid')
  })
}

test('the sandbox gate resolves an unset enabled per host; an explicit value wins', async () => {
  const ready = '[tickets]\nsource = "file"\nreadyState = "ready"\n'
  const cases: [string, { hosted: boolean; local: boolean }][] = [
    [effectiveBuildConfigContent(parseConfig(ready)), { hosted: true, local: false }],
    [
      effectiveBuildConfigContent(parseConfig(`${ready}[orchestrator]\nenabled = false\n`)),
      { hosted: false, local: false },
    ],
    // The older-release shape: an explicit `enabled: false` stays disabled.
    [JSON.stringify(historicalEffectiveConfig(false)), { hosted: false, local: false }],
    [
      effectiveBuildConfigContent(parseConfig(`${ready}[orchestrator]\nenabled = true\n`)),
      { hosted: true, local: true },
    ],
  ]
  for (const [content, expected] of cases) {
    const store = new MemoryBuildStore()
    await store.ensureRepo(REPO)
    await store.putRepoArtifact(REPO, { kind: 'dispatcher-effective-config', content })
    expect(await sandboxToolsListed(store, REPO)).toBe(expected.hosted)
    for (const host of ['hosted', 'local'] as const) {
      const gate = await readOrchestratorGate(store, REPO, host)
      expect(gate.enabled).toBe(expected[host])
      if (!gate.enabled) expect(gate.reason).toBe('orchestrator-disabled')
    }
  }
})

test('MCP build event pages traverse several pages without gaps or duplication', async () => {
  const { MemoryBuildStore } = await import('../store/memory')
  const { buildRegistry } = await import('./registry')
  const store = new MemoryBuildStore()
  const repo = 'paged-operator',
    slug = 'paged-operator'
  await store.createBuild({ repo, slug })
  for (let i = 0; i < 600; i++)
    await store.append(slug, { actor: KERNEL, type: 'build.paused', payload: {} })
  const registry = buildRegistry({ store })
  const seen: number[] = []
  let cursor = 0
  for (;;) {
    const page = (await registry.call('builds.events', { repo, slug, cursor, waitSeconds: 0 })) as {
      events: { seq: number }[]
      cursor: number
      hasMore: boolean
    }
    expect(page.events.length).toBeLessThanOrEqual(256)
    seen.push(...page.events.map((e) => e.seq))
    cursor = page.cursor
    if (!page.hasMore) break
  }
  expect(seen).toEqual(Array.from({ length: 600 }, (_, i) => i + 1))
})

test('the no-dispatcher-run dashboard poll reads no event rows once warm', async () => {
  const { noDispatcherRunDashboardBudget } = await import('../testing/reduced-read-budget')
  await noDispatcherRunDashboardBudget()
})

test('repository.events pages a large journal backlog in bounded, disjoint reads', async () => {
  const { repositoryEventsReadBudget } = await import('../testing/reduced-read-budget')
  expect(await repositoryEventsReadBudget()).toBe(4)
})

test('repository.events baselines without a cursor, filters to attention and maps an expired cursor', async () => {
  const { buildRegistry, RegistryError } = await import('./registry')
  const { REPOSITORY_TAIL_WINDOW } = await import('../store/event-reads')
  const store = new MemoryBuildStore({ clock })
  await store.ensureRepo(REPO)
  const registry = buildRegistry({ store, clock })
  expect(await registry.call('repository.events', { repo: REPO })).toEqual({
    events: [],
    cursor: 0,
    hasMore: false,
  })
  await store.appendRepo(REPO, {
    actor: DISPATCHER,
    type: 'ticket.handed-back',
    payload: {
      ticket: { source: 'fake', id: 'T-1' },
      build: 'b',
      cause: 'abort',
      state: 'Ready',
      role: 'ready',
    },
  })
  await store.appendRepo(REPO, {
    actor: DISPATCHER,
    type: 'ticket.handback-settled',
    payload: { build: 'b' },
  })
  const attention = (await registry.call('repository.events', { repo: REPO, cursor: 0 })) as {
    events: { type: string }[]
    cursor: number
  }
  expect(attention.events.map((event) => event.type)).toEqual(['ticket.handed-back'])
  expect(attention.cursor).toBe(2)
  const all = (await registry.call('repository.events', {
    repo: REPO,
    cursor: 0,
    filter: 'all',
  })) as { events: { type: string }[] }
  expect(all.events.map((event) => event.type)).toEqual([
    'ticket.handed-back',
    'ticket.handback-settled',
  ])
  await expect(registry.call('repository.events', { repo: REPO, waitSeconds: 31 })).rejects.toThrow(
    RegistryError,
  )
  for (let i = 0; i < REPOSITORY_TAIL_WINDOW + 1; i++)
    await store.appendRepo(REPO, {
      actor: humanActor('operator'),
      type: 'dispatcher.intake-set',
      payload: { enabled: true },
    })
  const expired = await registry
    .call('repository.events', { repo: REPO, cursor: 0 })
    .catch((e) => e)
  expect(expired).toBeInstanceOf(RegistryError)
  expect((expired as InstanceType<typeof RegistryError>).body.code).toBe('cursor-too-old')
})

test('builds.control accepts an abort destination and reason, and refuses them on other actions', async () => {
  const { buildRegistry, RegistryError } = await import('./registry')
  const { buildControlRequestSchema } = await import('./protocol')
  expect(
    buildControlRequestSchema.parse({ action: 'abort', to: 'ready', reason: 'waiting' }),
  ).toEqual({ action: 'abort', to: 'ready', reason: 'waiting' })
  expect(buildControlRequestSchema.safeParse({ action: 'pause', to: 'ready' }).success).toBe(false)
  expect(buildControlRequestSchema.safeParse({ action: 'abort', to: 'backlog' }).success).toBe(
    false,
  )
  const store = new MemoryBuildStore({ clock })
  await store.createBuild({
    slug: 'aborting',
    repo: REPO,
    ticket: { source: 'fake', id: 'T-1' },
    created: {
      actor: DISPATCHER,
      type: 'build.created',
      payload: { ticket: { source: 'fake', id: 'T-1' }, repo: REPO, baseBranch: 'main' },
    },
  })
  await store.append('aborting', { actor: KERNEL, type: 'build.paused', payload: {} })
  const registry = buildRegistry({ store, clock })
  const refused = await registry
    .call(
      'builds.control',
      { repo: REPO, slug: 'aborting', action: 'pause', to: 'ready' },
      { identity: 'operator' },
    )
    .catch((error) => error)
  expect(refused).toBeInstanceOf(RegistryError)
  const result = (await registry.call(
    'builds.control',
    { repo: REPO, slug: 'aborting', action: 'abort', to: 'ready', reason: 'waiting on T-2' },
    { identity: 'operator' },
  )) as { event: { type: string; payload: unknown } }
  expect(result.event).toMatchObject({
    type: 'build.abort-requested',
    payload: { to: 'ready', reason: 'waiting on T-2' },
  })
})

test('operator reads of active work cost the same however many builds have settled (#1230)', async () => {
  const { openBuildListingReadBudget } = await import('../testing/reduced-read-budget')
  const open = { records: 3, digests: 3 }
  const listing = { getReducerValue: 3, getRepo: 1, listOpenBuilds: 1 }
  // The escalated done build adds the `doneEscalations` rollup read, its record
  // and its saved facts (#1372).
  const attention = {
    getArtifact: 1,
    getBuild: 1,
    getReducerValue: 11,
    getRepo: 6,
    getRepoArtifact: 1,
    getRepoHighWater: 1,
    listOpenBuilds: 2,
  }
  // Pinned before slot-state reporting (#1341): reporting it adds no store call.
  expect(await openBuildListingReadBudget()).toEqual({
    active: { ...open, calls: listing },
    queued: { ...open, calls: listing },
    landings: {
      ...open,
      calls: { getArtifact: 1, getReducerValue: 3, getRepo: 1, listOpenBuilds: 1 },
    },
    dashboard: {
      ...open,
      records: 4,
      calls: {
        getArtifact: 4,
        getBuild: 1,
        getReducerValue: 6,
        getRepo: 1,
        getRepoArtifact: 1,
        listOpenBuilds: 1,
      },
    },
    status: {
      ...open,
      calls: { getReducerValue: 6, getRepo: 4, getRepoArtifact: 1, listOpenBuilds: 1 },
    },
    attention: { records: 7, digests: 6, calls: attention },
    get: {
      records: 1,
      digests: 0,
      calls: { getArtifact: 1, getBuild: 1, getReducerValue: 2, getRepo: 1, getRepoArtifact: 1 },
    },
    capacity: { ...open, calls: { getReducerValue: 2, listOpenBuilds: 1 } },
    attentionAtHead: {
      records: 7,
      digests: 6,
      calls: { ...attention, getRepositoryTail: 1 },
    },
  })
})
