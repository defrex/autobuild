import {
  reverseClosure,
  storeLandingSource,
  probeEvidence,
  type PresenceProbe,
} from '../kernel/change-presence'
import type { Ticket, TicketPriority } from '../ports/types'
import { upgradeGenerationWrites } from './upgrade-generations'
import { restoreReplay } from '../kernel/replay-retention'
import { reducerValueForClient } from '../store/remote/compatibility'
import { RELEASED_CLIENTS } from '../store/remote/released-clients'
import { missingAccountCredentials, reconcileMissingAccounts } from '../accounts/availability'
import { decideNextFromFacts } from '../kernel/engine'
import { slotRequest, type CapacityBuild } from '../kernel/dispatch-capacity'
import { proveTargetLineage } from '../kernel/target-lineage'
import { nodeRestackLog } from '../kernel/generators/node-restack-log'
import { REPLACED_HEADS_CAP } from '../kernel/read-facts'
import { observeTarget } from '../kernel/target-observation'
import { autoMergeDeferralObservation } from '../kernel/auto-merge'
import { mkdtemp, writeFile, rm } from 'node:fs/promises'
import { AsyncLocalStorage } from 'node:async_hooks'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { DashboardBuildPollCache } from '../cli/dashboard/poll'
import { inPresentationRead } from '../cli/dashboard/refresh'
import { abDispatch } from '../cli/dispatch'
import { createInvocationBudget } from '../processes/invocation-budget'
import { createTerminalModeController } from '../cli/terminal-restore'
import { randomUuids } from '../ids'
import { ScriptedAgentRunner, defaultTurnResult } from '../ports/runner/fake'
import { Dispatcher, defaultTriageState, emptyTickReport } from '../processes/dispatcher'
import { boundedStateCount } from '../ports/tickets/states'
import { FakeTicketSource } from '../ports/tickets/fake'
import { FakeWorkspaceProvider } from '../ports/workspace/fake'
import { FakeForge } from '../ports/forge/fake'
import { sequentialIds } from '../ids'
import { parseConfig } from '../config/load'
import {
  getOperatorDashboard,
  listOperatorBuilds,
  getOperatorBuild,
  getRepositoryStatus,
} from '../operator/query'
import { buildRegistry } from '../operator/registry'
import { expect } from 'bun:test'
import type { BuildStore, LandingQuery } from '../store/types'
import type { TicketRef } from '../ontology'
import { KERNEL, DISPATCHER, humanActor } from '../events/envelope'
import {
  readBuildFacts,
  readBuildStreamSeed,
  readDispatchBudget,
  readRepositoryFacts,
  readForgeHealth,
  readDoneEscalations,
  readRepositoryAttention,
  readBuildDigests,
  readPersistedBuildDigest,
  readDispatcherRunFacts,
  readOpenTick,
  readHostedHarvestAuthority,
} from '../store/reduced-reads'
import { decideHostedHarvestAuthority } from '../processes/harvest-execution-state'
import { RepoViewStore } from '../processes/repo-view'
import { settlePendingPublication } from '../cli/publication-settlement'
import {
  readLaunchFence,
  refreshSummaryBoundary,
  settleSummaryRequests,
  summaryHandoffPending,
} from '../cli/pr-summary-publication'
import { ForgeRequestDeferred } from '../ports/forge-request-context'
import { abWatch, decodeCursor } from '../cli/watch'
import { abWait } from '../cli/wait'
import { TRIAGE_COUNT_REFRESH_MS } from '../cli/triage-count-sampler'
import type { Exec } from '../ports/workspace/git-worktree'
export { syntheticPresenceObservation } from './presence-history'

export interface ReducedReadCosts {
  events: number
  metadata: number
  bytes: number
  historicalEvents: number
  history?: { repo: string; through: number }
}
const repo = '/reduced-read-budget'
const slug = 'reduced-budget'
const exec: Exec = async (args) =>
  args[1] === 'remote'
    ? { stdout: '', stderr: 'no origin', exitCode: 2 }
    : { stdout: `${repo}/.git\n${repo}/.git\n${repo}\n`, stderr: '', exitCode: 0 }

/** Shared actual-consumer scenario. Costs must instrument SQL statement results,
 * including private reducer storage, rather than just public getEvents calls. */
export async function reducedReadBudget(opts: {
  store: BuildStore
  costs: ReducedReadCosts
  fresh: () => Promise<BuildStore>
  storeRef?: string
}) {
  const { store, costs } = opts
  await store.ensureRepo(repo)
  const config = parseConfig(
    '[tickets]\nsource="file"\nreadyState="ready"\n[verify]\nsteps=[]\n[finalize]\nsteps=[]',
  )
  const { verify: _verify, finalize: _finalize, ...root } = config
  const configArtifact = await store.putRepoArtifact(repo, {
    kind: 'dispatcher-effective-config',
    content: JSON.stringify({ ...root, verify: { steps: [] }, finalize: { steps: [] } }),
  })
  await store.appendRepo(repo, {
    actor: DISPATCHER,
    type: 'dispatcher.run-started',
    payload: {
      run: 'budget-run',
      pid: 1,
      roleWarnings: [],
      effectiveConfig: { kind: configArtifact.kind, rev: configArtifact.revision },
    },
  })
  await store.createBuild({ slug, repo })
  // Recovery artifacts must never be consulted for an already-present commit,
  // including through fresh adapter instances.
  for (const client of [store, await opts.fresh()]) {
    let replayReads = 0
    const recoveryStore = new Proxy(client, {
      get(target, property) {
        if (property === 'getArtifact')
          return async (...args: Parameters<BuildStore['getArtifact']>) => {
            replayReads++
            return target.getArtifact(...args)
          }
        const value = Reflect.get(target, property)
        return typeof value === 'function' ? value.bind(target) : value
      },
    })
    const recovery = {
      store: recoveryStore,
      slug,
      workspacePath: repo,
      forge: new FakeForge(),
      exec,
    }
    expect(await restoreReplay(recovery, 'a'.repeat(40))).toBe(true)
    expect(replayReads).toBe(0)
    expect(
      await restoreReplay(
        { ...recovery, exec: async () => ({ stdout: '', stderr: '', exitCode: 1 }) },
        'a'.repeat(40),
      ),
    ).toBe(false)
    expect(replayReads).toBe(1)
  }

  await store.append(slug, {
    actor: KERNEL,
    type: 'runner.attached',
    payload: { instance: 'budget', host: 'host' },
  })
  await store.append(slug, {
    actor: KERNEL,
    type: 'finalize.completed',
    payload: { pr: { number: 7, url: 'https://example.test/7', headSha: 'abc' } },
  })
  await store.append(slug, {
    actor: KERNEL,
    type: 'landing.decided',
    payload: {
      candidate: { head: 'abc', parent: 'base', cycle: '1' },
      from: 'leaf',
      into: { kind: 'root' },
      labels: [],
      mode: 'consent',
      rule: { default: true },
    },
  })
  const gateCommand = await store.append(slug, {
    actor: humanActor('human'),
    type: 'build.auto-merge-requested',
    payload: {},
  })
  await store.append(
    slug,
    autoMergeDeferralObservation(
      { code: 'repository-auto-merge-disabled', detail: 'disabled' },
      7,
      gateCommand.seq,
      'historical-gate',
    ),
  )
  const revisedSlug = 'revised-reconcile-budget'
  const revisedRepo = `${repo}/revised`
  await store.ensureRepo(revisedRepo)
  await store.createBuild({ slug: revisedSlug, repo: revisedRepo })
  await store.append(revisedSlug, {
    actor: DISPATCHER,
    type: 'spec.imported',
    payload: { artifact: { kind: 'spec', rev: 0 }, ticket: { source: 'file', id: revisedSlug } },
  })
  await store.append(revisedSlug, {
    actor: KERNEL,
    type: 'reconcile.started',
    payload: { attempt: 1, baseSha: 'base' },
  })
  const escalation = await store.append(revisedSlug, {
    actor: KERNEL,
    type: 'escalation.raised',
    payload: {
      id: 'revision',
      source: 'policy',
      policyCause: 'phase-attempt-limit',
      phase: 'reconcile',
      question: 'Revise?',
    },
  })
  await store.append(revisedSlug, {
    actor: humanActor('human'),
    type: 'escalation.answered',
    payload: { id: 'revision', answer: 'Revised', resolution: 'revise-spec' },
  })
  await store.append(revisedSlug, {
    actor: KERNEL,
    type: 'spec.revised',
    payload: { artifact: { kind: 'spec', rev: 1 }, escalation: escalation.seq },
  })
  const targetForge = new FakeForge()
  const target = 'a'.repeat(40)
  await observeTarget({
    store,
    forge: targetForge,
    slug,
    branch: 'main',
    sha: target,
    actor: KERNEL,
  })
  const reset = () => {
    costs.events = 0
    costs.metadata = 0
    costs.bytes = 0
  }
  let repositoryBytes: number | undefined
  let deferredScanProbe: { metadata: number; bytes: number } | undefined
  for (const length of [32, 256]) {
    for (let i = 0; i < length; i++) {
      await store.append(slug, {
        actor: humanActor('human'),
        type: 'build.auto-merge-requested',
        payload: {},
      })
      await store.append(revisedSlug, {
        actor: humanActor('human'),
        type: 'build.auto-merge-requested',
        payload: {},
      })
      await store.appendRepo(repo, {
        actor: humanActor('human'),
        type: 'dispatcher.intake-set',
        payload: { enabled: true },
      })
      const run = `old-${length}-${String(i).padStart(4, '0')}`
      await store.appendRepo(repo, {
        actor: DISPATCHER,
        type: 'dispatcher.run-started',
        payload: {
          run,
          pid: 1,
          roleWarnings: [],
          effectiveConfig: { kind: configArtifact.kind, rev: configArtifact.revision },
        },
      })
      await store.appendRepo(repo, {
        actor: DISPATCHER,
        type: 'dispatcher.run-stopped',
        payload: { run, outcome: 'normal' },
      })
    }
    await store.appendRepo(repo, {
      actor: DISPATCHER,
      type: 'dispatcher.run-started',
      payload: {
        run: 'budget-run',
        pid: 1,
        roleWarnings: [],
        effectiveConfig: { kind: configArtifact.kind, rev: configArtifact.revision },
      },
    })
    const {
      scan,
      scanSeq: _scanSeq,
      passState,
      ...stableFacts
    } = (await readRepositoryFacts(store, repo)).value
    // The first iteration introduces a scan and the dispatcher's pass state
    // (#1493); their fixed payloads are budgeted independently.
    expect(Buffer.byteLength(JSON.stringify(scan ?? null))).toBeLessThan(1_000_000)
    expect(Buffer.byteLength(JSON.stringify(passState ?? null))).toBeLessThan(1_000)
    const factsBytes = Buffer.byteLength(JSON.stringify(stableFacts))
    if (repositoryBytes !== undefined) expect(factsBytes).toBeLessThan(repositoryBytes + 512)
    repositoryBytes = factsBytes
    // A credential limit seen outside the dispatcher joins the saved
    // repository value; it adds no read to the guarded-call health check.
    await store.appendRepo(repo, {
      actor: KERNEL,
      type: 'forge.credential-limited',
      payload: {
        forge: 'github',
        process: 'build-runner budget',
        credential: 'unauthenticated',
        missingCredential: 'GITHUB_TOKEN and GH_TOKEN are unset',
        message: 'API rate limit exceeded',
        resetAt: new Date(Date.parse('2026-01-01T00:00:00.000Z') + length * 1000).toISOString(),
      },
    })
    // Warm persisted values independently of any consumer instance.
    await readBuildStreamSeed(store, slug)
    await readBuildFacts(store, slug)
    await readBuildFacts(store, revisedSlug)
    await readRepositoryFacts(store, repo)
    await readForgeHealth(store, repo)
    await readBuildDigests(store, repo)
    await readRepositoryAttention(store, repo)
    const handle = await opts.fresh()
    const cold = new Proxy(handle, {
      get(target, key) {
        if (key === 'close') return async () => {}
        const value = Reflect.get(target, key, target)
        return typeof value === 'function' ? value.bind(target) : value
      },
    })
    // Explicit operation multiplication on fresh handles at both history sizes.
    // Unchanged reduced reads never acquire historical event rows.
    for (const operations of [1, 8]) {
      reset()
      for (let n = 0; n < operations; n++) {
        const canonical = await cold.getReducerValue(
          { kind: 'build', slug },
          { reducer: 'buildReadFacts' },
        )
        for (const release of RELEASED_CLIENTS) {
          const unknownLatest = structuredClone(canonical)
          if (
            unknownLatest.value &&
            typeof unknownLatest.value === 'object' &&
            'state' in unknownLatest.value
          ) {
            const state = unknownLatest.value.state as Record<string, unknown>
            state.lastEvent = {
              type: 'future.optional-display',
              seq: canonical.cursor,
              payload: {},
            }
          }
          const projected = reducerValueForClient(
            { version: release.version, projects: release.projects ?? false },
            'buildReadFacts',
            unknownLatest,
          )
          expect(projected.cursor).toBe(canonical.cursor)
        }
        await readBuildFacts(cold, slug)
        const revised = (await readBuildFacts(cold, revisedSlug)).value
        expect(decideNextFromFacts(revised.state, revised.log, config)).toEqual({
          kind: 'run-phase',
          phase: 'reconcile',
          round: 1,
          reconcile: { attempt: 1 },
        })
        expect(
          await observeTarget({
            store: cold,
            forge: targetForge,
            slug,
            branch: 'main',
            sha: target,
            actor: KERNEL,
          }),
        ).toBe('unchanged')
        // Latest per (forge, process): repeated limits replace, never accumulate.
        expect((await readRepositoryFacts(cold, repo)).value.forgeCredentialLimits).toHaveLength(1)
      }
      expect(costs.events).toBe(0)
      expect(costs.metadata).toBeLessThan(operations * 20)
    }
    // The guarded-call health check stays clear and flat per call beside
    // a saved credential limit.
    for (const operations of [1, 8]) {
      reset()
      for (let n = 0; n < operations; n++) {
        expect(await readForgeHealth(cold, repo)).toBeUndefined()
      }
      expect(costs.events).toBe(0)
      expect(costs.metadata).toBeLessThan(operations * 10)
    }
    // Account holds survive fresh consumers and reconcile without idle journal reads or writes.
    const missing = missingAccountCredentials(
      { billing: { kind: 'claude-subscription', credentialEnv: 'BILLING_TOKEN' } },
      {},
      'project-secrets',
    )
    await reconcileMissingAccounts(
      missing,
      (await readRepositoryFacts(store, repo)).value.missingAccounts,
      (event) => store.appendRepo(repo, event),
    )
    await readRepositoryFacts(store, repo) // durable reducer advances exactly once
    const heldPosition = await store.getRepoHighWater(repo)
    reset()
    for (let tick = 0; tick < 8; tick++) {
      const fresh = await opts.fresh()
      // The harness owns the shared connection; these are fresh adapter facades.
      const facts = (await readRepositoryFacts(fresh, repo)).value
      expect(Object.keys(facts.missingAccounts)).toEqual(['billing'])
      await reconcileMissingAccounts(missing, facts.missingAccounts, (event) =>
        fresh.appendRepo(repo, event),
      )
    }
    expect(costs.events).toBe(0)
    expect(await store.getRepoHighWater(repo)).toBe(heldPosition)
    await reconcileMissingAccounts(
      [],
      (await readRepositoryFacts(store, repo)).value.missingAccounts,
      (event) => store.appendRepo(repo, event),
    )
    await readRepositoryFacts(store, repo)
    await readRepositoryAttention(store, repo)
    reset()
    expect((await readRepositoryFacts(cold, repo)).value.missingAccounts).toEqual({})
    expect(costs.events).toBe(0)
    // A new dashboard on every invocation must use canonical persisted facts,
    // even after the build exceeds the hosted page cap. Warm and cold polls
    // select zero event rows at either history length once the
    // `doneEscalations` rollup has its one saved reduction.
    await readDoneEscalations(store, repo)
    reset()
    for (let invocation = 0; invocation < 3; invocation++) {
      const dashboard = new DashboardBuildPollCache(cold, repo, config)
      expect((await dashboard.refresh()).states.get(slug)?.status).toBe('running')
      await dashboard.refresh()
    }
    expect(costs.events).toBe(0)
    expect(costs.metadata).toBeLessThan(100)
    await coldDispatchOnceBudget(store, cold, length, costs)
    await coldDispatchOnceBudget(store, cold, length, costs, true)
    await coldDispatchOnceBudget(store, cold, length, costs, true, true)
    await coldDispatchOnceBudget(store, cold, length, costs, false, false, true)
    reset()
    const view = new RepoViewStore(cold, { repo })
    await view.refresh()
    expect((await view.buildFacts(slug)).state.pr?.number).toBe(7)
    expect((await view.buildState(slug)).status).toBe('running')
    expect(costs.events).toBe(0)
    expect(costs.metadata).toBeLessThan(100)

    let scanTime = 1000
    const dispatcher = () =>
      new Dispatcher({
        store: cold,
        repo,
        config,
        tickets: new FakeTicketSource([]),
        workspaces: new FakeWorkspaceProvider({ root: '/budget-workspaces', mode: 'logical' }),
        forge: new FakeForge(),
        ids: sequentialIds(),
        clock: () => new Date(scanTime),
        exec,
        launchRunner: async () => 'scheduled',
      })
    // Both lengths carry the dispatcher's bounded pass state (#1493) before
    // the deferred-scan probe, so the probe compares history alone.
    await dispatcher().tick({ acceptNewWork: false })
    await dispatcher().observeReady()
    // A fresh journal anchor per length keeps the cadence counts identical.
    const latest = (await readRepositoryFacts(cold, repo)).value.scan
    if (latest === undefined) throw new Error('missing ticket scan fact')
    await store.appendRepo(repo, {
      actor: DISPATCHER,
      type: 'dispatcher.ticket-scan-completed',
      payload: { ...latest, startedAt: new Date(scanTime).toISOString() },
    })
    const scanSeq = (await readRepositoryFacts(cold, repo)).value.scanSeq
    let cadenceReads = 0
    let cadenceWrites = 0
    const countedHandle = async () => {
      const freshHandle = await opts.fresh()
      const counted = new Proxy(freshHandle, {
        get(target, key) {
          if (key === 'getScanCadence')
            return async (...args: Parameters<BuildStore['getScanCadence']>) => {
              cadenceReads++
              return target.getScanCadence(...args)
            }
          if (key === 'putScanCadence')
            return async (...args: Parameters<BuildStore['putScanCadence']>) => {
              cadenceWrites++
              return target.putScanCadence(...args)
            }
          const value = Reflect.get(target, key)
          return typeof value === 'function' ? value.bind(target) : value
        },
      })
      return { freshHandle, counted }
    }
    const scanDispatcher = (counted: BuildStore) =>
      new Dispatcher({
        store: counted,
        repo,
        config,
        tickets: new FakeTicketSource([]),
        workspaces: new FakeWorkspaceProvider({ root: '/budget-workspaces', mode: 'logical' }),
        forge: new FakeForge(),
        ids: sequentialIds(),
        clock: () => new Date(scanTime),
        exec,
        launchRunner: async () => 'scheduled',
      })
    // While the journal measurement alone proves the scan is not due, fresh
    // processes make no cadence request and read no event rows.
    const anchorTime = scanTime
    let deferred: { metadata: number; bytes: number } | undefined
    for (let k = 1; k < 6; k++) {
      scanTime = anchorTime + k * 10_000
      const { freshHandle, counted } = await countedHandle()
      reset()
      await scanDispatcher(counted).observeReady()
      deferred ??= { metadata: costs.metadata, bytes: costs.bytes }
      expect(costs.events).toBe(0)
      expect(cadenceReads).toBe(0)
      expect((await readRepositoryFacts(freshHandle, repo)).value.scanSeq).toBe(scanSeq)
    }
    if (deferredScanProbe === undefined) deferredScanProbe = deferred
    else {
      // Flat with history: the repository facts value is bounded, as above.
      expect(deferred!.metadata).toBe(deferredScanProbe!.metadata)
      expect(deferred!.bytes).toBeLessThan(deferredScanProbe!.bytes + 512)
    }
    // At the interval the row is consulted; the unchanged scan advances only it.
    scanTime = anchorTime + 60_000
    {
      const { freshHandle, counted } = await countedHandle()
      reset()
      await scanDispatcher(counted).observeReady()
      expect(costs.events).toBe(0)
      expect(cadenceReads).toBe(1)
      expect(cadenceWrites).toBe(1)
      expect(deferred!.metadata).toBeLessThan(costs.metadata)
      expect((await readRepositoryFacts(freshHandle, repo)).value.scanSeq).toBe(scanSeq)
    }
    for (let interval = 0; interval < 3; interval++) {
      const { freshHandle, counted } = await countedHandle()
      const observe = () => scanDispatcher(counted).observeReady()
      scanTime += 30_000
      reset()
      await observe()
      expect(costs.events).toBe(0)
      expect(costs.metadata).toBeLessThan(100)
      scanTime += 30_000
      reset()
      await observe()
      expect(costs.events).toBe(0)
      expect(costs.metadata).toBeLessThan(100)
      expect((await readRepositoryFacts(freshHandle, repo)).value.scanSeq).toBe(scanSeq)
    }
    expect(cadenceReads).toBe(7)
    expect(cadenceWrites).toBe(4)
    await dispatcher().tick({ acceptNewWork: false })
    await getOperatorDashboard({ store: cold, repo, clock: () => new Date(1000) })
    reset()
    await dispatcher().tick({ acceptNewWork: false })
    await getOperatorDashboard({ store: cold, repo, clock: () => new Date(1000) })
    await listOperatorBuilds({ store: cold, repo, scope: 'all', now: new Date(1000) })
    await getOperatorBuild({ store: cold, repo, slug, now: new Date(1000) })
    await getRepositoryStatus(cold, repo, new Date(1000))
    await buildRegistry({ store: cold, clock: () => new Date(1000) }).call('builds.get', {
      repo,
      slug,
    })
    expect(costs.events).toBe(0)
    expect(costs.metadata).toBeLessThan(400)
    expect(costs.bytes).toBeLessThan(1_000_000)

    // A fresh watch must suppress historical gate attention despite armed
    // consent at registration, including its first event-bearing poll.
    reset()
    let ticks = 0
    let time = 0
    const out: string[] = []
    await abWatch({
      targetRepo: repo,
      env: {},
      exec,
      storeRef: opts.storeRef ?? '/budget',
      openStore: () => cold,
      slugs: [slug],
      json: true,
      timeout: '2',
      now: () => new Date(time),
      stdout: (line) => out.push(line),
      stderr: () => {},
      delay: async () => {
        time += 1000
        if (++ticks === 1)
          await store.append(slug, {
            actor: humanActor('human'),
            type: 'build.auto-merge-cancelled',
            payload: {},
          })
      },
    })
    expect(out).toHaveLength(1)
    const cursor = JSON.parse(out[0]!).cursor
    expect(
      decodeCursor(cursor, { store: opts.storeRef ?? '/budget', repo }).deliveredAttention,
    ).toEqual([JSON.stringify([slug, 7])])
    expect(costs.events).toBeLessThanOrEqual(4)
    expect(costs.metadata).toBeLessThan(100)

    await store.append(slug, {
      actor: humanActor('human'),
      type: 'build.auto-merge-requested',
      payload: {},
    })
    await readBuildStreamSeed(store, slug)
    reset()
    let discoveryTick = 0
    time = 0
    const discovered = new Proxy(cold, {
      get(target, key) {
        if (key === 'listBuilds')
          return async () => (discoveryTick === 0 ? [] : target.listBuilds())
        const value = Reflect.get(target, key, target)
        return typeof value === 'function' ? value.bind(target) : value
      },
    })
    const discoveryOut: string[] = []
    await abWatch({
      targetRepo: repo,
      env: {},
      exec,
      storeRef: opts.storeRef ?? '/budget',
      openStore: () => discovered,
      json: true,
      timeout: '3',
      now: () => new Date(time),
      stdout: (line) => discoveryOut.push(line),
      stderr: () => {},
      delay: async () => {
        time += 1000
        if (++discoveryTick === 2)
          await store.append(slug, {
            actor: humanActor('human'),
            type: 'build.auto-merge-cancelled',
            payload: {},
          })
      },
    })
    expect(discoveryOut).toHaveLength(1)
    // A fresh process's repository tail past the saved snapshot includes the
    // one pass state the dispatcher recorded (#1493).
    expect(costs.events).toBeLessThanOrEqual(7)
    expect(costs.metadata).toBeLessThan(180)

    // Wait applies its current gate-attention policy instead of watch suppression.
    const immediateCommand = await store.append(slug, {
      actor: humanActor('human'),
      type: 'build.auto-merge-requested',
      payload: {},
    })
    await store.append(
      slug,
      autoMergeDeferralObservation(
        { code: 'repository-auto-merge-disabled', detail: 'disabled' },
        7,
        immediateCommand.seq,
        `gate-wait-${length}`,
      ),
    )
    await readBuildStreamSeed(store, slug)
    reset()
    const waitOut: string[] = []
    const result = await abWait({
      targetRepo: repo,
      env: {},
      exec,
      storeRef: opts.storeRef ?? '/budget',
      openStore: () => cold,
      slugs: [slug],
      forValues: ['attention'],
      json: true,
      now: () => new Date(time),
      stdout: (line) => waitOut.push(line),
      stderr: () => {},
    })
    expect(result).toBe(0)
    expect(JSON.parse(waitOut[0]!).observation.pr.number).toBe(7)
    expect(costs.events).toBe(0)
    expect(costs.metadata).toBeLessThan(40)
    const waitCommand = await store.append(slug, {
      actor: humanActor('human'),
      type: 'build.auto-merge-requested',
      payload: {},
    })
    await readBuildStreamSeed(store, slug)
    reset()
    let waitTick = 0
    time = 0
    const polled: string[] = []
    const waited = await abWait({
      targetRepo: repo,
      env: {},
      exec,
      storeRef: opts.storeRef ?? '/budget',
      openStore: () => cold,
      slugs: [slug],
      forValues: ['attention'],
      json: true,
      timeout: '4',
      now: () => new Date(time),
      stdout: (line) => polled.push(line),
      stderr: () => {},
      delay: async () => {
        time += 1000
        // The first pass stays idle; the next delivers the first event batch.
        if (++waitTick === 1) {
          expect(costs.events).toBe(0)
          expect(costs.metadata).toBeLessThan(40)
        }
        if (waitTick === 2) {
          expect(costs.events).toBe(0)
          await store.append(
            slug,
            autoMergeDeferralObservation(
              { code: 'repository-auto-merge-disabled', detail: 'disabled' },
              7,
              waitCommand.seq,
              `gate-poll-${length}`,
            ),
          )
        }
      },
    })
    expect(waited).toBe(0)
    expect(waitTick).toBe(2)
    expect(JSON.parse(polled[0]!).observation.pr.number).toBe(7)
    expect(costs.events).toBeLessThanOrEqual(2)
    expect(costs.metadata).toBeLessThan(50)
  }
  // Fresh status readers reuse saved values even after long unrelated history.
  // Check both absence and a no-holder, empty-drain unfinished handoff.
  for (const handoff of [false, true]) {
    if (handoff) {
      for (const write of upgradeGenerationWrites(1000).slice(0, -1))
        await store.appendRepo(repo, write)
    }
    await getRepositoryStatus(store, repo, new Date(1000))
    for (let request = 0; request < 3; request++) {
      const fresh = await opts.fresh()
      reset()
      const status = await getRepositoryStatus(fresh, repo, new Date(1000))
      expect(status.dispatcherRunning).toBe(
        Boolean(
          status.dispatcher.holder ||
            status.dispatcher.expiredHolder ||
            status.upgradeStatus.handoff,
        ),
      )
      if (handoff) expect(status.dispatcherRunning).toBe(true)
      expect(costs.events).toBe(0)
      expect(costs.metadata).toBeLessThan(40)
    }
  }
}

/** Same SQL-instrumented harness, with indexed receipt reads rather than a
 * growing reduced receipt map. Both warmed and fresh processes pay per gap. */
export async function targetLineageReadBudget(opts: {
  store: BuildStore
  costs: ReducedReadCosts
  fresh: () => Promise<BuildStore>
}) {
  const { store, costs } = opts
  const node = 'lineage-budget'
  const oid = (n: number) => n.toString(16).padStart(40, '0')
  await store.createBuild({ slug: node, repo, branch: 'ab-node/lineage-budget' })
  const log = nodeRestackLog()
  for (const event of log.slice(0, 2)) await store.append(node, event)
  for (let i = 1; i <= 3; i++)
    for (const event of log.slice(2)) {
      const payload = JSON.parse(
        JSON.stringify(event.payload)
          .replaceAll('node-tx', `tx-${i}`)
          .replaceAll('a'.repeat(40), oid(i))
          .replaceAll('c'.repeat(40), oid(i + 1)),
      )
      await store.append(node, { actor: event.actor, type: event.type, payload })
    }
  const forge = new FakeForge()
  for (let i = 1; i <= 4; i++) forge.seedCommit(oid(i))
  const bytes = new Map<number, number>()
  let paddingEvents = 0
  let paddingTransaction = 100
  for (const length of [100, 10_000]) {
    // Grow receipt count as well as journal length. Every padding publication
    // is a complete valid transaction with a disjoint previous-head key.
    while (paddingEvents < length) {
      const id = paddingTransaction++
      for (const event of log.slice(2)) {
        const payload = JSON.parse(
          JSON.stringify(event.payload)
            .replaceAll('node-tx', `padding-${id}`)
            .replaceAll('a'.repeat(40), oid(id * 2))
            .replaceAll('c'.repeat(40), oid(id * 2 + 1)),
        )
        await store.append(node, { actor: event.actor, type: event.type, payload })
        paddingEvents++
      }
    }
    const gapStart = 50_000 + length
    for (let i = 0; i < 3; i++) {
      for (const event of log.slice(2)) {
        const payload = JSON.parse(
          JSON.stringify(event.payload)
            .replaceAll('node-tx', `gap-${length}-${i}`)
            .replaceAll('a'.repeat(40), oid(gapStart + i * 2))
            .replaceAll('c'.repeat(40), oid(gapStart + i * 2 + 1)),
        )
        await store.append(node, { actor: event.actor, type: event.type, payload })
      }
      forge.seedCommit(oid(gapStart + i * 2))
      forge.seedCommit(oid(gapStart + i * 2 + 1))
      if (i > 0) forge.seedCommit(oid(gapStart + i * 2), [oid(gapStart + i * 2 - 1)])
    }
    for (const reader of [store, await opts.fresh()]) {
      costs.events = costs.metadata = costs.bytes = 0
      const proof = await proveTargetLineage({
        store: reader,
        forge,
        node,
        branch: 'ab-node/lineage-budget',
        from: oid(gapStart),
        sha: oid(gapStart + 5),
      })
      expect(proof?.receipts).toHaveLength(3)
      expect(costs.events).toBe(4) // exact first receipt, then three reverse cursor reads
      expect(costs.metadata).toBeLessThan(12)
      if (length === 100) bytes.set(0, costs.bytes)
      else expect(costs.bytes).toBeLessThanOrEqual(bytes.get(0)! + 100)
    }
    for (const reader of [store, await opts.fresh()])
      for (const gap of [1, 3]) {
        costs.events = costs.metadata = costs.bytes = 0
        const proof = await proveTargetLineage({
          store: reader,
          forge,
          node,
          branch: 'ab-node/lineage-budget',
          from: oid(4 - gap),
          sha: oid(4),
        })
        expect(proof?.receipts).toHaveLength(gap)
        expect(costs.events).toBe(gap)
        expect(costs.metadata).toBeLessThan(12)
        if (length === 100) bytes.set(gap, costs.bytes)
        else expect(costs.bytes).toBeLessThanOrEqual(bytes.get(gap)! + 100)
      }
  }
}

/** Exercise the real outer DispatchLoop with a new invocation identity, either
 * once or for cold and warmed interactive ticks. Only shared values are warmed:
 * no parameterized run value may hide a cold replay. */
/** A finalize request parked behind its forge-rejection escalation costs the
 * same at every journal length and reads no event rows while nothing changes:
 * no provider probe, description read or forge request per tick. */
export async function finalizePrRejectionReadBudget(opts: {
  store: BuildStore
  costs: ReducedReadCosts
  fresh: () => Promise<BuildStore>
}) {
  const { store, costs } = opts
  const build = 'finalize-rejection-budget'
  const branch = `ab/${build}`
  const sha = 'f'.repeat(40)
  await store.createBuild({ slug: build, repo, branch })
  await store.append(build, {
    actor: DISPATCHER,
    type: 'build.created',
    payload: { ticket: { source: 'file', id: 'BUDGET-PR' }, repo, baseBranch: 'main' },
  })
  await store.append(build, {
    actor: KERNEL,
    type: 'workspace.provisioned',
    payload: {
      provider: 'vercel-sandbox',
      remote: true,
      ref: 'sandbox-budget',
      branch,
      base: { source: 'remote', sha: 'e'.repeat(40) },
    },
  })
  const description = await store.putArtifact(build, {
    kind: 'pr-description',
    content: '# Budget\n\nBody.\n',
  })
  await store.append(build, {
    actor: { kind: 'agent', role: 'finalize', session: 'budget-finalize' },
    type: 'publication.requested',
    payload: {
      operation: 'finalize',
      branch,
      sha,
      description: { kind: description.kind, rev: description.revision },
    },
  })
  const forge = new FakeForge()
  forge.setHeadSha(sha)
  forge.rejectNextOpenPr(422, 'Validation Failed: No commits between main and ab/x', 'GitHub')
  let probes = 0
  const settle = (reader: BuildStore) =>
    settlePendingPublication(
      {
        store: reader,
        storeRef: 'budget',
        publication: {
          isPublished: async () => {
            probes++
            return true
          },
          publish: async () => {},
        },
        forge,
        workspacePath: '/budget',
        checkoutless: true,
        exec: async () => ({ stdout: '', stderr: '', exitCode: 0 }),
        ids: sequentialIds(),
        runId: 'budget',
      },
      build,
    )
  await expect(settle(store)).rejects.toBeInstanceOf(ForgeRequestDeferred)
  const raised = async () =>
    (await store.getEvents(build)).filter((event) => event.type === 'escalation.raised').length
  expect(await raised()).toBe(1)
  const bytes = new Map<string, number>()
  let metadata: number | undefined
  let seeded = (await store.getEvents(build)).length
  for (const length of [100, 10_000]) {
    for (; seeded < length; seeded++)
      await store.append(build, {
        actor: humanActor('budget'),
        type: 'build.auto-merge-cancelled',
        payload: {},
      })
    for (const [name, reader] of [
      ['live', store],
      ['fresh', await opts.fresh()],
    ] as const) {
      // Catching up to the padded tail is allowed once per reader.
      await expect(settle(reader)).rejects.toBeInstanceOf(ForgeRequestDeferred)
      costs.events = costs.metadata = costs.bytes = 0
      probes = 0
      const attempts = forge.openPrAttempts
      for (let tick = 0; tick < 3; tick++)
        await expect(settle(reader)).rejects.toBeInstanceOf(ForgeRequestDeferred)
      expect(costs.events).toBe(0)
      expect(probes).toBe(0)
      expect(forge.openPrAttempts).toBe(attempts)
      if (length === 100) {
        metadata ??= costs.metadata
        expect(costs.metadata).toBeLessThan(20)
        bytes.set(name, costs.bytes)
      } else {
        // Seq digits grow in the saved value; allow 100 bytes per measured call.
        expect(costs.bytes).toBeLessThanOrEqual(bytes.get(name)! + 300)
      }
      expect(costs.metadata).toBe(metadata!)
    }
  }
  expect(forge.openPrAttempts).toBe(1)
  expect(await raised()).toBe(1)
}

/** Remote summary handoff: the dispatcher's launch fence and exit
 * classification plus the guest's coalescing boundary read reduced values
 * only, at constant cost in build length. */
export async function summaryHandoffReadBudget(opts: {
  store: BuildStore
  costs: ReducedReadCosts
  fresh: () => Promise<BuildStore>
}) {
  const { store, costs } = opts
  const build = 'summary-handoff-budget'
  const branch = `ab/${build}`
  await store.createBuild({ slug: build, repo, branch })
  await store.append(build, {
    actor: DISPATCHER,
    type: 'build.created',
    payload: { ticket: { source: 'file', id: 'BUDGET-SUMMARY' }, repo, baseBranch: 'main' },
  })
  await store.append(build, {
    actor: KERNEL,
    type: 'workspace.provisioned',
    payload: {
      provider: 'vercel-sandbox',
      remote: true,
      ref: 'sandbox-summary',
      branch,
      base: { source: 'remote', sha: 'e'.repeat(40) },
    },
  })
  const forge = new FakeForge()
  const pr = await forge.openPr({
    workspacePath: '/budget',
    head: branch,
    base: 'main',
    title: 'Budget',
    body: '',
  })
  await store.append(build, { actor: KERNEL, type: 'finalize.completed', payload: { pr } })
  await store.append(build, {
    actor: KERNEL,
    type: 'verify.started',
    payload: { step: 'unit', attempt: 1 },
  })
  await store.append(build, {
    actor: KERNEL,
    type: 'verify.completed',
    payload: { step: 'unit', attempt: 1, outcome: 'pass' },
  })
  const deps = (reader: BuildStore) => ({
    store: reader,
    forge,
    slug: build,
    workspacePath: '/budget',
    storeRef: 'budget',
    clock: () => new Date(),
  })
  // Launch fence, then the guest writes its request and exits.
  const fence = await readLaunchFence(store, build)
  expect(await refreshSummaryBoundary(deps(store))).toBe(true)
  expect(summaryHandoffPending((await readBuildFacts(store, build)).value, fence)).toBe(true)
  await settleSummaryRequests({ ...deps(store), holder: 'budget-host' })
  expect(forge.comments).toHaveLength(1)
  // One launch and exit: fence, completion classification, guest boundary.
  const sequence = async (reader: BuildStore, launchFence: number) => {
    const next = await readLaunchFence(reader, build)
    const pending = summaryHandoffPending((await readBuildFacts(reader, build)).value, launchFence)
    const yielded = await refreshSummaryBoundary(deps(reader), {
      continuesVerifyCycle: true,
      reassert: true,
    })
    return { next, pending, yielded }
  }
  const bytes = new Map<string, number>()
  let metadata: number | undefined
  let seeded = (await store.getEvents(build)).length
  for (const length of [100, 10_000]) {
    for (; seeded < length; seeded++)
      await store.append(build, {
        actor: humanActor('budget'),
        type: 'build.auto-merge-cancelled',
        payload: {},
      })
    for (const [name, reader] of [
      ['live', store],
      ['fresh', await opts.fresh()],
    ] as const) {
      // Catching up to the padded tail is allowed once per reader.
      const launchFence = (await sequence(reader, fence)).next
      costs.events = costs.metadata = costs.bytes = 0
      for (let exit = 0; exit < 3; exit++)
        expect(await sequence(reader, launchFence)).toEqual({
          next: launchFence,
          pending: false,
          yielded: false,
        })
      expect(costs.events).toBe(0)
      if (length === 100) {
        metadata ??= costs.metadata
        expect(costs.metadata).toBeLessThan(20)
        bytes.set(name, costs.bytes)
      } else {
        // Seq digits grow in the saved value; allow 100 bytes per measured call.
        expect(costs.bytes).toBeLessThanOrEqual(bytes.get(name)! + 300)
      }
      expect(costs.metadata).toBe(metadata!)
    }
  }
  // A guest-written request is the only new tail the next exit reads.
  const launchFence = await readLaunchFence(store, build)
  const fresh = await opts.fresh()
  await sequence(fresh, launchFence)
  await store.append(build, {
    actor: KERNEL,
    type: 'pr-summary.requested',
    payload: (await readBuildFacts(store, build)).value.summaryBoundary!,
  })
  for (const reader of [store, fresh]) {
    costs.events = 0
    expect((await sequence(reader, launchFence)).pending).toBe(true)
    expect(costs.events).toBeLessThanOrEqual(3)
  }
  expect(forge.comments).toHaveLength(1)
}

async function coldDispatchOnceBudget(
  store: BuildStore,
  cold: BuildStore,
  length: number,
  costs: ReducedReadCosts,
  interactive = false,
  outage = false,
  /** A bounded invocation whose work deadline passes during the tick's
   * first digest read: the stop adds no reads and still records the stop. */
  budgetStop = false,
) {
  const onceRepo = outage
    ? 'https://github.com/budget/outage-ticks'
    : interactive
      ? 'https://github.com/budget/interactive-ticks'
      : budgetStop
        ? 'https://github.com/budget/budget-stopped-once'
        : 'https://github.com/budget/cold-once'
  await store.ensureRepo(onceRepo)
  for (let i = 0; i < length; i++)
    await store.appendRepo(onceRepo, {
      actor: humanActor('human'),
      type: 'dispatcher.intake-set',
      payload: { enabled: false },
    })
  const boundary = (await readRepositoryFacts(store, onceRepo)).cursor
  await readForgeHealth(store, onceRepo)
  const directory = await mkdtemp(join(tmpdir(), 'ab-cold-once-'))
  try {
    await writeFile(
      join(directory, 'autobuild.toml'),
      `[roles.default]
runtime = "claude"
[tickets]
source = "file"
readyState = "ready"
[verify]
steps = []
[finalize]
steps = []
`,
    )
    const acquisitions = { facts: 0, digests: 0 }
    const deadlines: (() => void)[] = []
    const budget = budgetStop
      ? createInvocationBudget({
          workDeadlineAt: 1000 + 210_000,
          hardDeadlineAt: 1000 + 240_000,
          now: () => 1000,
          timers: {
            setTimeout: (handler) => deadlines.push(handler),
            clearTimeout: () => {},
          },
        })
      : undefined
    const stop = new AbortController()
    let ticks = 0
    let factsRefreshingWrites = 0
    let deferredAttempts = 0
    let tickAcquisitions = { facts: 0, digests: 0 }
    // The display-only triage sample is read only by a dispatcher that feeds
    // an interactive frontend, between ticks and at most once per
    // TRIAGE_COUNT_REFRESH_MS; no read ever lands inside a tick window.
    const startedAt = Date.now()
    let stateReads = 0
    let stateReadsInTick = 0
    let tickOpen = false
    const tickets = Object.assign(new FakeTicketSource([]), {
      countStates: async (names: readonly string[]) => {
        stateReads++
        if (tickOpen) stateReadsInTick++
        return names.map((name) => ({ name, tickets: 2 }))
      },
      listStates: async () => {
        throw new Error('the triage sample never lists ticket states')
      },
    })
    const checked = new Proxy(cold, {
      get(target, key) {
        if (interactive && key === 'beginRepoTick')
          return async (...args: Parameters<BuildStore['beginRepoTick']>) => {
            // Drain startup presentation before opening the kernel window.
            await new Promise((resolve) => setTimeout(resolve, 0))
            // Startup is outside the tick call budget, but must obey the same
            // no-history-replay rule after the prepared boundary.
            expect(costs.historicalEvents).toBe(0)
            acquisitions.facts = acquisitions.digests = factsRefreshingWrites = 0
            costs.events = costs.historicalEvents = 0
            tickOpen = true
            return target.beginRepoTick(...args)
          }
        if (interactive && key === 'finishRepoTick')
          return async (...args: Parameters<BuildStore['finishRepoTick']>) => {
            // Close the kernel window before the independent dashboard poll.
            tickAcquisitions = {
              ...acquisitions,
              facts: acquisitions.facts - factsRefreshingWrites,
            }
            try {
              if (outage && ticks === 0) throw new Error('budget tick write refused')
              return await target.finishRepoTick(...args)
            } finally {
              tickOpen = false
            }
          }
        if (interactive && key === 'appendRepo')
          return (...args: Parameters<BuildStore['appendRepo']>) => {
            // Cold readiness publishes a scan, and the pass records its state
            // (#1493); each refreshes its committed facts, separately from
            // acquiring the shared tick inputs.
            if (
              args[1].type === 'dispatcher.ticket-scan-completed' ||
              args[1].type === 'dispatcher.pass-state'
            )
              factsRefreshingWrites++
            if (outage && args[1].type === 'dispatcher.tick-failed') {
              deferredAttempts++
              if (ticks === 1) throw new Error('budget report write refused')
            }
            return target.appendRepo(...args)
          }
        // The interactive dashboard polls on its own timer, so under load its
        // reads can land inside a tick window; only the kernel's count.
        if (key === 'getRepoBuildDigests')
          return (...args: Parameters<BuildStore['getRepoBuildDigests']>) => {
            if (inPresentationRead()) return target.getRepoBuildDigests(...args)
            acquisitions.digests++
            if (budget !== undefined && acquisitions.digests === 1) {
              // The work deadline passes while this read is on the wire; the
              // budgeted fetch would reject it with the deadline.
              deadlines[0]!()
              return Promise.reject(budget.work.reason)
            }
            return target.getRepoBuildDigests(...args)
          }
        if (key === 'getReducerValue')
          return (...args: Parameters<BuildStore['getReducerValue']>) => {
            expect(['dispatcherRunFacts', 'openTick']).not.toContain(args[1].reducer)
            if (args[1].reducer === 'repositoryReadFacts' && !inPresentationRead())
              acquisitions.facts++
            return target.getReducerValue(...args)
          }
        const value = Reflect.get(target, key, target)
        return typeof value === 'function' ? value.bind(target) : value
      },
    })
    costs.events = 0
    costs.metadata = 0
    costs.bytes = 0
    costs.historicalEvents = 0
    costs.history = { repo: onceRepo, through: boundary }
    const run = `never-read-once-${length}`
    await abDispatch({
      targetRepo: directory,
      repo: onceRepo,
      env: {},
      exec: async (args) =>
        args[1] === 'remote'
          ? { stdout: `${onceRepo}.git\n`, stderr: '', exitCode: 0 }
          : {
              stdout: `${directory}/.git\n${directory}/.git\n${directory}\n`,
              stderr: '',
              exitCode: 0,
            },
      stdout: () => {},
      stderr: () => {},
      once: !interactive,
      plain: !interactive,
      signal: stop.signal,
      terminal: interactive
        ? {
            columns: 100,
            rows: 24,
            interactive: true,
            write: () => {},
            modes: createTerminalModeController(
              () => {},
              () => {},
            ),
          }
        : undefined,
      sleep: async (ms) => {
        if (outage && ticks < 2) expect(ms).toBeGreaterThanOrEqual(1000)
        // Drain the asynchronous launch gate before closing each tick window.
        await new Promise((resolve) => setTimeout(resolve, 0))
        expect(tickAcquisitions).toEqual({ facts: 1, digests: 1 })
        expect(stateReadsInTick).toBe(0)
        expect(stateReads).toBeLessThanOrEqual(
          interactive ? Math.ceil((Date.now() - startedAt) / TRIAGE_COUNT_REFRESH_MS) + 1 : 0,
        )
        if (interactive) expect(stateReads).toBeGreaterThan(0)
        expect(costs.historicalEvents).toBe(0)
        expect(costs.events).toBeLessThanOrEqual(32)
        // Prepare the newly written tick-completed tail, then prove an
        // unchanged read acquires zero rows.
        await readRepositoryFacts(cold, onceRepo)
        await readBuildDigests(cold, onceRepo)
        const rows = costs.events
        await readRepositoryFacts(cold, onceRepo)
        await readBuildDigests(cold, onceRepo)
        expect(costs.events).toBe(rows)
        if (++ticks === (outage ? 3 : 2)) stop.abort()
      },
      kernelRunId: run,
      ...(interactive ? { frontendStatus: true } : {}),
      ...(budget !== undefined ? { invocationBudget: budget } : {}),
      storeRef: '/budget',
      wire: () => ({
        store: checked,
        storeRef: '/budget',
        tickets,
        forge: new FakeForge(),
        workspaces: new FakeWorkspaceProvider({ root: '/once-workspaces', mode: 'logical' }),
        buildExecution: {
          start: () => {
            throw new Error('no builds in once budget')
          },
        },
        runtimes: {
          claude: {
            runner: new ScriptedAgentRunner({ script: () => defaultTurnResult() }),
            servesModels: [],
          },
        },
        ids: sequentialIds(),
        uuids: randomUuids(),
        clock: () => new Date(1000),
      }),
    })
    if (interactive) expect(ticks).toBe(outage ? 3 : 2)
    if (outage) expect(deferredAttempts).toBe(2)
    const finished = (await readRepositoryFacts(checked, onceRepo)).value.recentRuns.find(
      ([id]) => id === run,
    )?.[1]
    if (budget !== undefined) {
      expect(budget.work.aborted).toBe(true)
      expect(finished?.stop?.payload).toMatchObject({ outcome: 'normal', exitCode: 0 })
    } else expect(finished?.completed?.type).toBe('dispatcher.tick-completed')
    if (interactive) expect(finished?.completed?.payload).toMatchObject({ triage: 2 })
    else if (budget === undefined) expect(finished?.completed?.payload).not.toHaveProperty('triage')
    expect(finished?.stop?.type).toBe('dispatcher.run-stopped')
    // The same fresh invocation may fail before writing its start fact.
    expect(
      (await readDispatcherRunFacts(checked, onceRepo, `never-started-${length}`, false)).value,
    ).toEqual({})
    expect(await readOpenTick(checked, onceRepo, `never-started-${length}`, false)).toBe(false)
    expect(costs.historicalEvents).toBe(0)
    expect(costs.events).toBeLessThanOrEqual(32)
    expect(costs.metadata).toBeLessThan(300)
    expect(costs.bytes).toBeLessThan(1_000_000)
  } finally {
    delete costs.history
    await rm(directory, { recursive: true, force: true })
  }
}

/** SQL result instrumentation handles both raw object rows and Drizzle values. */
export function countHistoricalRows(costs: ReducedReadCosts, rows: unknown): number {
  if (!costs.history || !Array.isArray(rows)) return 0
  return rows.filter((row) => {
    const repo = Array.isArray(row) ? row[0] : row?.repo
    const seq = Number(Array.isArray(row) ? row[1] : row?.seq)
    return repo === costs.history!.repo && seq <= costs.history!.through
  }).length
}

/** Fresh remote processes must never turn catalog skew into history reads.
 * Callers instrument backing storage (including private checkpoint reads). */
export async function catalogSkewReadBudget(opts: {
  backing: BuildStore
  fresh: () => BuildStore
  repo: string
  slug: string
  reset: () => void
  eventRows: () => number
}) {
  const reads = [
    [{ kind: 'repo', repo: opts.repo }, { reducer: 'dispatchUpgrade' }],
    [{ kind: 'build', slug: opts.slug }, { reducer: 'buildReadFacts' }],
    [
      { kind: 'build', slug: opts.slug },
      { reducer: 'phaseFailures', args: { phase: 'plan', round: 1 } },
    ],
    [
      { kind: 'build', slug: opts.slug },
      { reducer: 'phaseFailures', args: { phase: 'verify:unit', round: 1 } },
    ],
  ] as const
  const expected = []
  for (const [scope, request] of reads)
    expected.push(await opts.backing.getReducerValue(scope, request))
  const batch = await opts.backing.getRepoBuildDigests(opts.repo)
  opts.reset()
  for (let i = 0; i < 3; i++) {
    const client = opts.fresh()
    for (const [index, [scope, request]] of reads.entries()) {
      const { catalogIdentity: _, ...answer } = await client.getReducerValue(scope, request)
      const { catalogIdentity: __, ...canonical } = expected[index]!
      expect(answer).toEqual(canonical)
    }
    expect(await client.getRepoBuildDigests(opts.repo)).toEqual(batch)
    await client.close()
  }
  expect(opts.eventRows()).toBe(0)
}

/** Real parked ticks, with array-result instrumentation beneath MemoryBuildStore's
 * public and private reducer reads. History is seeded and projections warmed
 * outside the measured interval; fresh dispatchers retain no pin cache. */
export async function parkedSweepReadBudget(opts: {
  store: import('../store/memory').MemoryBuildStore
  slugs: string[]
  dispatcher: () => Dispatcher
  pin: (slug: string) => Promise<void>
  advance: () => void
  repairBoundary?: () => Promise<void>
}) {
  const { store, slugs } = opts
  const dispatcherRepo = (await store.getBuild(slugs[0]!))!.repo
  const kind = 'build-runner-effective-config'
  const metrics = { meta: 0, bodies: 0, bytes: 0, historicalRows: 0 }
  const meta = store.getLatestArtifactMeta.bind(store)
  const get = store.getArtifact.bind(store)
  const pinBlobs = new Set(
    await Promise.all(slugs.map(async (slug) => (await get(slug, kind))!.meta.blobRef)),
  )
  const pinBytes = (await get(slugs[0]!, kind))!.content.byteLength
  let blobReads = 0
  const getBlob = store.blobs.get.bind(store.blobs)
  store.blobs.get = async (ref) => {
    if (pinBlobs.has(ref)) blobReads++
    return getBlob(ref)
  }
  store.getLatestArtifactMeta = async (...args) => {
    if (args[1] === kind) metrics.meta++
    return meta(...args)
  }
  // Store-retained history is read only by recovery, never by idle work.
  let retainedHistoryReads = 0
  store.getArtifact = async (...args) => {
    const result = await get(...args)
    if (args[1] === kind) {
      metrics.bodies++
      metrics.bytes += result?.content.byteLength ?? 0
    }
    if (/^(?:history-objects-|replay-v1-)/.test(args[1])) retainedHistoryReads++
    return result
  }
  const reset = () => {
    metrics.meta = metrics.bodies = metrics.bytes = metrics.historicalRows = blobReads = 0
  }
  const recoverySlug = 'lost-candidate-read-budget'
  await store.ensureRepo('/lost-candidate-read-budget')
  await store.createBuild({ slug: recoverySlug, repo: '/lost-candidate-read-budget' })
  const missing = '9'.repeat(40)
  const transaction = {
    id: 'lost',
    attempt: 1,
    branch: `ab/${recoverySlug}`,
    oldHead: 'a'.repeat(40),
    oldBase: 'b'.repeat(40),
    targetBase: 'c'.repeat(40),
    changeSha: 'd'.repeat(40),
    workspaceHead: 'a'.repeat(40),
    localBranchHead: 'a'.repeat(40),
    conflicted: true,
  }
  const request = await store.append(recoverySlug, {
    actor: KERNEL,
    type: 'publication.requested',
    payload: {
      operation: 'reconcile',
      branch: transaction.branch,
      sha: missing,
      rewrite: transaction,
      artifact: { kind: 'reconcile-notes', rev: 0 },
    },
  })
  await store.append(recoverySlug, {
    actor: DISPATCHER,
    type: 'publication.lost',
    payload: {
      request: request.seq,
      operation: 'reconcile',
      branch: transaction.branch,
      sha: missing,
      reason: 'replacement',
    },
  })
  await store.append(recoverySlug, {
    actor: KERNEL,
    type: 'publication.candidate-retired',
    payload: {
      request: request.seq,
      operation: 'reconcile',
      id: transaction.id,
      sha: missing,
      replacementId: 'replacement',
    },
  })
  // A remote-workspace candidate whose guest archive push and REST fallback are
  // refused: each retry reads the same bounded facts and appends nothing.
  const refusedSlug = 'refused-archive-read-budget'
  await store.ensureRepo('/refused-archive-read-budget')
  await store.createBuild({ slug: refusedSlug, repo: '/refused-archive-read-budget' })
  const candidate = '8'.repeat(40)
  await store.append(refusedSlug, {
    actor: DISPATCHER,
    type: 'workspace.provisioned',
    payload: {
      provider: 'vercel-sandbox',
      ref: 'refused-sandbox',
      path: '/vercel/sandbox/workspace',
      branch: `ab/${refusedSlug}`,
      base: { source: 'remote', sha: transaction.oldBase },
      remote: true,
    },
  })
  const refusedRequest = await store.append(refusedSlug, {
    actor: KERNEL,
    type: 'publication.requested',
    payload: {
      operation: 'reconcile',
      branch: `ab/${refusedSlug}`,
      sha: candidate,
      rewrite: { ...transaction, branch: `ab/${refusedSlug}` },
      artifact: { kind: 'reconcile-notes', rev: 0 },
    },
  })
  await store.append(refusedSlug, {
    actor: DISPATCHER,
    type: 'publication.lost',
    payload: {
      request: refusedRequest.seq,
      operation: 'reconcile',
      branch: `ab/${refusedSlug}`,
      sha: candidate,
      reason: 'replacement',
    },
  })
  const refusedAttempts: Record<string, number>[] = []
  let seeded = 0
  const idleRequests: Record<string, number>[] = []
  for (const length of [100, 100_000]) {
    await seedBuildFiller(
      store,
      slugs[0]!,
      buildEventRows(store, slugs[0]!).length + length - seeded,
    )
    seeded = length
    const recoveryEvents = Reflect.get(store, 'builds').get(recoverySlug)
      .events as import('../events/catalog').AbEvent[]
    await seedBuildFiller(store, recoverySlug, length)
    await readBuildFacts(store, recoverySlug)
    const recoverySlice = Array.prototype.slice
    const recoveryBoundary = recoveryEvents.at(-1)!.seq
    recoveryEvents.slice = function (start?: number, end?: number) {
      const result = recoverySlice.call(this, start, end) as typeof recoveryEvents
      metrics.historicalRows += result.filter((event) => event.seq <= recoveryBoundary).length
      return result
    }
    const seededTail = (await store.getEvents(slugs[0]!)).at(-1)!.seq
    // Materialize runner-only reducer keys once, before measuring the next
    // repair. Canonical first materialization is allowed; subsequent repairs
    // must advance those durable values over new tail rows only.
    await opts.repairBoundary?.()
    // Instrument returned event rows, including getReducerValue's private
    // snapshot-tail reads (instrumenting getEvents alone would miss these).
    const build = Reflect.get(store, 'builds').get(slugs[0]!)
    const events = build.events as import('../events/catalog').AbEvent[]
    const historyTail = seededTail
    const slice = Array.prototype.slice
    events.slice = function (start?: number, end?: number) {
      const result = slice.call(this, start, end) as typeof events
      metrics.historicalRows += result.filter((event) => event.seq <= historyTail).length
      return result
    }
    opts.advance()
    await opts.dispatcher().tick({ acceptNewWork: false }) // warm durable projections
    reset()
    await opts.repairBoundary?.()
    expect(metrics.historicalRows).toBe(0)
    const dispatcher = opts.dispatcher()
    reset()
    for (let tick = 0; tick < 4; tick++) {
      const { recoverLostCandidate } = await import('../kernel/reconcile-restack')
      expect(
        await recoverLostCandidate({
          store,
          slug: recoverySlug,
          workspacePath: '/unused',
          forge: new FakeForge(),
          exec: async () => {
            throw new Error('retired candidates must not be probed on idle reads')
          },
        }),
      ).toBe('none')
      expect(
        (await readBuildFacts(store, recoverySlug)).value.candidateRecoveries.reconcile?.sha,
      ).toBe(missing)
      await dispatcher.tick({ acceptNewWork: false })
    }
    expect(metrics).toEqual({
      meta: slugs.length * 4,
      bodies: slugs.length,
      bytes: pinBytes * slugs.length,
      historicalRows: 0,
    })
    expect(blobReads).toBe(slugs.length)
    const coldBytes = metrics.bytes
    await opts.pin(slugs[0]!)
    opts.advance()
    reset()
    await dispatcher.tick({ acceptNewWork: false })
    expect(metrics.meta).toBe(slugs.length)
    expect(metrics.bodies).toBe(1)
    expect(blobReads).toBe(1)
    expect(metrics.historicalRows).toBe(0)
    reset()
    await opts.dispatcher().tick({ acceptNewWork: false })
    expect(metrics.bodies).toBe(slugs.length)
    expect(blobReads).toBe(slugs.length)
    expect(metrics.historicalRows).toBe(0)
    // Idle admission ticks over settled parked builds: capacity adds no
    // recurring read and writes nothing, at either history length.
    reset()
    await dispatcher.tick({ acceptNewWork: false })
    const baseline = { meta: metrics.meta, bodies: metrics.bodies }
    const idle = opts.dispatcher()
    opts.advance()
    // Warm intake's own projections and persist their snapshots.
    for (const _ of [0, 1]) {
      await idle.tick({ acceptNewWork: true })
      opts.advance()
    }
    for (const _ of [0, 1]) {
      opts.advance()
      reset()
      const requests = await countStoreRequests(store, () =>
        idle.tick({ acceptNewWork: true }).then(() => undefined),
      )
      expect(requests.append ?? 0).toBe(0)
      expect(requests.appendIfCurrent ?? 0).toBe(0)
      expect(metrics.historicalRows).toBe(0)
      expect({ meta: metrics.meta, bodies: metrics.bodies }).toEqual(baseline)
      if (idleRequests.length) expect(requests).toEqual(idleRequests[0]!)
      idleRequests.push(requests)
    }
    // A parked build that holds store-retained history costs the same: its
    // `history.retained` fact folds into the saved value once, and idle
    // ticks never read the retained copies.
    const retainedSha = (length === 100 ? 'e' : 'f').repeat(40)
    const digest = '0'.repeat(64)
    await store.putArtifact(slugs[0]!, {
      kind: `replay-v1-${digest}-0`,
      content: new Uint8Array([1, 2, 3]),
    })
    await store.putArtifact(slugs[0]!, {
      kind: `history-objects-${retainedSha}`,
      content: JSON.stringify({
        version: 1,
        head: retainedSha,
        base: transaction.targetBase,
        digest,
        bytes: 3,
        chunkBytes: 1024 * 1024,
        chunks: 1,
      }),
    })
    await store.append(slugs[0]!, {
      actor: KERNEL,
      type: 'history.retained',
      payload: {
        operation: 'restack',
        id: `retained-${length}`,
        base: transaction.targetBase,
        store: [retainedSha],
        target: [transaction.oldBase],
        unretained: [],
      },
    })
    // Passes visit the woken build until one records no new pass state: the
    // wake watermark has caught up with the visit's own writes (#1493).
    await settlePassState(store, dispatcherRepo, async () => {
      opts.advance()
      await idle.tick({ acceptNewWork: true })
    })
    for (const _ of [0, 1]) {
      opts.advance()
      reset()
      retainedHistoryReads = 0
      const requests = await countStoreRequests(store, () =>
        idle.tick({ acceptNewWork: true }).then(() => undefined),
      )
      expect(requests).toEqual(idleRequests[0]!)
      expect(metrics.historicalRows).toBe(0)
      expect({ meta: metrics.meta, bodies: metrics.bodies }).toEqual(baseline)
      expect(retainedHistoryReads).toBe(0)
    }
    // So does one whose unpublished workspace commits and node write history
    // are held in the store: provisioning and recovery read them, idle ticks never.
    const nodeSha = (length === 100 ? 'c' : 'd').repeat(40)
    await store.putArtifact(slugs[0]!, {
      kind: `history-objects-${nodeSha}`,
      content: JSON.stringify({
        version: 1,
        head: nodeSha,
        base: transaction.targetBase,
        digest,
        bytes: 3,
        chunkBytes: 1024 * 1024,
        chunks: 1,
      }),
    })
    await store.append(slugs[0]!, {
      actor: KERNEL,
      type: 'node.history-retained',
      payload: {
        operation: 'restack',
        id: `node-retained-${length}`,
        base: transaction.targetBase,
        store: [nodeSha],
        target: [],
        unretained: [],
      },
    })
    await store.append(slugs[0]!, {
      actor: DISPATCHER,
      type: 'workspace.commits-retained',
      payload: {
        workspace: 1,
        execution: 0,
        ref: 'retained-workspace',
        branch: `ab/${slugs[0]!}`,
        phase: 'implement',
        round: 1,
        heads: [
          {
            sha: retainedSha,
            role: 'producer',
            commits: [retainedSha],
            storeBase: transaction.targetBase,
          },
        ],
      },
    })
    // As above, settle the woken build and its watermark (#1493).
    await settlePassState(store, dispatcherRepo, async () => {
      opts.advance()
      await idle.tick({ acceptNewWork: true })
    })
    for (const _ of [0, 1]) {
      opts.advance()
      reset()
      retainedHistoryReads = 0
      const requests = await countStoreRequests(store, () =>
        idle.tick({ acceptNewWork: true }).then(() => undefined),
      )
      expect(requests).toEqual(idleRequests[0]!)
      expect(metrics.historicalRows).toBe(0)
      expect({ meta: metrics.meta, bodies: metrics.bodies }).toEqual(baseline)
      expect(retainedHistoryReads).toBe(0)
    }
    const refusedEvents = Reflect.get(store, 'builds').get(refusedSlug)
      .events as import('../events/catalog').AbEvent[]
    await seedBuildFiller(store, refusedSlug, length)
    await readBuildFacts(store, refusedSlug)
    const refusedBoundary = refusedEvents.at(-1)!.seq
    let refusedRows = 0
    refusedEvents.slice = function (start?: number, end?: number) {
      const result = Array.prototype.slice.call(this, start, end) as typeof refusedEvents
      refusedRows += result.filter((event) => event.seq <= refusedBoundary).length
      return result
    }
    const { recoverLostCandidate } = await import('../kernel/reconcile-restack')
    let probes = 0
    for (const attempt of [0, 1, 2]) {
      let outcome: string | undefined
      const requests = await countStoreRequests(store, async () => {
        outcome = await recoverLostCandidate({
          store,
          slug: refusedSlug,
          workspacePath: '/unused',
          forge: new FakeForge(),
          exec: async () => {
            throw new Error('a remote workspace candidate is never archived from the host')
          },
          // A provider absorbs the refused archive push and REST fallback and
          // reports the candidate available; settlement retains it later.
          probeCandidate: async () => {
            probes++
            return true
          },
        }).catch(() => 'deferred')
      })
      expect(outcome).toBe('available')
      expect(probes).toBe(attempt + 1)
      expect(requests.append ?? 0).toBe(0)
      expect(requests.appendIfCurrent ?? 0).toBe(0)
      if (refusedAttempts.length) expect(requests).toEqual(refusedAttempts[0]!)
      refusedAttempts.push(requests)
    }
    expect(refusedRows).toBe(0)
    Reflect.deleteProperty(refusedEvents, 'slice')
    console.log('parked sweep read budget', {
      history: length,
      builds: slugs.length,
      sweeps: 4,
      coldBodies: slugs.length,
      coldBytes,
      warmBodies: 0,
      metadata: slugs.length * 4,
      historicalRows: metrics.historicalRows,
    })
    Reflect.deleteProperty(events, 'slice')
  }
}

/** Ticket waits (SPEC §11 "Ticket waits"): idle dispatcher ticks over leaves
 * parked by a ticket wait — one open, one ended and waiting for a resume slot
 * behind an occupied slot — read zero historical rows, append nothing and
 * make no wait ticket-source call, at 100 and 100,000 events. `waitCalls`
 * counts ticket-source calls the wait stage could make (blocker reads,
 * completion checks and blocker writes). `surfaces` runs the status reads an
 * operator polls (`ab builds`, dashboard rows) inside the same measured window,
 * so showing a wait is held to the same bound. */
export async function ticketWaitIdleReadBudget(opts: {
  store: import('../store/memory').MemoryBuildStore
  slugs: string[]
  dispatcher: () => Dispatcher
  /** Per-request wait calls (`get`, `addBlocker`): none on idle ticks. */
  waitCalls: () => number
  /** Batched `dependencyStates` calls naming waited tickets: exactly one per
   * tick while some wait is open. */
  releaseBatches: () => number
  advance: () => void
  surfaces?: () => Promise<void>
}): Promise<void> {
  const { store, slugs } = opts
  let historicalRows = 0
  for (const length of [100, 100_000]) {
    for (const slug of slugs) await seedBuildFiller(store, slug, length)
    const restore: (() => void)[] = []
    for (const slug of slugs) {
      const events = buildEventRows(store, slug)
      const boundary = events.at(-1)!.seq
      const slice = Array.prototype.slice
      events.slice = function (start?: number, end?: number) {
        const result = slice.call(this, start, end) as typeof events
        historicalRows += result.filter((event) => event.seq <= boundary).length
        return result
      }
      restore.push(() => Reflect.deleteProperty(events, 'slice'))
    }
    const dispatcher = opts.dispatcher()
    // Warm durable projections over the new tail once.
    opts.advance()
    await dispatcher.tick()
    await opts.surfaces?.()
    const calls = opts.waitCalls()
    historicalRows = 0
    for (const _ of [0, 1]) {
      opts.advance()
      const batches = opts.releaseBatches()
      const requests = await countStoreRequests(store, async () => {
        await dispatcher.tick()
        await opts.surfaces?.()
      })
      expect(requests.append ?? 0).toBe(0)
      expect(requests.appendIfCurrent ?? 0).toBe(0)
      expect(requests.appendWithArtifactsIfCurrent ?? 0).toBe(0)
      expect(opts.releaseBatches() - batches).toBe(1)
    }
    expect(historicalRows).toBe(0)
    expect(opts.waitCalls()).toBe(calls)
    for (const undo of restore) undo()
    console.log('ticket wait idle read budget', { history: length, builds: slugs.length })
  }
}

/** Sampled attempt measurements (SPEC §13.1.1): the dispatcher decides each
 * parked attempt's sampled request with one reduced read of its node, once,
 * and idle ticks afterwards read the node no more often than before any
 * sample, append nothing and read zero historical event rows, at 100 and
 * 100,000 events on every attempt and on the node. The idle tick before any
 * sample, which also runs proposer admission for the node, reads no history
 * and the same number of node values at both lengths. `sample` appends a fresh
 * request and its samples to one attempt; `decided` names the fact the
 * dispatcher must have written for it. With `progress`, which appends the
 * request and partial sampling work (a judge panel's facts) first, ticks
 * while the samples are pending append nothing, read zero historical rows
 * and read the node equally often at every history length, and `sample`
 * then appends only the samples. */
export async function sampledMeasurementReadBudget(opts: {
  store: import('../store/memory').MemoryBuildStore
  node: string
  attempts: string[]
  dispatcher: () => Dispatcher
  progress?: (slug: string, request: string) => Promise<void>
  sample: (slug: string, request: string) => Promise<void>
  decided: (slug: string, request: string) => Promise<boolean>
  advance: () => void
}): Promise<void> {
  const { store, node, attempts } = opts
  let nodeReads = 0
  const getReducerValue = store.getReducerValue.bind(store)
  store.getReducerValue = (async (...args: Parameters<typeof store.getReducerValue>) => {
    const [scope] = args
    if (scope.kind === 'build' && scope.slug === node) nodeReads++
    return getReducerValue(...args)
  }) as typeof store.getReducerValue
  const metrics = { historicalRows: 0, tailRows: 0 }
  // Writes to the attempts only: the node's own polling facts are not this
  // stage's.
  let attemptWrites = 0
  const append = store.append.bind(store)
  const appendIfCurrent = store.appendIfCurrent.bind(store)
  store.append = ((slug: string, event: never) => {
    if (attempts.includes(slug)) attemptWrites++
    return append(slug, event)
  }) as typeof store.append
  store.appendIfCurrent = ((slug: string, expected: number, event: never) => {
    if (attempts.includes(slug)) attemptWrites++
    return appendIfCurrent(slug, expected, event)
  }) as typeof store.appendIfCurrent
  let pendingNodeReads: number | undefined
  const idleReads: number[] = []
  try {
    for (const length of [100, 100_000]) {
      for (const slug of [node, ...attempts]) await seedBuildFiller(store, slug, length)
      const dispatcher = opts.dispatcher()
      // Warm durable projections over the new filler once.
      opts.advance()
      await dispatcher.tick({ acceptNewWork: false })
      opts.advance()
      await dispatcher.tick({ acceptNewWork: false })
      // Rows up to here are history; the idle tick's polling facts, the
      // samples and the decisions are the tail.
      const restore = [node, ...attempts].map((slug) => {
        const boundary = buildEventRows(store, slug).at(-1)!.seq
        return instrumentBuildRows(store, slug, () => boundary, metrics)
      })
      const request = `m-${length}`
      try {
        // An idle tick before any sample, which runs the node's proposer
        // admission too, costs the same node reads at every history length
        // and reads no history.
        opts.advance()
        nodeReads = 0
        metrics.historicalRows = 0
        await dispatcher.tick({ acceptNewWork: false })
        const idleNodeReads = nodeReads
        expect(metrics.historicalRows).toBe(0)
        idleReads.push(idleNodeReads)
        if (opts.progress !== undefined) {
          for (const slug of attempts) await opts.progress(slug, request)
          // Waiting for the samples: no decision, no write, no history.
          for (const make of [() => dispatcher, opts.dispatcher]) {
            const ticking = make()
            opts.advance()
            nodeReads = 0
            metrics.historicalRows = 0
            attemptWrites = 0
            await ticking.tick({ acceptNewWork: false })
            for (const slug of attempts) expect(await opts.decided(slug, request)).toBe(false)
            expect(attemptWrites).toBe(0)
            // The landing gate's per-child reads of a pending request: the
            // same on every tick, dispatcher and history length.
            pendingNodeReads ??= nodeReads
            expect(nodeReads).toBe(pendingNodeReads)
            expect(metrics.historicalRows).toBe(0)
          }
        }
        for (const slug of attempts) await opts.sample(slug, request)
        // The deciding tick: one node read per sampled request, once.
        opts.advance()
        nodeReads = 0
        metrics.historicalRows = 0
        attemptWrites = 0
        await dispatcher.tick({ acceptNewWork: false })
        expect(attemptWrites).toBe(attempts.length)
        expect(nodeReads - idleNodeReads).toBe(attempts.length)
        expect(metrics.historicalRows).toBe(0)
        for (const slug of attempts) expect(await opts.decided(slug, request)).toBe(true)
        // Idle ticks after the decisions, on this and on a fresh dispatcher.
        for (const make of [() => dispatcher, opts.dispatcher, () => dispatcher]) {
          const ticking = make()
          opts.advance()
          nodeReads = 0
          metrics.historicalRows = 0
          attemptWrites = 0
          await ticking.tick({ acceptNewWork: false })
          expect(attemptWrites).toBe(0)
          expect(nodeReads).toBeLessThanOrEqual(idleNodeReads)
          expect(metrics.historicalRows).toBe(0)
        }
        console.log('sampled measurement read budget', {
          history: length,
          attempts: attempts.length,
          idleNodeReads,
        })
      } finally {
        for (const undo of restore) undo()
      }
    }
    expect(idleReads[1]).toBe(idleReads[0])
  } finally {
    store.getReducerValue = getReducerValue
    store.append = append
    store.appendIfCurrent = appendIfCurrent
  }
}

/** Backing store traffic during one measured window: calls by method and by
 * build slug, returned bytes, event rows read from any build log, each named
 * by its build and sequence, and rows read from any repository journal. */
export interface StoreReadMetrics {
  calls: Record<string, number>
  /** `calls` made by the caller, without the store's calls to itself. */
  requests: Record<string, number>
  slugs: Record<string, number>
  bytes: number
  rows: number
  read: { slug: string; seq: number }[]
  repoRows: number
}

const STORE_WRITES = new Set([
  'append',
  'appendIfCurrent',
  'appendWithArtifacts',
  'appendWithArtifactsIfCurrent',
  'appendRepo',
  'putArtifact',
])

/** Like `countStoreRequests`, attributing each call to the build slug it
 * names and measuring what it returned. */
export async function measureStoreReads(
  store: import('../store/memory').MemoryBuildStore,
  run: () => Promise<void>,
): Promise<StoreReadMetrics> {
  const metrics: StoreReadMetrics = {
    calls: {},
    requests: {},
    slugs: {},
    bytes: 0,
    rows: 0,
    read: [],
    repoRows: 0,
  }
  const builds: Map<string, { events: import('../events/catalog').AbEvent[] }> = Reflect.get(
    store,
    'builds',
  )
  const restore: (() => void)[] = []
  // The memory store hands out log rows through `slice` (reducer advances,
  // pages) and `filter` (`getEvents`, `getRepoEvents`). Both return a fresh
  // array, so a row is counted once however the caller narrows it further.
  const count = <E extends { seq: number }>(events: E[], read: (rows: E[]) => void) => {
    for (const method of ['slice', 'filter'] as const) {
      const original = Array.prototype[method] as (...args: unknown[]) => E[]
      Object.defineProperty(events, method, {
        configurable: true,
        writable: true,
        value(this: E[], ...args: unknown[]) {
          const result = original.apply(this, args)
          read(result)
          return result
        },
      })
      restore.push(() => Reflect.deleteProperty(events, method))
    }
  }
  const repositories: Map<string, { events: { seq: number }[] }> = Reflect.get(store, 'repos')
  for (const repository of repositories.values())
    count(repository.events, (rows) => {
      metrics.repoRows += rows.length
    })
  for (const [slug, build] of builds)
    count(build.events, (rows) => {
      metrics.rows += rows.length
      for (const event of rows) metrics.read.push({ slug, seq: event.seq })
    })
  const names = Object.getOwnPropertyNames(Object.getPrototypeOf(store)).filter(
    (name) => name !== 'constructor' && typeof Reflect.get(store, name) === 'function',
  )
  // Bytes are what the store returns to its caller; a call the store makes
  // to itself returns its own internal state, which is not traffic.
  const inside = new AsyncLocalStorage<true>()
  for (const name of names) {
    const own = Object.getOwnPropertyDescriptor(store, name)
    const original = Reflect.get(store, name) as (...args: unknown[]) => unknown
    const measure = (internal: boolean) => (result: unknown) => {
      if (!internal && !STORE_WRITES.has(name))
        metrics.bytes += Buffer.byteLength(
          JSON.stringify(result, (_key, value) =>
            value instanceof Uint8Array ? value.byteLength : value,
          ) ?? '',
        )
      return result
    }
    Reflect.set(store, name, (...args: unknown[]) => {
      metrics.calls[name] = (metrics.calls[name] ?? 0) + 1
      const scope = args[0]
      const slug =
        typeof scope === 'string'
          ? scope
          : scope !== null && typeof scope === 'object' && 'slug' in scope
            ? String(scope.slug)
            : undefined
      if (slug !== undefined && builds.has(slug))
        metrics.slugs[slug] = (metrics.slugs[slug] ?? 0) + 1
      const internal = inside.getStore() === true
      if (!internal) metrics.requests[name] = (metrics.requests[name] ?? 0) + 1
      const result = inside.run(true, () => original.apply(store, args))
      return result instanceof Promise ? result.then(measure(internal)) : measure(internal)(result)
    })
    restore.push(() =>
      own ? Object.defineProperty(store, name, own) : Reflect.deleteProperty(store, name),
    )
  }
  try {
    await run()
  } finally {
    for (const undo of restore) undo()
  }
  return metrics
}

/** The tripwire `measureStoreReads` gives budget proofs: every public path
 * that returns build or repository log rows is counted, each row once. A
 * reducer advance reads only its new rows; a full `getEvents` or
 * `getRepoEvents` reads the history and is seen doing so. */
export async function storeReadMetricsTripwire(): Promise<void> {
  const { MemoryBuildStore } = await import('../store/memory')
  const store = new MemoryBuildStore()
  const repo = 'tripwire/repo'
  const slug = 'tripwire-build'
  await store.ensureRepo(repo)
  await store.appendRepo(repo, {
    actor: DISPATCHER,
    type: 'dispatcher.run-started',
    payload: {
      run: 'tripwire-run',
      pid: 1,
      roleWarnings: [],
      effectiveConfig: { kind: 'dispatcher-effective-config', rev: 1 },
    },
  })
  await store.createBuild({ slug, repo })
  const scope = { kind: 'build', slug } as const
  const request = { reducer: 'buildReadFacts' } as const
  await store.getReducerValue(scope, request)
  const historical = (await store.getEvents(slug)).map((event) => event.seq)
  const repoHistory = (await store.getRepoEvents(repo)).length
  expect(repoHistory).toBeGreaterThan(0)

  const builds = await measureStoreReads(store, async () => {
    await store.getEvents(slug)
  })
  expect(builds.read).toEqual(historical.map((seq) => ({ slug, seq })))
  expect(builds.rows).toBe(historical.length)
  const since = await measureStoreReads(store, async () => {
    await store.getEvents(slug, historical.at(-1))
  })
  expect(since.rows).toBe(0)
  const repository = await measureStoreReads(store, async () => {
    await store.getRepoEvents(repo)
  })
  expect(repository.repoRows).toBe(repoHistory)
  expect(repository.rows).toBe(0)

  // A reducer advancing over one new row reads that row, once.
  const appended = await store.append(slug, {
    actor: KERNEL,
    type: 'runner.attached',
    payload: { instance: 'tripwire', host: 'host' },
  })
  const advance = await measureStoreReads(store, async () => {
    await store.getReducerValue(scope, request)
  })
  expect(advance.read).toEqual([{ slug, seq: appended.seq }])
  expect(advance.repoRows).toBe(0)
}

function writes(metrics: StoreReadMetrics): number {
  return Object.entries(metrics.calls)
    .filter(([name]) => STORE_WRITES.has(name))
    .reduce((sum, [, count]) => sum + count, 0)
}

/** The dispatcher stages this proposer adds, run over the dispatcher's own
 * view: the proposer stage over the digest batch `admitWaitingNodes`
 * already reads, the attempt creation hold, and proposer admission over the
 * capacity states that pass already loads. The tick's shared refresh,
 * named node and capacity reads happen outside the window. */
async function measureProposerStages(
  store: import('../store/memory').MemoryBuildStore,
  dispatcher: Dispatcher,
): Promise<StoreReadMetrics> {
  type Stages = {
    store: { refresh(): Promise<void>; buildEntries(slugs: string[]): Promise<unknown[]> }
    deps: { clock(): Date; repo: string }
    capacityBuilds(): Promise<unknown[]>
    advanceOptimizationNodes(
      report: unknown,
      opts: object,
      entries: unknown[],
      now: Date,
    ): Promise<void>
    optimizationCreationHolds(): Promise<unknown>
    releaseStrandedNodeWorkspaces(
      builds: unknown[],
      now: Date,
      launched: Set<string>,
      report: unknown,
      opts: object,
    ): Promise<void>
    admitProposers(
      builds: unknown[],
      now: Date,
      report: unknown,
      launched: Set<string>,
      opts: object,
    ): Promise<void>
  }
  const stages = dispatcher as unknown as Stages
  await stages.store.refresh()
  // Include deferred nodes too: their deposited proposals still hold tickets.
  const nodes = await store.listWorkBuilds(stages.deps.repo, { node: true })
  const entries = await stages.store.buildEntries(nodes.map(({ slug }) => slug))
  const builds = await stages.capacityBuilds()
  const report = emptyTickReport()
  return measureStoreReads(store, async () => {
    const now = stages.deps.clock()
    await stages.advanceOptimizationNodes(report, {}, entries, now)
    await stages.optimizationCreationHolds()
    await stages.releaseStrandedNodeWorkspaces(builds, now, new Set(), report, {})
    await stages.admitProposers(builds, now, report, new Set(), {})
  })
}

/**
 * The optimization proposer's recurring cost (SPEC §13.1.1). At every size,
 * after one warm-up pass that records the refused nodes' deferrals:
 *
 * - unchanged passes in a warm dispatcher, at a clock moving past backoffs
 *   and hours budgets, make one backing call (the creation hold's indexed
 *   open-node query, whose answer follows open nodes, not history), read
 *   zero event rows, and write nothing;
 * - so do passes in fresh dispatchers over the same store;
 * - a wake fact on one deferred node costs reads of that node alone, then
 *   one write, and the pass after it costs nothing again;
 * - freeing one slot admits exactly one waiting proposer and reads no
 *   other waiting node.
 */
export async function optimizationProposerReadBudget(opts: {
  sizes: readonly number[]
  setup: (size: number) => Promise<{
    store: import('../store/memory').MemoryBuildStore
    dispatcher: () => Dispatcher
    advance: (ms: number) => void
    /** Append one fact that clears a deferral; returns the woken slug. */
    wake: () => Promise<string>
    /** Free one slot; returns the capacity-waiting node slugs. */
    release: () => Promise<string[]>
    launches: () => string[]
  }>
}): Promise<void> {
  const totals: Record<number, StoreReadMetrics[]> = {}
  for (const size of opts.sizes) {
    const fixture = await opts.setup(size)
    const { store } = fixture
    const warm = fixture.dispatcher()
    const first = await measureProposerStages(store, warm)
    expect(writes(first)).toBeGreaterThan(0)
    const unchanged: StoreReadMetrics[] = []
    for (const hours of [1, 6, 30, 72]) {
      fixture.advance(hours * 3_600_000)
      unchanged.push(await measureProposerStages(store, warm))
    }
    for (const _ of [0, 1]) unchanged.push(await measureProposerStages(store, fixture.dispatcher()))
    for (const metrics of unchanged) {
      expect(metrics.calls).toEqual({ listWorkBuilds: 1 })
      expect(metrics.rows).toBe(0)
    }
    totals[size] = unchanged

    const woken = await fixture.wake()
    const wake = await measureProposerStages(store, warm)
    expect(Object.keys(wake.slugs)).toEqual([woken])
    expect(writes(wake)).toBe(1)
    const after = await measureProposerStages(store, warm)
    expect(after.calls).toEqual({ listWorkBuilds: 1 })

    const waiting = await fixture.release()
    const launched = fixture.launches().length
    const admission = await measureProposerStages(store, warm)
    expect(fixture.launches().length - launched).toBe(1)
    const admitted = fixture.launches().at(-1)!
    expect(waiting).toContain(admitted)
    for (const slug of waiting) if (slug !== admitted) expect(admission.slugs[slug] ?? 0).toBe(0)
    console.log('optimization proposer read budget', {
      size,
      first: { calls: first.calls, rows: first.rows },
      admission: { calls: admission.calls, rows: admission.rows },
    })
  }
}

/** Count every MemoryBuildStore method call made while `run` executes. */
export async function countStoreRequests(
  store: import('../store/memory').MemoryBuildStore,
  run: () => Promise<void>,
): Promise<Record<string, number>> {
  const counts: Record<string, number> = {}
  const names = Object.getOwnPropertyNames(Object.getPrototypeOf(store)).filter(
    (name) => name !== 'constructor' && typeof Reflect.get(store, name) === 'function',
  )
  const restore: (() => void)[] = []
  for (const name of names) {
    const own = Object.getOwnPropertyDescriptor(store, name)
    const original = Reflect.get(store, name) as (...args: unknown[]) => unknown
    Reflect.set(store, name, (...args: unknown[]) => {
      counts[name] = (counts[name] ?? 0) + 1
      return original.apply(store, args)
    })
    restore.push(() =>
      own ? Object.defineProperty(store, name, own) : Reflect.deleteProperty(store, name),
    )
  }
  try {
    await run()
  } finally {
    for (const undo of restore) undo()
  }
  return counts
}

/** Resolving an attempt's context (`ab context` and `ab done`, AUT-1279)
 * through a session-scoped store reads a fixed vector of served values at
 * every node and repository log length: once warm, an unchanged invocation
 * reads no build or repository row and downloads no events, and one new node
 * fact costs exactly that row. Returns the per-invocation call vector. */
export async function attemptContextReadBudget(opts: {
  store: import('../store/memory').MemoryBuildStore
  node: string
  repo: string
  sizes: readonly number[]
  /** One invocation's attempt read, through the scoped store. */
  run: () => Promise<void>
}): Promise<Record<string, number>> {
  const { store, node, repo } = opts
  const replays = ['getEvents', 'getRepoEvents', 'getBuildEventPage', 'getRepositoryTail']
  let baseline: Record<string, number> | undefined
  for (const size of opts.sizes) {
    await seedBuildFiller(store, node, size)
    await seedRepoFiller(store, repo, size)
    // The served values are reduced once per key; later invocations advance.
    await opts.run()
    const idle = await measureStoreReads(store, opts.run)
    expect(idle.rows).toBe(0)
    expect(idle.repoRows).toBe(0)
    for (const name of replays) expect(idle.calls[name]).toBeUndefined()
    await store.append(node, {
      actor: humanActor('budget'),
      type: 'build.auto-merge-cancelled',
      payload: {},
    })
    const advanced = await measureStoreReads(store, opts.run)
    expect(advanced.rows).toBe(1)
    expect(advanced.repoRows).toBe(0)
    for (const name of replays) expect(advanced.calls[name]).toBeUndefined()
    // The caller-facing requests, without the store's own internal calls.
    const requests = memoryStoreRequestCounter(store)
    try {
      await opts.run()
    } finally {
      requests.restore()
    }
    if (baseline) expect(requests.vector()).toEqual(baseline)
    baseline = requests.vector()
  }
  return baseline!
}

/** Append filler facts to one repository until its journal holds `length`
 * events. */
async function seedRepoFiller(
  store: import('../store/memory').MemoryBuildStore,
  repo: string,
  length: number,
  filler: Parameters<import('../store/memory').MemoryBuildStore['appendRepo']>[1] = {
    actor: humanActor('budget'),
    type: 'dispatcher.intake-set',
    payload: { enabled: true },
  },
): Promise<void> {
  const events: { seq: number }[] = Reflect.get(store, 'repos').get(repo).events
  if (events.length >= length) return
  const template = await store.appendRepo(repo, filler)
  while (events.length < length - 1) events.push({ ...template, seq: events.length + 1 })
  if (events.length < length) await store.appendRepo(repo, filler)
}

/** Append filler facts to one build until its log holds `length` events. */
async function seedBuildFiller(
  store: import('../store/memory').MemoryBuildStore,
  slug: string,
  length: number,
  filler: Parameters<import('../store/memory').MemoryBuildStore['append']>[1] = {
    actor: humanActor('budget'),
    type: 'build.auto-merge-cancelled',
    payload: {},
  },
): Promise<void> {
  const events = buildEventRows(store, slug)
  if (events.length >= length) return
  // One validated append, copied in bulk; the last append is real again so
  // the build's and repository's change positions advance as usual.
  const template = await store.append(slug, filler)
  while (events.length < length - 1)
    events.push({ ...template, seq: events.length + 1 } as (typeof events)[number])
  if (events.length < length) await store.append(slug, filler)
}

/** Build padding that no reducer folds into state: the build reducer ignores
 * it and build facts keep one boolean, so a warm read costs the same at any
 * padding length. Distinct `observation.recorded` padding would instead grow
 * every saved build value by one entry per event. Not for builds whose
 * dispatch would post a ticket comment: the fact records that it was posted. */
const INERT_BUILD_FILLER = {
  actor: DISPATCHER,
  type: 'dispatch.comment-posted',
  payload: {},
} as const

/** Pad in bulk what the per-event loop `for (seeded < length)` appended: one
 * repository filler per step and one inert build fact on every tenth. */
async function padRepoAndBuild(
  store: import('../store/memory').MemoryBuildStore,
  repo: string,
  slug: string,
  seeded: number,
  length: number,
): Promise<void> {
  const repoRows: unknown[] = Reflect.get(store, 'repos').get(repo).events
  await seedRepoFiller(store, repo, repoRows.length + length - seeded)
  await seedBuildFiller(
    store,
    slug,
    buildEventRows(store, slug).length + Math.ceil(length / 10) - Math.ceil(seeded / 10),
    INERT_BUILD_FILLER,
  )
}

function buildEventRows(
  store: import('../store/memory').MemoryBuildStore,
  slug: string,
): import('../events/catalog').AbEvent[] {
  return Reflect.get(store, 'builds').get(slug).events
}

/** Count every event row MemoryBuildStore returns for one build, including
 * getReducerValue's private snapshot-tail reads, split at `boundary`. */
function instrumentBuildRows(
  store: import('../store/memory').MemoryBuildStore,
  slug: string,
  boundary: () => number,
  metrics: { historicalRows: number; tailRows: number },
): () => void {
  const events = buildEventRows(store, slug)
  const slice = Array.prototype.slice
  events.slice = function (start?: number, end?: number) {
    const result = slice.call(this, start, end) as typeof events
    const limit = boundary()
    for (const event of result) {
      if (event.seq <= limit) metrics.historicalRows++
      else metrics.tailRows++
    }
    return result
  }
  return () => Reflect.deleteProperty(events, 'slice')
}

/** A stale build whose open workspace is flagged `cleanup-required` and whose
 * preservation keeps failing re-enters a reap on every pass: the sweep's reap
 * branch for a leaf, the verification tail's replacement for a node. Each pass
 * records exactly one failure (the paths never both reap in one tick), must
 * read only the tail it appended itself, the same number of reduced reads at
 * 100 and 100,000 events, and nothing at all once the build is healthy again.
 * Fresh dispatchers retain no per-process cache. */
export async function flaggedWorkspaceSweepReadBudget(opts: {
  store: import('../store/memory').MemoryBuildStore
  slug: string
  dispatcher: () => Dispatcher
  advance: () => void
  effects: () => { reaps: number; launches: number }
}) {
  const { store, slug } = opts
  const sweeps = 4
  const metrics = { historicalRows: 0, tailRows: 0 }
  let reducerReads = 0
  const getReducerValue = store.getReducerValue.bind(store)
  store.getReducerValue = async (...args) => {
    reducerReads++
    return getReducerValue(...args)
  }
  const infrastructureFailures = async () =>
    (await readBuildFacts(store, slug)).value.infrastructureCount
  const perTick: Record<number, number[]> = {}
  for (const length of [100, 100_000]) {
    await seedBuildFiller(store, slug, length)
    opts.advance()
    // Rows the previous pass appended are the only tail a pass may read.
    let boundary = buildEventRows(store, slug).at(-1)!.seq
    await opts.dispatcher().tick({ acceptNewWork: false }) // warm durable projections
    const restore = instrumentBuildRows(store, slug, () => boundary, metrics)
    const before = opts.effects()
    perTick[length] = []
    for (let tick = 0; tick < sweeps; tick++) {
      const failures = await infrastructureFailures()
      const appendedBefore = buildEventRows(store, slug).at(-1)!.seq
      opts.advance()
      metrics.historicalRows = metrics.tailRows = reducerReads = 0
      await opts.dispatcher().tick({ acceptNewWork: false })
      perTick[length]!.push(reducerReads)
      expect(metrics.historicalRows).toBe(0)
      expect(await infrastructureFailures()).toBe(failures + 1)
      boundary = appendedBefore
    }
    expect(new Set(perTick[length]).size).toBe(1)
    expect(opts.effects()).toEqual(before)
    restore()
  }
  expect(perTick[100]).toEqual(perTick[100_000])
  // Unchanged path: a live lease makes the build healthy, so the sweep skips
  // it. After one settling pass, nothing changes and nothing is read.
  await store.claimLease(slug, 'budget-runner', 3_600_000)
  await opts.dispatcher().tick({ acceptNewWork: false })
  const restore = instrumentBuildRows(store, slug, () => Number.POSITIVE_INFINITY, metrics)
  metrics.historicalRows = metrics.tailRows = 0
  for (let tick = 0; tick < 2; tick++) await opts.dispatcher().tick({ acceptNewWork: false })
  expect(metrics).toEqual({ historicalRows: 0, tailRows: 0 })
  restore()
  Reflect.deleteProperty(store, 'getReducerValue')
  console.log('flagged workspace sweep read budget', {
    histories: [100, 100_000],
    sweeps,
    reducedReadsPerSweep: perTick[100_000]![0],
    historicalRows: 0,
    idleRows: 0,
  })
}

/** The deferred-work carries each journal fact names, in journal order:
 * `dispatcher.pass-state`'s unified pending/carry fields (#1495, or legacy
 * `deferred`), or a legacy `dispatcher.work-deferred` payload a test seeded. */
function journalCarries(
  events: readonly { type: string; payload: unknown }[],
): { builds: unknown[]; tickets?: unknown[]; parked?: unknown; starts?: number[] }[] {
  return events.flatMap((event) => {
    if (event.type === 'dispatcher.work-deferred')
      return [
        event.payload as {
          builds: unknown[]
          tickets?: unknown[]
          parked?: unknown
          starts?: number[]
        },
      ]
    if (event.type !== 'dispatcher.pass-state') return []
    const payload = event.payload as import('../processes/pass-state').PassState
    if (payload.deferred !== undefined) return [payload.deferred]
    const builds: unknown[] = [
      ...(payload.placePending?.storeSettlement ?? []).map(({ slug, instance }) => ({
        slug,
        step: 'launch',
        ...(instance !== undefined ? { instance } : {}),
      })),
      ...(payload.placePending?.continuations ?? []),
    ]
    return [
      {
        builds,
        ...(payload.tickets !== undefined ? { tickets: payload.tickets } : {}),
        ...(payload.parked !== undefined ? { parked: payload.parked } : {}),
        ...(payload.starts !== undefined ? { starts: payload.starts } : {}),
      },
    ]
  })
}
/** Carries that name anything: a pass that writes none of these wrote no hint. */
function namedCarries(events: readonly { type: string; payload: unknown }[]) {
  return journalCarries(events).filter(
    (carry) =>
      carry.builds.length > 0 ||
      carry.tickets !== undefined ||
      carry.parked !== undefined ||
      carry.starts !== undefined,
  )
}

/** Run passes until one records no new `dispatcher.pass-state` (#1493): a
 * pass that woke builds moves the wake watermark, which the next pass
 * records, so steady-state reads are measured only after it settles. */
async function settlePassState(
  store: Pick<import('../store/types').BuildStore, 'getRepoEvents'>,
  repo: string,
  pass: () => Promise<unknown>,
): Promise<void> {
  const states = async () =>
    (await store.getRepoEvents(repo)).filter((event) => event.type === 'dispatcher.pass-state')
      .length
  for (let i = 0; i < 6; i++) {
    const before = await states()
    await pass()
    if ((await states()) === before) return
  }
  throw new Error('the pass state never settled')
}

/** #1406: the early stage that serves `dispatcher.work-deferred` first. It
 * runs on every tick, so with no carried entry it makes no store request at
 * all, and with one it reads only the carried builds: the same reads at 100
 * and 100,000 events, whatever number of unrelated builds (here ones a newer
 * writer's decisive fact defers) the repository holds. Each carried build is
 * swept once per tick, so carrying it adds no reads to the tick. A carried
 * build its own mixed-version check defers stays carried. Fresh dispatchers
 * per tick: no per-process cache. */
/** The store calls naming `slug` that one by-slug lookup (its record and
 * persisted digest, as the dispatcher reads a named build) costs on a warm
 * store. */
async function slugLookupCalls(
  store: import('../store/memory').MemoryBuildStore,
  slug: string,
): Promise<number> {
  const lookup = await measureStoreReads(store, async () => {
    await store.getBuild(slug)
    await readPersistedBuildDigest(store, slug)
  })
  return lookup.slugs[slug] ?? 0
}

export async function deferredWorkReadBudget(): Promise<void> {
  const { newerFact, seedNewerMemoryFact } = await import('./newer-writer')
  const { MemoryBuildStore } = await import('../store/memory')
  const repo = '/repos/deferred-work'
  const sha = 'a'.repeat(40)
  const config = parseConfig('[tickets]\nsource = "file"\nreadyState = "Ready"\n')
  /** `queued`: the carried build was claimed and admitted but never
   * provisioned (#1415). `node-conflict`: an integration node whose restack
   * conflicted holds its reconcile slot, never provisioned (#1471). */
  async function world(
    length: number,
    unrelated: number,
    carried: 'leaf' | 'queued' | 'node-conflict' = 'leaf',
  ) {
    let now = Date.parse('2026-12-01T00:00:00.000Z')
    const clock = () => new Date(now)
    const store = new MemoryBuildStore({ clock })
    await store.ensureRepo(repo)
    const created = (slug: string, node = false) => ({
      slug,
      repo,
      ticket: { source: 'fake', id: `T-${slug}` },
      branch: node ? `ab-node/${slug}` : slug,
      created: {
        actor: DISPATCHER,
        type: 'build.created' as const,
        payload: {
          ticket: { source: 'fake', id: `T-${slug}` },
          repo,
          baseBranch: 'main',
          ...(node ? { kind: 'node' as const } : {}),
        },
      },
    })
    for (let i = 1; i <= unrelated; i++) {
      await store.createBuild(created(`deferred-${i}`))
      seedNewerMemoryFact(store, newerFact(2, 'decisive', `deferred-${i}`))
    }
    // The carried leaf: its execution ended on a sandbox that has since
    // stopped, and it holds its slot.
    const slug = 'carried'
    await store.createBuild(created(slug, carried === 'node-conflict'))
    await seedBuildFiller(store, slug, length, INERT_BUILD_FILLER)
    const ticket = { source: 'fake', id: `T-${slug}`, title: slug }
    const seeded = [
      {
        type: 'workspace.provisioned',
        payload: {
          provider: 'remote-test',
          ref: 'carried-g0',
          path: '/remote/workspace',
          branch: slug,
          base: { source: 'existing', sha },
        },
      },
      { type: 'spec.imported', payload: { artifact: { kind: 'spec', rev: 0 }, ticket } },
      { type: 'target.moved', payload: { branch: 'main', sha } },
      { type: 'slot.admitted', payload: {} },
      {
        type: 'execution.started',
        payload: { provider: 'remote-test', workspaceRef: 'carried-g0', instance: 'i-1' },
      },
      {
        type: 'execution.ended',
        payload: { instance: 'i-1', workspaceRef: 'carried-g0', outcome: 'completed', exitCode: 0 },
      },
    ]
    const conflicted = [
      { type: 'node.opened', payload: { sha } },
      {
        type: 'node.writer-reserved',
        payload: {
          id: 'rs',
          operation: 'restack',
          expected: sha,
          parent: 'b'.repeat(40),
          oldBase: sha,
          archive: 'archive',
          changes: [{ sha: 'c'.repeat(40) }],
          upstreamBuilds: [],
          merges: [],
        },
      },
      { type: 'node.item-prepared', payload: { id: 'rs', index: 0, base: 'b'.repeat(40) } },
      { type: 'node.item-conflicted', payload: { id: 'rs', index: 0, base: 'b'.repeat(40) } },
      { type: 'slot.admitted', payload: { request: 'reconcile', need: 'reconcile:rs' } },
    ]
    for (const event of carried === 'queued'
      ? seeded.slice(1, 3)
      : carried === 'node-conflict'
        ? conflicted
        : seeded)
      await store.append(slug, { actor: DISPATCHER, ...event } as never)
    if (carried === 'leaf')
      await store.append(slug, { actor: KERNEL, type: 'plan.started', payload: { round: 1 } })
    now += 3_600_000
    const launches: string[] = []
    const dispatcher = () =>
      new Dispatcher({
        store,
        tickets: new FakeTicketSource([]),
        workspaces: {
          name: 'remote-test',
          preservation: async () => ({ outcome: 'preserved', heads: [] }),
          recovery: {
            fence: async () => ({ outcome: 'confirmed' }),
            reap: async () => ({
              outcome: 'confirmed',
              snapshots: { outcome: 'confirmed', deleted: 0 },
            }),
          },
          provision: async (input) => ({
            provider: 'remote-test',
            ref: `${input.branch}-g${input.generation ?? 0}`,
            path: '/remote/workspace',
            branch: input.branch,
            base: { source: 'existing' as const, sha },
          }),
          release: async () => {},
        },
        forge: (() => {
          const forge = new FakeForge()
          forge.seedBranch('main', sha)
          forge.seedBranch(`ab-node/${slug}`, sha)
          return forge
        })(),
        config,
        repo,
        exec: async () => ({ stdout: `${sha}\trefs/heads/main\n`, stderr: '', exitCode: 0 }),
        launchRunner: async (launched: string) => {
          launches.push(launched)
          return 'scheduled' as const
        },
        ids: sequentialIds(),
        clock,
      })
    // One canonical reduction per key happens before anything is measured.
    await readRepositoryFacts(store, repo)
    await readBuildDigests(store, repo)
    await readBuildFacts(store, slug)
    for (let i = 1; i <= unrelated; i++) await readBuildFacts(store, `deferred-${i}`)
    // The dispatch budget the carried build's dispatch completion reads.
    if (carried === 'queued')
      await store.getReducerValue(
        { kind: 'build', slug },
        { reducer: 'dispatchFailureBudget', args: { infrastructureOwnsWorkspace: true } },
      )
    const carry = (
      builds: {
        slug: string
        step: 'resume' | 'provision' | 'launch' | 'fence'
        instance?: string
      }[],
    ) =>
      store.appendRepo(repo, {
        actor: DISPATCHER,
        type: 'dispatcher.work-deferred',
        payload: { builds },
      })
    /** One tick on a fresh dispatcher: the early stage's own store traffic
     * and the whole tick's requests naming the carried build. A `bounded`
     * tick has a work deadline, so it serves continuations (#1491). */
    const tick = async (bounded = false) => {
      const ticking = dispatcher()
      const method = bounded ? 'runContinuationsPlace' : 'serviceDeferredWork'
      const stage = Reflect.get(ticking, method) as (...args: unknown[]) => Promise<void>
      let early: StoreReadMetrics | undefined
      Reflect.set(ticking, method, async (...args: unknown[]) => {
        const measured = await measureStoreReads(store, () => stage.apply(ticking, args))
        if (early === undefined) {
          early = measured
        } else {
          early = {
            ...measured,
            rows: early.rows + measured.rows,
            repoRows: early.repoRows + measured.repoRows,
            read: [...early.read, ...measured.read],
            calls: Object.fromEntries(
              [...new Set([...Object.keys(early.calls), ...Object.keys(measured.calls)])].map(
                (k) => [k, (early!.calls[k] ?? 0) + (measured.calls[k] ?? 0)],
              ),
            ),
            slugs: Object.fromEntries(
              [...new Set([...Object.keys(early.slugs), ...Object.keys(measured.slugs)])].map(
                (k) => [k, (early!.slugs[k] ?? 0) + (measured.slugs[k] ?? 0)],
              ),
            ),
          }
        }
      })
      const whole = await measureStoreReads(store, async () => {
        await ticking.tick({
          acceptNewWork: false,
          ...(bounded ? { deadlineAt: now + 210_000 } : {}),
        })
        await ticking.drainProvisioning()
      })
      return { early: early!, whole, carriedCalls: whole.slugs[slug] ?? 0 }
    }
    return { store, slug, launches, carry, tick }
  }

  const stages: Record<
    string,
    { calls: Record<string, number>; slugs: Record<string, number>; rows: number }
  > = {}
  for (const length of [100, 100_000]) {
    for (const unrelated of [20, 200]) {
      const w = await world(length, unrelated)
      // No carried entry: the stage makes no store request at all.
      await w.carry([])
      const idle = await w.tick()
      expect(idle.early.calls).toEqual({})
      expect(w.launches).toEqual([w.slug]) // the lease sweep launched it
      // Carried, with one carried build its mixed-version check defers.
      w.launches.length = 0
      await w.carry([
        { slug: w.slug, step: 'resume' },
        { slug: 'deferred-1', step: 'resume' },
      ])
      const { early } = await w.tick()
      expect(w.launches).toEqual([w.slug])
      expect(Object.keys(early.slugs).sort()).toEqual([w.slug, 'deferred-1'].sort())
      // Only the tail the previous tick appended, never the seeded history.
      expect(early.read.every((row) => row.slug !== w.slug || row.seq > length)).toBe(true)
      const latest = journalCarries(await w.store.getRepoEvents(repo)).at(-1)
      expect(latest).toEqual({ builds: [{ slug: 'deferred-1', step: 'resume' }] })
      stages[`${length}:${unrelated}`] = {
        calls: early.calls,
        slugs: early.slugs,
        rows: early.rows,
      }
    }
  }
  const [first, ...rest] = Object.values(stages)
  for (const other of rest) expect(other).toEqual(first!)

  // Carrying a build adds no reads of it to the tick beyond looking it up by
  // slug (one record and one digest read, #1511): the early stage's sweep
  // replaces the lease sweep's (and the settlement stage skips it).
  const carried = await world(100, 0)
  await carried.carry([{ slug: carried.slug, step: 'resume' }])
  const swept = await world(100, 0)
  const withHint = (await carried.tick()).carriedCalls
  const withoutHint = (await swept.tick()).carriedCalls
  expect(carried.launches).toEqual(swept.launches)
  const lookup = await slugLookupCalls(carried.store, carried.slug)
  expect(withHint).toBeLessThanOrEqual(withoutHint + lookup)

  // #1415: carried starts. A first provision on a claimed, never-provisioned
  // build; a launch the work deadline cut; and a cut launch whose fence is
  // still owed while its instance holds the lease. Each costs the same at
  // every history length and fleet size, reads only the carried build's
  // tail, and finishes its start in the early stage.
  const starts: Record<string, unknown[]> = {}
  const carriedStarts = [
    { kind: 'provision', world: 'queued', entry: { step: 'provision' } },
    { kind: 'launch', world: 'leaf', entry: { step: 'launch' } },
    { kind: 'fence', world: 'leaf', entry: { step: 'fence', instance: 'cut' } },
    // #1471: a conflicted node's start its conflict visit deferred.
    { kind: 'node-conflict', world: 'node-conflict', entry: { step: 'provision' } },
  ] as const
  // Both the history length and the fleet size differ between the two.
  for (const [length, unrelated] of [
    [100, 20],
    [100_000, 200],
  ] as const)
    for (const { kind, world: shape, entry } of carriedStarts) {
      const w = await world(length, unrelated, shape)
      if (shape === 'leaf') {
        // Warm the leaf's launch values once, as the resume case does.
        await w.carry([])
        await w.tick()
        w.launches.length = 0
      }
      if (kind === 'fence') expect(await w.store.claimLease(w.slug, 'cut', 86_400_000)).toBe(true)
      await w.carry([{ slug: w.slug, ...entry }])
      const { early, carriedCalls } = await w.tick()
      expect(w.launches).toEqual([w.slug])
      expect((await w.store.getBuild(w.slug))?.lease).toBeUndefined()
      // Only the tail the setup appended, never the seeded history.
      expect({
        kind,
        history: early.read.filter((row) => row.slug === w.slug && row.seq <= length).length,
      }).toEqual({ kind, history: 0 })
      const latest = journalCarries(await w.store.getRepoEvents(repo)).at(-1)
      expect(latest).toEqual({ builds: [] })
      const runs = starts[kind] ?? []
      runs.push({ calls: early.calls, slugs: early.slugs, carriedCalls })
      starts[kind] = runs
    }
  for (const runs of Object.values(starts))
    for (const other of runs.slice(1)) expect(other).toEqual(runs[0])

  // #1491: a bounded pass launches an uncarried continuation (the leaf whose
  // execution ended, the held conflicted node) in its first stage. Each
  // costs the same at every history length and fleet size, no more requests
  // naming it than when carried, reads only its tail, and reads an
  // unrelated mixed-version build only for its compatibility verdict. Once
  // the runner holds its lease, the next pass's first stage reads no event
  // row and the pass writes no hint.
  const continuations: Record<string, unknown[]> = {}
  for (const [length, unrelated] of [
    [100, 20],
    [100_000, 200],
  ] as const)
    for (const shape of ['leaf', 'node-conflict'] as const) {
      const carriedWorld = await world(length, unrelated, shape)
      const w = await world(length, unrelated, shape)
      for (const each of [carriedWorld, w])
        if (shape === 'leaf') {
          await each.carry([])
          await each.tick()
          each.launches.length = 0
        }
      await carriedWorld.carry([{ slug: carriedWorld.slug, step: 'launch' }])
      const carriedCalls = (await carriedWorld.tick(true)).carriedCalls
      const hints = (await w.store.getRepoEvents(repo)).length
      const { early, whole } = await w.tick(true)
      expect(w.launches).toEqual([w.slug])
      expect(carriedWorld.launches).toEqual([w.slug])
      // At most one re-read of its record and digest more (#1510): its
      // background provisioning releases the lease after the pass's last
      // open listing, so the roster re-reads it rather than the listing.
      const reread = await measureStoreReads(w.store, async () => {
        await w.store.getBuild(w.slug)
        await readPersistedBuildDigest(w.store, w.slug)
      })
      expect(whole.slugs[w.slug] ?? 0).toBeLessThanOrEqual(
        carriedCalls + (reread.slugs[w.slug] ?? 0),
      )
      expect(early.read.filter((row) => row.slug === w.slug && row.seq <= length)).toEqual([])
      // An unrelated mixed-version build costs its compatibility verdict, the
      // same for every such build and at every size (compared below): the
      // stage moves the bounded pass's existing per-pass verdict earlier.
      const unrelatedCalls = {
        early: early.slugs['deferred-1'] ?? 0,
        whole: whole.slugs['deferred-1'] ?? 0,
      }
      for (let i = 1; i <= unrelated; i++) {
        expect(early.slugs[`deferred-${i}`] ?? 0).toBe(unrelatedCalls.early)
        expect(whole.slugs[`deferred-${i}`] ?? 0).toBe(unrelatedCalls.whole)
      }
      expect(namedCarries((await w.store.getRepoEvents(repo)).slice(hints))).toEqual([])
      expect(await w.store.claimLease(w.slug, 'runner', 86_400_000)).toBe(true)
      const after = (await w.store.getRepoEvents(repo)).length
      const followUp = await w.tick(true)
      expect(followUp.early.rows).toBe(0)
      expect(namedCarries((await w.store.getRepoEvents(repo)).slice(after))).toEqual([])
      const runs = continuations[shape] ?? []
      runs.push({
        unrelatedCalls,
        slug: whole.slugs[w.slug],
        followUp: {
          carried: followUp.early.slugs[w.slug] ?? 0,
          unrelated: followUp.early.slugs['deferred-1'] ?? 0,
        },
      })
      continuations[shape] = runs
    }
  for (const runs of Object.values(continuations))
    for (const other of runs.slice(1)) expect(other).toEqual(runs[0])

  // Carried provisioning writes before named discovery, so discovery must
  // refresh that named record/digest after setup. Recovery discovers before
  // setup and reuses that entry. Bound the extra warm lookups explicitly;
  // neither path may replay history or read any other build.
  const queuedCarried = await world(100, 0, 'queued')
  await queuedCarried.carry([{ slug: queuedCarried.slug, step: 'provision' }])
  const queuedRecovered = await world(100, 0, 'queued')
  const carriedRun = await queuedCarried.tick()
  const recoveredRun = await queuedRecovered.tick()
  const queuedWithHint = carriedRun.carriedCalls
  const queuedWithoutHint = recoveredRun.carriedCalls
  expect(queuedCarried.launches).toEqual(queuedRecovered.launches)
  for (const run of [carriedRun, recoveredRun]) {
    expect(run.whole.rows).toBe(0)
    expect(Object.keys(run.whole.slugs)).toEqual([queuedCarried.slug])
  }
  const queuedLookup = await slugLookupCalls(queuedCarried.store, queuedCarried.slug)
  expect(queuedWithHint).toBeLessThanOrEqual(queuedWithoutHint + 3 * queuedLookup)
  console.log('deferred work read budget', {
    histories: [100, 100_000],
    unrelated: [20, 200],
    earlyStageCalls: first!.calls,
    carriedCallsPerTick: { withHint, withoutHint },
    carriedStartCalls: Object.fromEntries(
      Object.entries(starts).map(([kind, runs]) => [kind, runs[0]]),
    ),
    queuedCallsPerTick: { withHint: queuedWithHint, withoutHint: queuedWithoutHint },
    continuationCalls: Object.fromEntries(
      Object.entries(continuations).map(([shape, runs]) => [shape, runs[0]]),
    ),
    carriedPreparationCalls: await carriedPreparationReadBudget(),
    carriedAdmissionCalls: await carriedAdmissionReadBudget(),
    boundedStartCalls: await boundedStartReadBudget(),
  })
}

/** #1460: pending start requests in a bounded pass. Admission claims each
 * candidate as it reads it, which reads no more event rows than one batched
 * claim, and an unchanged repeat reads none. A carried request, read first,
 * and the live reservations add the same requests at 100 and 100,000
 * repository events and at 20 and 200 slot-holding builds, and no event row.
 * A pass that leaves the carry unchanged writes no hint. Fresh dispatchers
 * per pass: no per-process cache. */
async function boundedStartReadBudget(): Promise<Record<string, unknown>> {
  const { MemoryBuildStore } = await import('../store/memory')
  const repo = '/repos/bounded-starts'
  const sha = 'a'.repeat(40)
  const body = [
    'Login attempts are currently unlimited; throttle repeated failures.',
    '',
    '## Acceptance criteria',
    '',
    '- a sixth failed login within five minutes returns 429',
    '',
    '## Out of scope',
    '',
    '- captcha',
    '',
  ].join('\n')
  const starts = ['T-start-1', 'T-start-2', 'T-start-3']
  async function world(length: number, fleet: number, free: number) {
    let now = Date.parse('2026-12-01T00:00:00.000Z')
    const clock = () => new Date(now)
    const store = new MemoryBuildStore({ clock })
    await store.ensureRepo(repo)
    const config = parseConfig(
      `capacity = ${fleet + free}\n[tickets]\nsource = "file"\nreadyState = "Ready"\n`,
    )
    // Compatible, nonterminal builds holding slots under a live runner.
    for (let i = 1; i <= fleet; i++) {
      const slug = `fleet-${i}`
      const ticket = { source: 'fake', id: `T-${slug}` }
      await store.createBuild({
        slug,
        repo,
        ticket,
        branch: slug,
        created: {
          actor: DISPATCHER,
          type: 'build.created',
          payload: { ticket, repo, baseBranch: 'main' },
        },
      })
      await store.append(slug, {
        actor: DISPATCHER,
        type: 'spec.imported',
        payload: { artifact: { kind: 'spec', rev: 0 }, ticket },
      })
      await store.append(slug, { actor: DISPATCHER, type: 'slot.admitted', payload: {} })
      await store.append(slug, {
        actor: KERNEL,
        type: 'runner.attached',
        payload: { instance: `${slug}-runner`, host: 'remote' },
      })
      await store.append(slug, { actor: KERNEL, type: 'plan.started', payload: { round: 1 } })
      await store.claimLease(slug, `${slug}-runner`, 86_400_000)
    }
    await seedRepoFiller(store, repo, length)
    const tickets = new FakeTicketSource([])
    const seqs: number[] = []
    for (const id of starts) {
      tickets.add({
        revision: 'fixture',
        ref: { source: 'fake', id, title: id },
        title: id,
        body,
        state: 'Ready',
        resolved: false,
        labels: [],
      })
      const requested = await store.appendRepo(repo, {
        actor: humanActor('operator'),
        type: 'ticket.start-requested',
        payload: { ticket: { source: 'fake', id }, priority: 'manual' },
      })
      seqs.push(requested.seq)
    }
    // One canonical reduction per key happens before anything is measured.
    await readRepositoryFacts(store, repo)
    await readBuildDigests(store, repo)
    for (let i = 1; i <= fleet; i++) await readBuildFacts(store, `fleet-${i}`)
    await store.getReducerValue({ kind: 'repo', repo }, { reducer: 'forgeHealthValue' })
    const dispatcher = () =>
      new Dispatcher({
        store,
        tickets,
        workspaces: {
          name: 'remote-test',
          preservation: async () => ({ outcome: 'preserved', heads: [] }),
          recovery: {
            fence: async () => ({ outcome: 'confirmed' }),
            reap: async () => ({
              outcome: 'confirmed',
              snapshots: { outcome: 'confirmed', deleted: 0 },
            }),
          },
          provision: async (input) => ({
            provider: 'remote-test',
            ref: `${input.branch}-g${input.generation ?? 0}`,
            path: '/remote/workspace',
            branch: input.branch,
            base: { source: 'existing' as const, sha },
          }),
          release: async () => {},
        },
        forge: (() => {
          const forge = new FakeForge()
          forge.seedBranch('main', sha)
          return forge
        })(),
        config,
        repo,
        exec: async () => ({ stdout: `${sha}\trefs/heads/main\n`, stderr: '', exitCode: 0 }),
        launchRunner: async (slug: string) => {
          // A launched runner holds a healthy lease, so later passes skip it.
          await store.claimLease(slug, `${slug}-runner`, 86_400_000)
          return 'scheduled' as const
        },
        ids: sequentialIds(),
        clock,
      })
    /** One pass on a fresh dispatcher, intake off: only start requests claim. */
    const pass = async (bounded: boolean) => {
      now += 60_000
      const ticking = dispatcher()
      return measureStoreReads(store, () =>
        ticking
          .tick({ acceptNewWork: false, ...(bounded ? { deadlineAt: now + 210_000 } : {}) })
          .then(() => ticking.drainProvisioning()),
      )
    }
    const carry = () =>
      store.appendRepo(repo, {
        actor: DISPATCHER,
        type: 'dispatcher.work-deferred',
        payload: { builds: [], starts: [...seqs].reverse() },
      })
    /** The carries recorded so far, as JSON, consecutive duplicates merged:
     * a pass that leaves its carry unchanged adds none. */
    const hints = async () =>
      journalCarries(await store.getRepoEvents(repo))
        .map((carry) => JSON.stringify(carry))
        .filter((carry, i, all) => i === 0 || carry !== all[i - 1]).length
    const started = async () =>
      (await store.getRepoEvents(repo)).filter(
        (event) =>
          event.type === 'ticket.start-settled' &&
          (event.payload as { outcome: string }).outcome === 'started',
      ).length
    return { store, pass, carry, hints, started }
  }
  const total = (metrics: StoreReadMetrics) =>
    Object.values(metrics.requests).reduce((sum, calls) => sum + calls, 0)
  const totalWithoutWakeHead = (metrics: StoreReadMetrics) =>
    Object.entries(metrics.requests).reduce(
      (sum, [name, calls]) => sum + (name === 'getRepoWakeHead' ? 0 : calls),
      0,
    )
  const claims: unknown[] = []
  const carries: unknown[] = []
  for (const [length, fleet] of [
    [100, 20],
    [100_000, 200],
  ] as const) {
    // Three candidates claimed one at a time against one batch.
    const interleaving = await world(length, fleet, 8)
    const interleaved = await interleaving.pass(true)
    const batching = await world(length, fleet, 8)
    const batched = await batching.pass(false)
    expect([await interleaving.started(), await batching.started()]).toEqual([3, 3])
    expect(interleaved.rows).toBeLessThanOrEqual(batched.rows)
    // An unchanged repeat reads no repository row and no fleet row. (Each
    // bounded pass re-reads the newest row of a build created since its
    // last snapshot, as it did before #1460; that row count is the same at
    // every size.) Settling ends with a pass that records no new pass state:
    // the wake watermark has caught up with the claimed builds' writes (#1493).
    await settlePassState(interleaving.store, repo, () => interleaving.pass(true))
    const repeat = await interleaving.pass(true)
    expect(repeat.repoRows).toBe(0)
    expect(repeat.read.filter((row) => row.slug.startsWith('fleet-'))).toEqual([])
    // A bounded pass polls `getRepoWakeHead` once per started work item (#1495
    // AC 4), so visiting the `fleet` builds on a cold full pass adds exactly
    // `fleet` wake-head reads over an unbounded pass; every other store request
    // stays fleet-independent.
    claims.push({
      addedRows: interleaved.rows - batched.rows,
      addedRequests: totalWithoutWakeHead(interleaved) - totalWithoutWakeHead(batched),
      addedWakeHeadOverFleet:
        (interleaved.requests.getRepoWakeHead ?? 0) -
        (batched.requests.getRepoWakeHead ?? 0) -
        fleet,
      repeatRows: repeat.rows,
    })

    // Carried requests waiting for a slot: read first, evaluated, not carried.
    const plain = await world(length, fleet, 0)
    const without = await plain.pass(true)
    const carrying = await world(length, fleet, 0)
    await carrying.carry()
    const withCarry = await carrying.pass(true)
    // The carry adds no event row the same pass without it did not read.
    expect(withCarry.rows).toBe(without.rows)
    carries.push({ added: total(withCarry) - total(without) })
    // Unchanged: the next pass writes no hint.
    const written = await carrying.hints()
    await carrying.pass(true)
    expect(await carrying.hints()).toBe(written)
  }
  // The same at every fleet size and log length.
  expect(claims[1]).toEqual(claims[0])
  expect(carries[1]).toEqual(carries[0])
  return { interleavedClaims: claims[0], carry: carries[0] }
}

/** #1435: a parked admission an earlier bounded pass carried, with the
 * occupancy it measured. The early stage rebuilds occupancy from that
 * witness and the changed-builds feed, never by measuring the fleet: what a
 * carry adds to a whole bounded pass is the same at 2 and 40 unrelated idle
 * builds (a quarter of them idle collecting nodes) and at 100 and 100,000
 * repository events, while the janitor, recovery and the sweep each stop at
 * their first item and leave most builds unread. The stage reads only the
 * witness holders and the carried waiter; the feed reads no event row; with
 * nothing carried it makes no store request. */
async function carriedAdmissionReadBudget(): Promise<Record<string, unknown>> {
  const { MemoryBuildStore } = await import('../store/memory')
  const repo = '/repos/carried-admission'
  const sha = 'a'.repeat(40)
  const config = parseConfig('capacity = 8\n[tickets]\nsource = "file"\nreadyState = "Ready"\n')
  const holders = ['holder-1', 'holder-2', 'holder-3']
  // Last in key order, so the sweep's first item is never the waiter.
  const waiter = 'zz-waiter'
  async function world(length: number, unrelated: number, carried: boolean) {
    let now = Date.parse('2026-12-01T00:00:00.000Z')
    const clock = () => new Date(now)
    const store = new MemoryBuildStore({ clock })
    await store.ensureRepo(repo)
    const create = async (slug: string, kind?: 'node') => {
      const ticket = { source: 'fake', id: `T-${slug}`, title: slug }
      await store.createBuild({
        slug,
        repo,
        ticket,
        branch: slug,
        created: {
          actor: DISPATCHER,
          type: 'build.created',
          payload: { ticket, repo, baseBranch: 'main', ...(kind ? { kind } : {}) },
        },
      })
      if (kind === 'node') {
        await store.append(slug, { actor: DISPATCHER, type: 'node.opened', payload: { sha } })
        await store.append(slug, {
          actor: DISPATCHER,
          type: 'node.poll-checked',
          payload: {
            activityKey: 'idle',
            unchangedSince: clock().toISOString(),
            nodeIdleAfterSeconds: 600,
            nodeIdlePollSeconds: 120,
          },
        })
        return
      }
      await store.append(slug, {
        actor: DISPATCHER,
        type: 'workspace.provisioned',
        payload: {
          provider: 'remote-test',
          ref: `${slug}-g0`,
          path: '/remote/workspace',
          branch: slug,
          base: { source: 'existing', sha },
        },
      })
      await store.append(slug, {
        actor: DISPATCHER,
        type: 'spec.imported',
        payload: { artifact: { kind: 'spec', rev: 0 }, ticket },
      })
      await store.append(slug, {
        actor: DISPATCHER,
        type: 'target.moved',
        payload: { branch: 'main', sha },
      })
      await store.append(slug, { actor: DISPATCHER, type: 'slot.admitted', payload: {} })
      await store.append(slug, {
        actor: DISPATCHER,
        type: 'execution.started',
        payload: { provider: 'remote-test', workspaceRef: `${slug}-g0`, instance: `${slug}-i` },
      })
    }
    const ended = (slug: string) =>
      store.append(slug, {
        actor: DISPATCHER,
        type: 'execution.ended',
        payload: {
          instance: `${slug}-i`,
          workspaceRef: `${slug}-g0`,
          outcome: 'completed',
          exitCode: 0,
        },
      })
    const raise = (slug: string) =>
      store.append(slug, {
        actor: KERNEL,
        type: 'escalation.raised',
        payload: { id: `esc_${slug}`, phase: 'plan', source: 'agent', question: 'which way?' },
      })
    // Holders: running under a live runner.
    for (const slug of holders) {
      await create(slug)
      await store.append(slug, { actor: KERNEL, type: 'plan.started', payload: { round: 1 } })
      await store.claimLease(slug, `${slug}-runner`, 86_400_000)
    }
    // Unrelated idle builds: leaves blocked on a question and collecting nodes.
    for (let i = 1; i <= unrelated; i++) {
      const slug = `idle-${String(i).padStart(2, '0')}`
      if (i % 4 === 0) await create(slug, 'node')
      else {
        await create(slug)
        await store.append(slug, { actor: KERNEL, type: 'plan.started', payload: { round: 1 } })
        await ended(slug)
        await raise(slug)
      }
    }
    // The waiter: its escalation was answered, so it requests a slot to resume.
    await create(waiter)
    await store.append(waiter, { actor: KERNEL, type: 'plan.started', payload: { round: 1 } })
    await ended(waiter)
    await raise(waiter)
    await store.append(waiter, {
      actor: humanActor('operator'),
      type: 'escalation.answered',
      payload: { id: `esc_${waiter}`, answer: 'this way', resolution: 'guidance' },
    })
    await seedRepoFiller(store, repo, length)
    const position = await store.getRepoChangePosition(repo)
    if (carried)
      await store.appendRepo(repo, {
        actor: DISPATCHER,
        type: 'dispatcher.work-deferred',
        payload: {
          builds: [],
          parked: {
            slugs: [waiter],
            witness: {
              position,
              holders,
              waiters: [{ slug: waiter, level: 'normal' }],
              volatile: [],
            },
          },
        },
      })
    now += 60_000
    const launches: string[] = []
    const dispatcher = () =>
      new Dispatcher({
        store,
        tickets: new FakeTicketSource([]),
        workspaces: {
          name: 'remote-test',
          preservation: async () => ({ outcome: 'preserved', heads: [] }),
          recovery: {
            fence: async () => ({ outcome: 'confirmed' }),
            reap: async () => ({
              outcome: 'confirmed',
              snapshots: { outcome: 'confirmed', deleted: 0 },
            }),
          },
          provision: async (input) => ({
            provider: 'remote-test',
            ref: `${input.branch}-g${input.generation ?? 0}`,
            path: '/remote/workspace',
            branch: input.branch,
            base: { source: 'existing' as const, sha },
          }),
          release: async () => {},
        },
        forge: (() => {
          const forge = new FakeForge()
          forge.seedBranch('main', sha)
          forge.seedBranch(`ab-node/${slug}`, sha)
          return forge
        })(),
        config,
        repo,
        exec: async () => ({ stdout: `${sha}\trefs/heads/main\n`, stderr: '', exitCode: 0 }),
        launchRunner: async (launched: string) => {
          launches.push(launched)
          return 'scheduled' as const
        },
        ids: sequentialIds(),
        clock,
      })
    // One canonical reduction per key happens before anything is measured.
    await readRepositoryFacts(store, repo)
    await readBuildDigests(store, repo)
    for (const record of await store.listBuilds()) await readBuildFacts(store, record.slug)
    /** One bounded pass on a fresh dispatcher whose pre-floor loops and
     * uncarried waiting-leaf admission each stop after their first item: the
     * clock passes the place's cut once that item started. */
    const pass = async () => {
      const ticking = dispatcher()
      const gate = Reflect.get(ticking, 'placeGate') as (opts?: { deadlineAt?: number }) => boolean
      const tracker = () =>
        Reflect.get(ticking, 'pass') as { startedCount: (place: string) => number }
      Reflect.set(ticking, 'placeGate', (opts?: { deadlineAt?: number }) => {
        const active = Reflect.get(ticking, 'activePlace') as string | undefined
        const cut =
          opts?.deadlineAt ?? (Reflect.get(ticking, 'placeSoftCutAt') as number | undefined)
        const admissionCap = carried ? 1 : 0
        if (
          active !== undefined &&
          cut !== undefined &&
          now <= cut &&
          ((['settlement', 'woken', 'due'].includes(active) &&
            tracker().startedCount(active) > 0) ||
            (active === 'admission' && tracker().startedCount('admission') > admissionCap))
        )
          now = cut + 1
        return gate.call(ticking, opts)
      })
      const service = Reflect.get(ticking, 'serviceCarriedAdmissions') as (
        ...args: unknown[]
      ) => Promise<void>
      let early: StoreReadMetrics | undefined
      Reflect.set(ticking, 'serviceCarriedAdmissions', async (...args: unknown[]) => {
        early = await measureStoreReads(store, () => service.apply(ticking, args))
      })
      const whole = await measureStoreReads(store, () =>
        ticking
          .tick({ acceptNewWork: false, deadlineAt: now + 250_000 })
          .then(() => ticking.drainProvisioning()),
      )
      return { whole, early }
    }
    return { store, launches, position, pass }
  }

  /** What the carry adds to the whole pass: external store requests, every
   * store call including the store's calls to itself (a roster listing costs
   * one record snapshot per build), and bytes returned. */
  const added: Record<string, { requests: number; calls: Record<string, number>; bytes: number }> =
    {}
  let stage: Record<string, number> | undefined
  for (const length of [100, 100_000])
    for (const unrelated of [2, 40]) {
      const plain = await world(length, unrelated, false)
      const without = await plain.pass()
      // Nothing carried: the stage makes no store request at all.
      expect(without.early).toBeUndefined()
      expect(plain.launches).toEqual([])
      const carrying = await world(length, unrelated, true)
      const feed = await measureStoreReads(carrying.store, async () => {
        await carrying.store.listBuildsChangedSince(repo, carrying.position)
      })
      expect(feed.rows + feed.repoRows).toBe(0)
      const withCarry = await carrying.pass()
      expect(carrying.launches).toEqual([waiter])
      // The stage reads the witness holders and the waiter, nothing else.
      expect(Object.keys(withCarry.early!.slugs).sort()).toEqual([...holders, waiter].sort())
      stage ??= withCarry.early!.calls
      expect(withCarry.early!.calls).toEqual(stage)
      const total = (metrics: StoreReadMetrics) =>
        Object.values(metrics.requests).reduce((sum, calls) => sum + calls, 0)
      const calls: Record<string, number> = {}
      for (const name of new Set([
        ...Object.keys(withCarry.whole.calls),
        ...Object.keys(without.whole.calls),
      ])) {
        const more = (withCarry.whole.calls[name] ?? 0) - (without.whole.calls[name] ?? 0)
        if (more !== 0) calls[name] = more
      }
      added[`${length}:${unrelated}`] = {
        requests: total(withCarry.whole) - total(without.whole),
        calls,
        bytes: withCarry.whole.bytes - without.whole.bytes,
      }
      // The carry reads no build event row the same pass without it did not.
      const seen = new Set(without.whole.read.map((row) => `${row.slug}:${row.seq}`))
      expect(withCarry.whole.read.filter((row) => !seen.has(`${row.slug}:${row.seq}`))).toEqual([])
    }
  // The same at every fleet size and log length: no added roster re-listing.
  // The same at every fleet size and log length: no added roster re-listing
  // (a listing snapshots every build) and no data that grows with the fleet.
  // Returned bytes vary only by the digit widths of positions, sequence numbers
  // and timestamps inside the reduced values, a few dozen bytes at most.
  const [first, ...rest] = Object.values(added)
  for (const other of rest) {
    expect({ requests: other.requests, calls: other.calls }).toEqual({
      requests: first!.requests,
      calls: first!.calls,
    })
    expect(Math.abs(other.bytes - first!.bytes)).toBeLessThan(200)
  }
  return { stageCalls: stage, addedPerPass: first }
}

/** #1431: carried ticket-preparation attempts. The early stage resumes each
 * from its durable boundaries: one `tickets.get`, no ready listing, no
 * capacity measurement and no read of any build but the one it creates,
 * whatever the fleet of compatible, slot-holding builds, the repository log
 * length or the ready queue. A deferred, never-claimed admission and a
 * claimed attempt the deadline cut cost the same at every size. */
async function carriedPreparationReadBudget(): Promise<Record<string, unknown>> {
  const { MemoryBuildStore } = await import('../store/memory')
  const repo = '/repos/carried-preparation'
  const sha = 'a'.repeat(40)
  const config = parseConfig('[tickets]\nsource = "file"\nreadyState = "Ready"\n')
  const body = [
    'Login attempts are currently unlimited; throttle repeated failures.',
    '',
    '## Acceptance criteria',
    '',
    '- a sixth failed login within five minutes returns 429',
    '',
    '## Out of scope',
    '',
    '- captcha',
    '',
  ].join('\n')
  const readyTicket = (id: string): Ticket => ({
    revision: 'fixture',
    ref: { source: 'fake', id, title: id },
    title: id,
    body,
    state: 'Ready',
    resolved: false,
    labels: [],
  })
  async function world(length: number, fleet: number, ready: number, kind: 'deferred' | 'cut') {
    let now = Date.parse('2026-12-01T00:00:00.000Z')
    const clock = () => new Date(now)
    const store = new MemoryBuildStore({ clock })
    await store.ensureRepo(repo)
    // Compatible, nonterminal builds holding slots under a live runner.
    for (let i = 1; i <= fleet; i++) {
      const slug = `fleet-${i}`
      const ticket = { source: 'fake', id: `T-${slug}` }
      await store.createBuild({
        slug,
        repo,
        ticket,
        branch: slug,
        created: {
          actor: DISPATCHER,
          type: 'build.created',
          payload: { ticket, repo, baseBranch: 'main' },
        },
      })
      await store.append(slug, {
        actor: DISPATCHER,
        type: 'spec.imported',
        payload: { artifact: { kind: 'spec', rev: 0 }, ticket },
      })
      await store.append(slug, { actor: DISPATCHER, type: 'slot.admitted', payload: {} })
      await store.append(slug, {
        actor: KERNEL,
        type: 'runner.attached',
        payload: { instance: `${slug}-runner`, host: 'remote' },
      })
      await store.append(slug, { actor: KERNEL, type: 'plan.started', payload: { round: 1 } })
      await store.claimLease(slug, `${slug}-runner`, 86_400_000)
    }
    await seedRepoFiller(store, repo, length)
    const tickets = new FakeTicketSource([])
    for (let i = 1; i <= ready; i++) tickets.add(readyTicket(`T-ready-${i}`))
    const carried = readyTicket('T-carried')
    tickets.add(carried)
    const ref = { source: 'fake', id: 'T-carried' }
    await store.appendRepo(repo, {
      actor: DISPATCHER,
      type: 'ticket-preparation.intended',
      payload: {
        attempt: 'prep_carried',
        ticket: ref,
        readyState: 'Ready',
        claimedState: 'Doing',
        workDeadlineAt: new Date(now - 60_000).toISOString(),
        ...(kind === 'deferred' ? { claimDeferred: true as const } : {}),
      },
    })
    if (kind === 'cut') {
      await tickets.claim('T-carried')
      await store.appendRepo(repo, {
        actor: DISPATCHER,
        type: 'ticket-preparation.claimed',
        payload: { attempt: 'prep_carried', ticket: ref },
      })
    }
    await store.appendRepo(repo, {
      actor: DISPATCHER,
      type: 'dispatcher.work-deferred',
      payload: { builds: [], tickets: [{ ticket: ref, attempt: 'prep_carried' }] },
    })
    const sourceCalls: Record<string, number> = {}
    for (const method of ['get', 'listReady', 'claim'] as const) {
      const original = tickets[method].bind(tickets) as (...args: unknown[]) => Promise<unknown>
      Reflect.set(tickets, method, (...args: unknown[]) => {
        sourceCalls[method] = (sourceCalls[method] ?? 0) + 1
        return original(...args)
      })
    }
    // One canonical reduction per key happens before anything is measured.
    await readRepositoryFacts(store, repo)
    await readBuildDigests(store, repo)
    for (let i = 1; i <= fleet; i++) await readBuildFacts(store, `fleet-${i}`)
    // The forge guard's health value, which the slug probe reads.
    await store.getReducerValue({ kind: 'repo', repo }, { reducer: 'forgeHealthValue' })
    now += 60_000
    const dispatcher = new Dispatcher({
      store,
      tickets,
      workspaces: {
        name: 'remote-test',
        preservation: async () => ({ outcome: 'preserved', heads: [] }),
        recovery: {
          fence: async () => ({ outcome: 'confirmed' }),
          reap: async () => ({
            outcome: 'confirmed',
            snapshots: { outcome: 'confirmed', deleted: 0 },
          }),
        },
        provision: async (input) => ({
          provider: 'remote-test',
          ref: `${input.branch}-g${input.generation ?? 0}`,
          path: '/remote/workspace',
          branch: input.branch,
          base: { source: 'existing' as const, sha },
        }),
        release: async () => {},
      },
      forge: (() => {
        const forge = new FakeForge()
        forge.seedBranch('main', sha)
        return forge
      })(),
      config,
      repo,
      exec: async () => ({ stdout: `${sha}\trefs/heads/main\n`, stderr: '', exitCode: 0 }),
      launchRunner: async () => 'scheduled' as const,
      ids: sequentialIds(),
      clock,
    })
    const stage = Reflect.get(dispatcher, 'serviceDeferredWork') as (
      ...args: unknown[]
    ) => Promise<void>
    let early: StoreReadMetrics | undefined
    let earlySource: Record<string, number> = {}
    Reflect.set(dispatcher, 'serviceDeferredWork', async (...args: unknown[]) => {
      const before = { ...sourceCalls }
      early = await measureStoreReads(store, () => stage.apply(dispatcher, args))
      earlySource = Object.fromEntries(
        Object.entries(sourceCalls)
          .map(([method, n]) => [method, n - (before[method] ?? 0)] as const)
          .filter(([, n]) => n > 0),
      )
    })
    await dispatcher.tick({ acceptNewWork: true })
    await dispatcher.drainProvisioning()
    const owned = (await store.getRepoEvents(repo)).findLast(
      (event) => event.type === 'ticket-preparation.resolved',
    )
    expect(owned?.payload).toMatchObject({ attempt: 'prep_carried', outcome: 'owned' })
    const fresh = (await store.listBuilds()).filter((record) => !record.slug.startsWith('fleet-'))
    expect(fresh.map((record) => record.ticket?.id)).toEqual(['T-carried'])
    return { early: early!, source: earlySource, created: fresh[0]!.slug, length }
  }
  const costs: Record<string, unknown> = {}
  for (const kind of ['deferred', 'cut'] as const) {
    const runs: unknown[] = []
    for (const [length, fleet, ready] of [
      [100, 20, 5],
      [100_000, 200, 500],
    ] as const) {
      const { early, source, created } = await world(length, fleet, ready, kind)
      // Only the attempt's own new build; never the fleet.
      expect(Object.keys(early.slugs)).toEqual([created])
      // One ticket read, and a claim only for the never-claimed admission.
      expect(source).toEqual(kind === 'deferred' ? { get: 1, claim: 1 } : { get: 1 })
      runs.push({ calls: early.calls, slugs: Object.values(early.slugs), repoRows: early.repoRows })
    }
    expect(runs[1]).toEqual(runs[0])
    costs[kind] = runs[0]
  }
  return costs
}

/** #1409: carrying the rotated loops' positions between bounded passes, and
 * checking mixed-version deferral only on the build acted on. Positions come
 * from the repository facts the tick's refresh already reduced, so carrying
 * one adds no read; a pass that cuts no loop writes nothing once they are
 * clear. No listing reads a build's facts for compatibility: settled builds
 * a newer writer's decisive fact defers are never read, however many there
 * are. Fresh dispatchers per tick: no per-process cache. */
export async function passStateReadBudget(): Promise<void> {
  const { newerFact, seedNewerMemoryFact } = await import('./newer-writer')
  const { MemoryBuildStore } = await import('../store/memory')
  const repo = '/repos/pass-cursors'
  const sha = 'a'.repeat(40)
  const config = parseConfig('[tickets]\nsource = "file"\nreadyState = "Ready"\n')
  async function world(length: number, settled: number) {
    let now = Date.parse('2026-12-01T00:00:00.000Z')
    const clock = () => new Date(now)
    const store = new MemoryBuildStore({ clock })
    await store.ensureRepo(repo)
    const create = async (slug: string) => {
      const ticket = { source: 'fake', id: `T-${slug}`, title: slug }
      await store.createBuild({
        slug,
        repo,
        ticket,
        branch: `ab/${slug}`,
        created: {
          actor: DISPATCHER,
          type: 'build.created',
          payload: { ticket, repo, baseBranch: 'main' },
        },
      })
      return ticket
    }
    const running = async (slug: string) => {
      const ticket = await create(slug)
      for (const event of [
        {
          type: 'workspace.provisioned',
          payload: {
            provider: 'fake',
            ref: `/ws/ab/${slug}`,
            branch: `ab/${slug}`,
            base: { source: 'remote', sha },
          },
        },
        { type: 'spec.imported', payload: { artifact: { kind: 'spec', rev: 0 }, ticket } },
        { type: 'target.moved', payload: { branch: 'main', sha } },
        { type: 'slot.admitted', payload: {} },
      ])
        await store.append(slug, { actor: DISPATCHER, ...event } as never)
      await store.append(slug, { actor: KERNEL, type: 'plan.started', payload: { round: 1 } })
    }
    // The janitor's work: running leaves with live runners and long histories.
    const busy = ['busy-a', 'busy-b']
    for (const slug of busy) {
      await running(slug)
      await seedBuildFiller(store, slug, length, INERT_BUILD_FILLER)
      await store.claimLease(slug, `${slug}-runner`, 365 * 24 * 3_600_000)
    }
    // Settled builds a newer writer's decisive fact defers.
    const deferred: string[] = []
    for (let i = 1; i <= settled; i++) {
      const slug = `settled-${i}`
      await create(slug)
      await store.append(slug, {
        actor: DISPATCHER,
        type: 'build.completed',
        payload: { outcome: 'merged' },
      })
      seedNewerMemoryFact(store, newerFact(3, 'decisive', slug))
      deferred.push(slug)
    }
    // One live build it defers, which the stages reach.
    await running('live-mixed')
    seedNewerMemoryFact(
      store,
      newerFact((await store.getEvents('live-mixed')).length + 1, 'decisive', 'live-mixed'),
    )
    now += 3_600_000
    // One canonical reduction per key happens before anything is measured.
    await readRepositoryFacts(store, repo)
    await readBuildDigests(store, repo)
    for (const slug of [...busy, 'live-mixed', ...deferred]) await readBuildFacts(store, slug)
    const forge = new FakeForge()
    forge.seedBranch('main', sha)
    const tick = async () => {
      const dispatcher = new Dispatcher({
        store,
        tickets: new FakeTicketSource([]),
        workspaces: new FakeWorkspaceProvider({
          root: '/ws',
          mode: 'logical',
          base: { source: 'remote', sha },
        }),
        forge,
        config,
        repo,
        exec: async () => ({ stdout: `${sha}\trefs/heads/main\n`, stderr: '', exitCode: 0 }),
        launchRunner: async () => 'scheduled' as const,
        ids: sequentialIds(),
        clock,
      })
      const facts: Record<string, number> = {}
      const read = store.getReducerValue.bind(store)
      store.getReducerValue = async (...args: Parameters<typeof read>) => {
        const [scope, request] = args
        if (scope.kind === 'build' && request.reducer === 'buildReadFacts')
          facts[scope.slug] = (facts[scope.slug] ?? 0) + 1
        return read(...args)
      }
      const positions = async () =>
        (await store.getRepoEvents(repo)).filter((e) => e.type === 'dispatcher.pass-state').length
      const before = await positions()
      try {
        let janitor: import('../events/repository').JanitorPassRecord | undefined
        const metrics = await measureStoreReads(store, async () => {
          await dispatcher.tick({ acceptNewWork: false, deadlineAt: now + 250_000 })
          janitor = dispatcher.janitorPassSummary()
        })
        // The store's public reads: what a remote store would serve.
        const calls = Object.fromEntries(
          Object.entries(metrics.calls).filter(([name]) =>
            [
              'getReducerValue',
              'getRepoBuildDigests',
              'listBuilds',
              'getArtifact',
              'getRepo',
              'getEvents',
              'getRepoEvents',
              'getBuild',
              // The janitor's wake reads (#1493).
              'getRepoWakeHead',
              'listBuildsChangedSince',
              'listWorkBuilds',
              // The open-build listing recovery and the sweep share (#1510).
              'listOpenBuilds',
            ].includes(name),
          ),
        )
        return {
          calls,
          repoRows: metrics.repoRows,
          facts,
          wrote: (await positions()) - before,
          // The janitor breakdown (#1481): one artifact write, no artifact read.
          janitor,
          deposits: metrics.calls.putRepoArtifact ?? 0,
          artifactReads:
            (metrics.calls.listRepoArtifacts ?? 0) + (metrics.calls.getRepoArtifact ?? 0),
        }
      } finally {
        store.getReducerValue = read
        now += 60_000
      }
    }
    const carry = (cursors: Record<string, string>) =>
      store.appendRepo(repo, {
        actor: DISPATCHER,
        type: 'dispatcher.pass-cursors',
        payload: { cursors },
      })
    const wake = (slug: string) =>
      store.append(slug, {
        actor: DISPATCHER,
        type: 'target.moved',
        payload: { branch: 'main', sha },
      })
    /** Record the latest pass state again with retired cursors, as a
     * release before #1510 would. */
    const retire = async (cursors: Record<string, string>) => {
      const latest = (await store.getRepoEvents(repo)).findLast(
        (event) => event.type === 'dispatcher.pass-state',
      )!.payload as import('../processes/pass-state').PassState
      await store.appendRepo(repo, {
        actor: DISPATCHER,
        type: 'dispatcher.pass-state',
        payload: { ...latest, cursors: { ...latest.cursors, ...cursors } },
      })
    }
    return { tick, carry, wake, retire, deferred }
  }

  // Whole-pass boundary, with fresh Dispatcher and RepoViewStore each time.
  // Vary parked work independently of settled history; a warm cache cannot
  // hide discovery, safety scheduling or snapshot repair costs.
  async function quietWorld(settled: number, parked: number, hosted: boolean, bounded: boolean) {
    const now = Date.parse('2026-12-01T00:00:00.000Z')
    const clock = () => new Date(now)
    const store = new MemoryBuildStore({ clock })
    await store.ensureRepo(repo)
    const tickets = new FakeTicketSource([])
    if (hosted) Object.defineProperty(tickets, 'name', { value: 'hosted' })
    const future = new Date(now + 600_000).toISOString()
    const safetyPolls: { slug: string; at: string }[] = []
    for (const [prefix, count] of [
      ['settled', settled],
      ['parked', parked],
    ] as const) {
      for (let i = 0; i < count; i++) {
        const slug = `${prefix}-${i}`
        await store.createBuild({ slug, repo, branch: `ab/${slug}` })
        await store.append(
          slug,
          prefix === 'settled'
            ? { actor: DISPATCHER, type: 'build.completed', payload: { outcome: 'merged' } }
            : { actor: KERNEL, type: 'build.paused', payload: {} },
        )
        if (prefix === 'parked') safetyPolls.push({ slug, at: future })
        await readBuildFacts(store, slug)
      }
    }
    await store.appendRepo(repo, {
      actor: { kind: 'ingester', source: 'github-webhook' },
      type: 'forge.webhook-received',
      payload: { forge: 'github', event: 'push', deliveryId: 'verified' },
    })
    await store.appendRepo(repo, {
      actor: DISPATCHER,
      type: 'dispatcher.pass-state',
      payload: {
        watermark: await store.getRepoWakeHead(repo),
        backstopAt: clock().toISOString(),
        pending: [],
        safetyPolls: safetyPolls.sort((a, b) => (a.slug < b.slug ? -1 : a.slug > b.slug ? 1 : 0)),
        ...(hosted ? { identity: { source: 'hosted', migrations: 0, covered: true } } : {}),
      },
    })
    await readRepositoryFacts(store, repo)
    await readBuildDigests(store, repo)
    const tick = async (idle = true) => {
      const actions: string[] = []
      const guard = <T extends object>(port: T): T =>
        new Proxy(port, {
          get(target, key) {
            const value = Reflect.get(target, key, target)
            return typeof value === 'function'
              ? (...args: unknown[]) => {
                  actions.push(String(key))
                  return value.apply(target, args)
                }
              : value
          },
        })
      const digests: string[] = []
      const read = store.getReducerValue.bind(store)
      store.getReducerValue = async (...args: Parameters<typeof read>) => {
        if (args[0].kind === 'build' && args[1].reducer === 'buildDigest')
          digests.push(args[0].slug)
        return read(...args)
      }
      try {
        const dispatcher = new Dispatcher({
          store: new RepoViewStore(store, { repo }),
          tickets,
          workspaces: guard(
            new FakeWorkspaceProvider({
              root: '/ws',
              mode: 'logical',
              base: { source: 'remote', sha },
            }),
          ),
          forge: guard(new FakeForge()),
          config,
          repo,
          clock,
          ids: sequentialIds(),
          exec: async () => {
            actions.push('git')
            return { stdout: '', stderr: '', exitCode: 0 }
          },
          launchRunner: async () => {
            actions.push('launch')
            return 'scheduled' as const
          },
        })
        const metrics = await measureStoreReads(store, () =>
          dispatcher
            .tick({
              acceptNewWork: false,
              ...(bounded ? { deadlineAt: now + 250_000 } : {}),
            })
            .then(() => {}),
        )
        for (const name of ['listBuilds', 'listOpenBuilds', 'getRepoBuildDigests'])
          expect(metrics.calls[name] ?? 0).toBe(0)
        if (idle) {
          expect(metrics.rows).toBe(0)
          expect(metrics.repoRows).toBe(0)
          expect([...STORE_WRITES].reduce((n, name) => n + (metrics.calls[name] ?? 0), 0)).toBe(0)
          expect(actions).toEqual([])
        }
        return { calls: metrics.calls, digests }
      } finally {
        store.getReducerValue = read
      }
    }
    const idle = await tick()
    expect(idle.digests).toEqual([])
    expect(await tick()).toEqual(idle)
    // A quiet bookkeeping write must not advance the wake feed.
    const wake = await store.getRepoWakeHead(repo)
    await store.append('parked-0', {
      actor: DISPATCHER,
      type: 'target.distance',
      payload: { branch: 'main', sha, head: null, count: null },
    })
    expect(await store.getRepoWakeHead(repo)).toBe(wake)
    expect(await tick()).toEqual(idle)
    await store.append('parked-0', {
      actor: DISPATCHER,
      type: 'target.moved',
      payload: { branch: 'main', sha },
    })
    const woken = await tick(false)
    expect([...new Set(woken.digests)]).toEqual(['parked-0'])
    // Any quiet writes performed by that visit do not rediscover the build.
    const after = await tick()
    expect(after.digests).toEqual([])
    return idle
  }
  for (const hosted of [false, true])
    for (const bounded of [false, true]) {
      const baseline = await quietWorld(10, 10, hosted, bounded)
      expect(await quietWorld(1000, 10, hosted, bounded)).toEqual(baseline)
      expect(await quietWorld(10, 1000, hosted, bounded)).toEqual(baseline)
    }

  const measured: Record<string, unknown> = {}
  for (const length of [100, 100_000]) {
    for (const settled of [20, 200]) {
      const w = await world(length, settled)
      // Settle the first tick's own writes (deferral, observations), and the
      // pass state that moves the wake watermark past them (#1493).
      await w.tick()
      await w.tick()
      await w.tick()
      const plain = await w.tick()
      // Nothing cut and no position held: nothing written, no new row read.
      expect(plain.wrote).toBe(0)
      expect(plain.repoRows).toBe(0)
      // The janitor's wake reads (#1493, #1495): one pass-start head read plus
      // one constant mid-pass head read per started work item on a busy pass
      // (zero mid-pass reads on idle passes, pinned by `quietWorld` above and
      // `idleAndMidPassWakeReadBudget`), and no feed read while the head has
      // not moved. Indexed duty reads replace any open-build listing.
      expect(plain.calls.getRepoWakeHead).toBeGreaterThanOrEqual(1)
      expect(plain.calls.getRepoWakeHead).toBeLessThanOrEqual(1 + (plain.janitor?.visits ?? 0) + 4)
      expect(plain.calls.listWorkBuilds).toBeLessThanOrEqual(5)
      expect(plain.calls.listOpenBuilds).toBeUndefined()
      expect(plain.calls.listBuildsChangedSince).toBeUndefined()
      // Settled deferred builds are never read; the live one at most once.
      for (const slug of w.deferred) expect(plain.facts[slug]).toBeUndefined()
      expect(plain.facts['live-mixed']).toBe(1)
      // Recording the janitor breakdown reads nothing and writes one artifact.
      expect(plain.janitor!.visits).toBeGreaterThanOrEqual(2)
      const ops = plain.janitor!.operations.map((entry) => entry.op)
      expect(ops).toContain('build read')
      expect(ops).toContain('target observation')
      expect(plain).toMatchObject({ deposits: 1, artifactReads: 0 })
      // One woken build costs one feed read, and one record and one digest
      // re-read of that build, never a roster listing.
      await w.wake('busy-a')
      const woken = await w.tick()
      expect(woken.calls).toMatchObject({
        listBuildsChangedSince: 1,
        getBuild: plain.calls.getBuild,
      })
      await w.tick()
      // Legacy cursor facts are readable but have no scheduling effect.
      await w.carry({})
      const baseline = await w.tick()
      expect(baseline.wrote).toBe(0)
      await w.carry({ dispatches: 'busy-a' })
      const carried = await w.tick()
      // A newer legacy cursor fact has no live scheduling effect.
      expect(carried.wrote).toBe(0)
      expect(carried.calls).toEqual(baseline.calls)
      expect(carried.repoRows).toBe(baseline.repoRows)
      // The legacy row is read at most once more, then nothing.
      expect((await w.tick()).repoRows).toBeLessThanOrEqual(baseline.repoRows)
      const idle = await w.tick()
      expect(idle).toMatchObject({ wrote: 0, repoRows: 0, deposits: 1, artifactReads: 0 })
      // A pass state recorded with retired cursors (#1510) is cleared by one
      // write; they are never read or kept, and the pass then idles.
      await w.retire({ sweep: 'busy-a', executions: 'busy-b' })
      expect((await w.tick()).wrote).toBe(1)
      await w.tick()
      expect(await w.tick()).toMatchObject({ wrote: 0, repoRows: 0 })
      measured[`${length}:${settled}`] = { calls: plain.calls, facts: plain.facts }
    }
  }
  // The same reads at 100 and 100,000 events; the same facts reads whatever
  // the number of deferred builds, without any fleet digest batch.
  expect(measured['100:20']).toEqual(measured['100000:20'])
  expect(measured['100:200']).toEqual(measured['100000:200'])
  const facts = Object.values(measured).map((entry) => (entry as { facts: unknown }).facts)
  for (const other of facts) expect(other).toEqual(facts[0])
  // Prove constant idle bounded-pass reads (0 event rows, 0 writes, 0 mid-pass
  // wake/high-water reads when 0 items run) and bounded mid-pass wake polling
  // (1 constant `getRepoWakeHead` per item when unchanged; 1 constant
  // `getRepoHighWater` with 0 `refreshJournal` when only a build wakes;
  // incremental `repositoryReadFacts` refresh when a repo wake also lands).
  await idleAndMidPassWakeReadBudget()
  console.log('pass state read budget', {
    histories: [100, 100_000],
    settledDeferred: [20, 200],
    tick: measured['100:20'],
  })
}

/** Dispatch stage read budgets with fresh dispatcher and view each tick.
 * Named discovery must not read unrelated blocked or paused builds at 10 or
 * 1,000 parked builds, or event history at 100 or 100,000 events. Execution
 * settlement, ticket waits and expired leases are intentional indexed duties,
 * measured separately from the parked fleet. Includes a wake that launches a
 * build and named hand-backs that settle completed and missing builds. */
export async function boundedDispatchStagesReadBudget(): Promise<void> {
  const { newerFact, seedNewerMemoryFact } = await import('./newer-writer')
  const { MemoryBuildStore } = await import('../store/memory')
  const { RepoViewStore } = await import('../processes/repo-view')
  const { currentStoreCaller, withDispatcherRun } = await import('../store/caller-attribution')
  const { agentActor } = await import('../events/envelope')
  const repo = '/repos/bounded-stages'
  const sha = 'a'.repeat(40)
  const config = parseConfig('capacity = 10\n[tickets]\nsource = "file"\nreadyState = "Ready"\n')
  // Non-janitor places (mirrors original exclusion of `janitor`, which safety-polls
  // forge-waiting builds under FakeForge; the idle & mid-pass blocks below measure
  // the entire tick including `woken` and `due`).
  const STAGES = [
    'store-settlement',
    'continuations',
    'settlement',
    'waits',
    'early-starts',
    'floor-continuations',
    'admission',
    'intake',
    'recovery',
    'sweep',
  ]
  const ticketOf = (id: string, state: string): Ticket => ({
    revision: 'fixture',
    ref: { source: 'fake', id, title: id },
    title: id,
    body: 'body',
    state,
    resolved: false,
    labels: ['autobuild'],
  })
  async function world(length: number, settled: number, parked: number) {
    let now = Date.parse('2026-12-01T00:00:00.000Z')
    const clock = () => new Date(now)
    const store = new MemoryBuildStore({ clock })
    await store.ensureRepo(repo)
    const tickets = new FakeTicketSource([ticketOf('B', 'In Progress')])
    const create = async (slug: string) => {
      const ticket = { source: 'fake', id: `T-${slug}`, title: slug }
      tickets.add(ticketOf(ticket.id, 'In Progress'))
      await store.createBuild({
        slug,
        repo,
        ticket,
        branch: `ab/${slug}`,
        created: {
          actor: DISPATCHER,
          type: 'build.created',
          payload: { ticket, repo, baseBranch: 'main' },
        },
      })
      return ticket
    }
    const running = async (slug: string, filler = length) => {
      const ticket = await create(slug)
      for (const event of [
        {
          type: 'workspace.provisioned',
          payload: {
            provider: 'fake',
            ref: `/ws/ab/${slug}`,
            branch: `ab/${slug}`,
            base: { source: 'remote', sha },
          },
        },
        { type: 'spec.imported', payload: { artifact: { kind: 'spec', rev: 0 }, ticket } },
        { type: 'target.moved', payload: { branch: 'main', sha } },
        { type: 'slot.admitted', payload: {} },
      ])
        await store.append(slug, { actor: DISPATCHER, ...event } as never)
      await store.append(slug, { actor: KERNEL, type: 'plan.started', payload: { round: 1 } })
      await seedBuildFiller(store, slug, filler, INERT_BUILD_FILLER)
    }
    const escalate = (slug: string) =>
      store.append(slug, {
        actor: KERNEL,
        type: 'escalation.raised',
        payload: { id: `esc_${slug}`, phase: 'plan', source: 'agent', question: 'which way?' },
      })
    const YEAR = 365 * 24 * 3_600_000
    const parkedSlugs: string[] = []
    for (let i = 0; i < parked; i++) {
      const slug = `parked-${i}`
      await running(slug, 0)
      if (i % 2 === 0) await escalate(slug)
      else await store.append(slug, { actor: KERNEL, type: 'build.paused', payload: {} })
      parkedSlugs.push(slug)
    }
    // Live runners: settlement, recovery and the sweep never read them.
    for (const slug of ['busy-a', 'busy-b']) {
      await running(slug)
      await store.claimLease(slug, `${slug}-runner`, YEAR)
    }
    // A foreign open execution its provider still observes running.
    await running('exec-open')
    await store.append('exec-open', {
      actor: DISPATCHER,
      type: 'execution.started',
      payload: {
        provider: 'fake',
        workspaceRef: '/ws/ab/exec-open',
        instance: 'exec-open-runner',
        commandId: 'cmd-exec-open',
      },
    })
    await store.claimLease('exec-open', 'exec-open-runner', YEAR)
    // Holder-less and expired-lease builds the sweep visits.
    await running('blocked')
    await escalate('blocked')
    await running('expired')
    await escalate('expired')
    await store.claimLease('expired', 'expired-runner', 60_000)
    // An entered ticket wait on a ticket that stays in progress.
    await running('waiting')
    await store.append('waiting', {
      actor: agentActor('plan', 's_waiting'),
      type: 'wait.requested',
      payload: { id: 'wait_waiting', phase: 'plan', round: 1, tickets: ['B'], reason: 'r' },
    })
    await store.append('waiting', {
      actor: DISPATCHER,
      type: 'wait.entered',
      payload: {
        id: 'wait_waiting',
        escalation: 'esc_wait_waiting',
        tickets: [{ source: 'fake', id: 'B' }],
        reason: 'r',
        question: 'Waiting on B to complete.',
      },
    })
    const handback = async (slug: string) => {
      await store.appendRepo(repo, {
        actor: DISPATCHER,
        type: 'ticket.handed-back',
        payload: {
          ticket: { source: 'fake', id: `T-${slug}` },
          build: slug,
          cause: 'abort',
          state: 'Ready',
          role: 'ready',
        },
      })
    }
    // Settled builds, half of them deferred by a newer writer's decisive fact.
    const settledSlugs: string[] = []
    for (let i = 1; i <= settled; i++) {
      const slug = `settled-${i}`
      await create(slug)
      await store.append(slug, {
        actor: DISPATCHER,
        type: 'build.completed',
        payload: { outcome: 'merged' },
      })
      if (i % 2 === 0) seedNewerMemoryFact(store, newerFact(3, 'decisive', slug))
      settledSlugs.push(slug)
    }
    // A live build this runtime defers.
    await running('live-mixed')
    seedNewerMemoryFact(
      store,
      newerFact((await store.getEvents('live-mixed')).length + 1, 'decisive', 'live-mixed'),
    )
    now += 3_600_000
    await readRepositoryFacts(store, repo)
    await readBuildDigests(store, repo)
    const base = new FakeWorkspaceProvider({
      root: '/ws',
      mode: 'logical',
      base: { source: 'remote', sha },
    })
    const workspaces = Object.assign(Object.create(base) as typeof base, {
      buildExecution: {
        start: () => Promise.reject(new Error('no execution starts in this budget')),
        observe: async () => ({ state: 'running' as const }),
      },
    })
    const launches: string[] = []
    let batches = 0
    const dependencyStates = tickets.dependencyStates.bind(tickets)
    tickets.dependencyStates = async (ids) => {
      batches++
      return dependencyStates(ids)
    }
    const forge = new FakeForge()
    forge.seedBranch('main', sha)
    const tick = async (bounded: boolean) => {
      const stage = () => {
        const caller = currentStoreCaller()
        const name = caller?.kind === 'dispatcher' ? caller.stage : undefined
        return name !== undefined && STAGES.includes(name) ? name : undefined
      }
      /** Pass-wide listings and the stages' bounded queries, by stage. */
      const calls: Record<string, number> = {}
      const facts: Record<string, number> = {}
      const digests: string[] = []
      const values: Record<string, number> = {}
      const records: Record<string, number> = {}
      const note = (key: string) => {
        calls[key] = (calls[key] ?? 0) + 1
      }
      const view = new RepoViewStore(store, { repo })
      for (const name of [
        'listBuilds',
        'getRepoBuildDigests',
        'listBuildsForRepo',
        'listOpenBuilds',
      ] as const) {
        const original = (view[name] as (...args: unknown[]) => Promise<unknown>).bind(view)
        Reflect.set(view, name, (...args: unknown[]) => {
          const at = stage()
          if (at !== undefined) note(`${at}:${name}`)
          return original(...args)
        })
      }
      const buildEntries = view.buildEntries.bind(view)
      view.buildEntries = async (slugs) => {
        const entries = await buildEntries(slugs)
        if (stage() !== undefined) digests.push(...entries.map(({ record }) => record.slug))
        return entries
      }
      const listWorkBuilds = store.listWorkBuilds.bind(store)
      store.listWorkBuilds = async (...args) => {
        const at = stage()
        if (at !== undefined) note(`${at}:listWorkBuilds:${Object.keys(args[1] ?? {}).join()}`)
        return listWorkBuilds(...args)
      }
      const listOpenBuilds = store.listOpenBuilds.bind(store)
      store.listOpenBuilds = async (...args) => {
        const at = stage()
        if (at !== undefined) note(`${at}:listOpenBuilds`)
        return listOpenBuilds(...args)
      }
      const getBuild = store.getBuild.bind(store)
      store.getBuild = async (slug) => {
        const at = stage()
        if (at !== undefined) records[`${at}:${slug}`] = (records[`${at}:${slug}`] ?? 0) + 1
        return getBuild(slug)
      }
      const read = store.getReducerValue.bind(store)
      store.getReducerValue = async (...args: Parameters<typeof read>) => {
        const [scope, request] = args
        const at = stage()
        if (at !== undefined && scope.kind === 'build') {
          const key = `${at}:${scope.slug}:${request.reducer}`
          values[key] = (values[key] ?? 0) + 1
        }
        if (at !== undefined && scope.kind === 'build' && request.reducer === 'buildReadFacts')
          facts[`${at}:${scope.slug}`] = (facts[`${at}:${scope.slug}`] ?? 0) + 1
        if (at !== undefined && scope.kind === 'build' && request.reducer === 'buildDigest')
          digests.push(scope.slug)
        return read(...args)
      }
      const dispatcher = new Dispatcher({
        store: view,
        tickets,
        workspaces,
        forge,
        config,
        repo,
        exec: async () => ({ stdout: `${sha}\trefs/heads/main\n`, stderr: '', exitCode: 0 }),
        launchRunner: async (slug) => {
          launches.push(slug)
          return 'scheduled' as const
        },
        ids: sequentialIds(),
        clock,
      })
      const before = batches
      try {
        let report: Awaited<ReturnType<Dispatcher['tick']>> | undefined
        const metrics = await measureStoreReads(store, () =>
          withDispatcherRun('budget', async () => {
            report = await dispatcher.tick({
              acceptNewWork: false,
              ...(bounded ? { deadlineAt: now + 250_000 } : {}),
            })
          }),
        )
        const appends = [...STORE_WRITES].reduce((sum, name) => sum + (metrics.calls[name] ?? 0), 0)
        const admission = report!.places?.find((record) => record.place === 'admission')
        return {
          calls,
          facts,
          digests,
          records,
          values,
          rows: metrics.rows,
          repoRows: metrics.repoRows,
          appends,
          batches: batches - before,
          admission: admission && { started: admission.started, finished: admission.finished },
        }
      } finally {
        store.listWorkBuilds = listWorkBuilds
        store.listOpenBuilds = listOpenBuilds
        store.getReducerValue = read
        store.getBuild = getBuild
        now += 60_000
      }
    }
    return {
      tick,
      settled: settledSlugs,
      parked: parkedSlugs,
      handback,
      launches,
      wake: async () => {
        await store.append('blocked', {
          actor: humanActor('budget'),
          type: 'escalation.answered',
          payload: { id: 'esc_blocked', answer: 'retry', resolution: 'retry' },
        })
        await readBuildFacts(store, 'blocked')
        await readBuildDigests(store, repo)
      },
      complete: async (slug: string) => {
        await store.append(slug, {
          actor: DISPATCHER,
          type: 'build.completed',
          payload: { outcome: 'merged' },
        })
        await readBuildFacts(store, slug)
        await readBuildDigests(store, repo)
      },
      handbacks: () => readRepositoryFacts(store, repo),
    }
  }

  const measured: Record<string, unknown> = {}
  for (const bounded of [true, false]) {
    for (const [length, settled, parked] of [
      [100, 20, 10],
      [100_000, 200, 1000],
    ] as const) {
      const w = await world(length, settled, parked)
      // Settle the first ticks' own writes (deferral, observations, the
      // pass state and the hand-back's settlement attempt).
      await w.tick(bounded)
      await w.tick(bounded)
      await w.tick(bounded)
      const idle = await w.tick(bounded)
      // No pass-wide listing in these stages, and one bounded query each.
      for (const key of Object.keys(idle.calls))
        expect(key).not.toMatch(
          /:(listBuilds|getRepoBuildDigests|listBuildsForRepo|listOpenBuilds)$/,
        )
      if (bounded) {
        expect(idle.calls).toEqual({
          'settlement:listWorkBuilds:execution': 1,
          'waits:listWorkBuilds:ticketWait': 1,
          'admission:listWorkBuilds:node': 1,
        })
        // Zero build event rows read; `waitsCheckedAt` advances once per 60 s
        // interval while an open ticket wait exists (at most 1 append and
        // constant incremental fold of that 1 repo row across fleet sizes).
        expect(idle.rows).toBe(0)
        expect(idle.repoRows).toBeLessThanOrEqual(2)
        expect(idle.appends).toBeLessThanOrEqual(1)
      } else {
        expect(idle.calls).toEqual({
          'settlement:listWorkBuilds:execution': 1,
          'admission:listWorkBuilds:ticketWait': 1,
          'admission:listWorkBuilds:dueBy': 1,
          'admission:listWorkBuilds:node': 1,
        })
        // No event row, no write.
        expect({ rows: idle.rows, repoRows: idle.repoRows, appends: idle.appends }).toEqual({
          rows: 0,
          repoRows: 0,
          appends: 0,
        })
      }
      // A settled build is never read; the open execution once, in settlement.
      for (const slug of w.settled)
        for (const key of Object.keys(idle.facts)) expect(key).not.toEndWith(`:${slug}`)
      expect(idle.facts['settlement:exec-open']).toBe(1)
      // Only the indexed expired lease is visited; an unwoken blocked build is parked.
      for (const slug of ['busy-a', 'busy-b', 'exec-open'])
        expect(idle.facts[`admission:${slug}`]).toBeUndefined()
      expect(idle.facts['admission:blocked']).toBeUndefined()
      expect(idle.facts['admission:expired']).toBe(1)
      for (const slug of w.parked) {
        expect(idle.digests).not.toContain(slug)
        for (const key of Object.keys(idle.facts)) expect(key).not.toEndWith(`:${slug}`)
      }
      // One batched dependency read for the open wait.
      expect(idle.batches).toBe(1)
      measured[`${bounded}:${length}:${settled}`] = {
        calls: idle.calls,
        facts: idle.facts,
        digests: idle.digests,
        records: idle.records,
        values: idle.values,
      }
      expect(idle.digests).not.toContain('busy-a') // no hand-back, no named duty
      await w.wake()
      const awake = await w.tick(bounded)
      expect(w.launches).toContain('blocked')
      expect(awake.digests).toContain('blocked')
      for (const slug of w.parked) {
        expect(awake.digests).not.toContain(slug)
        for (const key of Object.keys(awake.facts)) expect(key).not.toEndWith(`:${slug}`)
      }
      await w.handback('busy-a')
      const handed = await w.tick(bounded)
      expect(handed.digests).toContain('busy-a')
      expect((await w.handbacks()).value.handbacks['build:busy-a']).toBeDefined()
      await w.complete('busy-a')
      await w.handback('missing')
      await w.tick(bounded)
      expect((await w.handbacks()).value.handbacks).toEqual({})
    }
    // The same reads whatever the history length and the settled fleet.
    const runs = Object.entries(measured)
      .filter(([key]) => key.startsWith(`${bounded}:`))
      .map(([, value]) => value)
    for (const run of runs) expect(run).toEqual(runs[0])
  }

  console.log('bounded dispatch stages read budget', {
    worlds: ['100 events, 20 settled, 10 parked', '100,000 events, 200 settled, 1000 parked'],
    tick: measured['true:100:20'],
  })
}

export async function idleAndMidPassWakeReadBudget(): Promise<void> {
  const { MemoryBuildStore } = await import('../store/memory')
  const { RepoViewStore } = await import('../processes/repo-view')
  const { withDispatcherRun } = await import('../store/caller-attribution')
  const repo = '/repos/bounded-idle-midpass'
  const sha = 'a'.repeat(40)
  const config = parseConfig('capacity = 10\n[tickets]\nsource = "file"\nreadyState = "Ready"\n')
  const ticketOf = (id: string, state: string): Ticket => ({
    revision: 'fixture',
    ref: { source: 'fake', id, title: id },
    title: id,
    body: 'body',
    state,
    resolved: false,
    labels: ['autobuild'],
  })

  const idleBudget: Record<
    number,
    {
      rows: number
      repoRows: number
      appends: number
      wakeHead: number
      highWater: number
      getBuild: number
      depStates: number
    }
  > = {}
  for (const fleetSize of [10, 1000]) {
    let t = Date.parse('2026-12-01T00:00:00.000Z')
    const clk = () => new Date(t)
    const s = new MemoryBuildStore({ clock: clk })
    await s.ensureRepo(repo)
    const tix = new FakeTicketSource([])
    tix.add(ticketOf('T-WAIT-BLOCKER', 'In Progress'))
    let depStatesCalls = 0
    const origDepStates = tix.dependencyStates.bind(tix)
    tix.dependencyStates = async (ids) => {
      depStatesCalls++
      return origDepStates(ids)
    }
    const parkedWaits = fleetSize === 10 ? 5 : 50
    for (let i = 0; i < fleetSize; i++) {
      const slug = `idle-build-${i}`
      const tk = { source: 'fake', id: `T-${slug}`, title: slug }
      tix.add(ticketOf(tk.id, i < parkedWaits ? 'In Progress' : 'Done'))
      await s.createBuild({
        slug,
        repo,
        ticket: tk,
        branch: `ab/${slug}`,
        created: {
          actor: DISPATCHER,
          type: 'build.created',
          payload: { ticket: tk, repo, baseBranch: 'main' },
        },
      })
      if (i < parkedWaits) {
        await s.append(slug, {
          actor: { kind: 'agent', role: 'plan', session: `s-${i}` },
          type: 'wait.requested',
          payload: {
            id: `w-${i}`,
            phase: 'plan',
            round: 1,
            tickets: ['T-WAIT-BLOCKER'],
            reason: 'waiting on blocker',
          },
        })
        await s.append(slug, {
          actor: KERNEL,
          type: 'escalation.raised',
          payload: {
            id: `esc-w-${i}`,
            phase: 'plan',
            source: 'agent',
            question: 'Waiting on T-WAIT-BLOCKER',
          },
        })
        await s.append(slug, {
          actor: DISPATCHER,
          type: 'wait.entered',
          payload: {
            id: `w-${i}`,
            escalation: `esc-w-${i}`,
            tickets: [{ source: 'fake', id: 'T-WAIT-BLOCKER' }],
            reason: 'waiting on blocker',
            question: 'Waiting on T-WAIT-BLOCKER',
          },
        })
      } else if (i % 2 === 0) {
        await s.append(slug, {
          actor: DISPATCHER,
          type: 'build.completed',
          payload: { outcome: 'merged' },
        })
      } else {
        await s.append(slug, { actor: KERNEL, type: 'build.aborted', payload: {} })
      }
    }
    const ws = new FakeWorkspaceProvider({
      root: '/ws',
      mode: 'logical',
      base: { source: 'remote', sha },
    })
    const fg = new FakeForge()
    fg.seedBranch('main', sha)
    await s.appendRepo(repo, {
      actor: { kind: 'ingester', source: 'github-webhook' },
      type: 'forge.webhook-received',
      payload: { forge: 'github', event: 'push', deliveryId: 'verified' },
    })
    await readRepositoryFacts(s, repo)
    await readBuildDigests(s, repo)
    const runIdleTick = async () => {
      const view = new RepoViewStore(s, { repo })
      const d = new Dispatcher({
        store: view,
        tickets: tix,
        workspaces: ws,
        forge: fg,
        config,
        repo,
        exec: async () => ({ stdout: `${sha}\trefs/heads/main\n`, stderr: '', exitCode: 0 }),
        launchRunner: async () => 'scheduled' as const,
        ids: sequentialIds(),
        clock: clk,
      })
      const depBefore = depStatesCalls
      const metrics = await measureStoreReads(s, () =>
        withDispatcherRun('idle-budget', async () => {
          await d.tick({ acceptNewWork: false, deadlineAt: t + 250_000 })
        }),
      )
      t += 1_000
      return { metrics, depStates: depStatesCalls - depBefore }
    }
    // Settle initial full pass + pass-state (including initial open-wait scan).
    await runIdleTick()
    await runIdleTick()
    const { metrics: m, depStates } = await runIdleTick()
    const appends = [...STORE_WRITES].reduce((sum, name) => sum + (m.calls[name] ?? 0), 0)
    idleBudget[fleetSize] = {
      rows: m.rows,
      repoRows: m.repoRows,
      appends,
      wakeHead: m.calls.getRepoWakeHead ?? 0,
      highWater: m.calls.getRepoHighWater ?? 0,
      getBuild: m.calls.getBuild ?? 0,
      depStates,
    }
    // Only the single pass-start `getRepoWakeHead`; zero mid-pass wake or
    // high-water reads, zero per-waiter `getBuild` or `dependencyStates` reads
    // inside the 60 s cadence, zero writes, zero event rows.
    expect(idleBudget[fleetSize]).toEqual({
      rows: 0,
      repoRows: 0,
      appends: 0,
      wakeHead: 1,
      highWater: 0,
      getBuild: 0,
      depStates: 0,
    })
  }
  expect(idleBudget[1000]).toEqual(idleBudget[10])

  // Mid-pass wake polling read budget: unchanged head, build-only wake, and mixed repo+build wake.
  {
    let t = Date.parse('2026-12-01T00:00:00.000Z')
    const clk = () => new Date(t)
    const s = new MemoryBuildStore({ clock: clk })
    await s.ensureRepo(repo)
    const tix = new FakeTicketSource([])
    const fg = new FakeForge()
    fg.seedBranch('main', sha)
    const ws: import('../ports/types').WorkspaceProvider = {
      name: 'remote-test',
      recovery: {
        fence: async () => ({ outcome: 'confirmed' }),
        reap: async () => {
          throw new Error('release deferred')
        },
      },
      async provision() {
        throw new Error('not used')
      },
      async release() {},
    }
    for (const slug of ['m-a', 'm-b', 'm-c']) {
      const tk = { source: 'fake', id: `T-${slug}`, title: slug }
      tix.add(ticketOf(tk.id, 'In Progress'))
      await s.createBuild({
        slug,
        repo,
        ticket: tk,
        branch: `ab/${slug}`,
        created: {
          actor: DISPATCHER,
          type: 'build.created',
          payload: { ticket: tk, repo, baseBranch: 'main' },
        },
      })
      await s.append(slug, {
        actor: DISPATCHER,
        type: 'workspace.provisioned',
        payload: {
          provider: 'remote-test',
          ref: `${slug}-g0`,
          path: '/remote/ws',
          branch: `ab/${slug}`,
          base: { source: 'existing', sha },
        },
      })
      await s.append(slug, { actor: KERNEL, type: 'build.aborted', payload: {} })
    }
    const runPass = async (onVisit?: (slug: string) => Promise<void>) => {
      const view = new RepoViewStore(s, { repo })
      const d = new Dispatcher({
        store: view,
        tickets: tix,
        workspaces: ws,
        forge: fg,
        config,
        repo,
        exec: async () => ({ stdout: `${sha}\trefs/heads/main\n`, stderr: '', exitCode: 0 }),
        launchRunner: async () => 'scheduled' as const,
        ids: sequentialIds(),
        clock: clk,
      })
      if (onVisit) {
        const visit = Reflect.get(d, 'janitorVisit') as (...args: unknown[]) => Promise<unknown>
        Reflect.set(
          d,
          'janitorVisit',
          async (entry: { record: { slug: string } }, ...rest: unknown[]) => {
            await onVisit(entry.record.slug)
            return visit.call(d, entry, ...rest)
          },
        )
      }
      let repoFactsReads = 0
      const origGetReducer = s.getReducerValue.bind(s)
      s.getReducerValue = async (...args: Parameters<typeof origGetReducer>) => {
        if (args[0].kind === 'repo' && args[1].reducer === 'repositoryReadFacts') repoFactsReads++
        return origGetReducer(...args)
      }
      try {
        const metrics = await measureStoreReads(s, () =>
          withDispatcherRun('mid-pass-budget', async () => {
            await d.tick({ acceptNewWork: false, deadlineAt: t + 250_000 })
          }),
        )
        t += 1_000
        return { metrics, repoFactsReads }
      } finally {
        s.getReducerValue = origGetReducer
      }
    }
    // Settle initial full pass so all three aborted builds are backed off and quiet.
    await runPass()
    await runPass()

    const wakeBuild = async (slug: string) => {
      await s.append(slug, {
        actor: DISPATCHER,
        type: 'target.moved',
        payload: { branch: 'main', sha },
      })
      await readBuildFacts(s, slug)
      await readBuildDigests(s, repo)
    }

    // 1. Unchanged mid-pass wake head: 1 wake head at pass start + 1 per started item, 0 highWater, 0 rows.
    await wakeBuild('m-a')
    const unchanged = await runPass()
    expect(unchanged.metrics.calls.getRepoWakeHead).toBe(3)
    expect(unchanged.metrics.calls.getRepoHighWater ?? 0).toBe(0)
    expect(unchanged.metrics.rows).toBe(0)

    // 2. Build-only mid-pass wake: 1 getRepoHighWater (unchanged), 0 extra repositoryReadFacts refresh, 0 rows.
    await wakeBuild('m-a')
    let fired = false
    const buildOnly = await runPass(async () => {
      if (fired) return
      fired = true
      await s.append('m-b', {
        actor: DISPATCHER,
        type: 'target.moved',
        payload: { branch: 'main', sha },
      })
    })
    expect(buildOnly.metrics.calls.getRepoHighWater).toBe(1)
    // No extra mid-pass refreshJournal beyond a normal pass (view.refresh + pass-state write).
    expect(buildOnly.repoFactsReads).toBe(unchanged.repoFactsReads)
    // Only the 1 incremental event on m-b (folded into digest + facts = at most 2 rows), never full-log replay.
    expect(buildOnly.metrics.rows).toBeLessThanOrEqual(2)

    // 3. Mixed repo + build wake in same interval: incremental repositoryReadFacts refresh, 0 full-journal replay.
    await wakeBuild('m-a')
    let mixedFired = false
    const mixed = await runPass(async () => {
      if (mixedFired) return
      mixedFired = true
      await s.appendRepo(repo, {
        actor: humanActor('operator'),
        type: 'dispatcher.pause-set',
        payload: { enabled: false },
      })
      await s.append('m-c', {
        actor: DISPATCHER,
        type: 'target.moved',
        payload: { branch: 'main', sha },
      })
    })
    expect(mixed.metrics.calls.getRepoHighWater).toBe(1)
    expect(mixed.repoFactsReads).toBe(unchanged.repoFactsReads + 1)
    expect(mixed.metrics.rows).toBeLessThanOrEqual(2)
    expect(mixed.metrics.repoRows).toBeLessThanOrEqual(2)
  }
}

/** A provision continuation that reaches its launch for a build at the
 * no-progress limit applies the guard instead of starting a runner. Each
 * continuation is a recurring invocation (every re-provision, every remote
 * dispatch), so it must read no seeded history and the same reduced values,
 * artifacts and tail rows at 100 and 100,000 events, both in the whole tick
 * and in the guarded launch window after `workspace.provisioned`. */
export async function provisionContinuationGuardReadBudget(opts: {
  store: import('../store/memory').MemoryBuildStore
  /** Seeds a fresh build whose next tick kicks a remote provision
   * continuation with `tail`, and returns its slug. Called before filler. */
  seed: (tail: 'launch' | 'dispatch', length: number) => Promise<string>
  /** A fresh dispatcher per measured invocation: no per-process cache. */
  dispatcher: () => Dispatcher
  advance: () => void
  launches: () => number
}) {
  const { store } = opts
  const configKind = 'build-runner-effective-config'
  type Counts = { reduced: Record<string, number>; configReads: number; tailRows: number }
  const results: Record<string, { tick: Counts; launchWindow: Counts }> = {}
  // Record dispatcher pass state first, so every measured build reaches the
  // janitor through the wake feed, not the repository's first full pass
  // (#1493).
  await opts.dispatcher().tick({ acceptNewWork: false })
  for (const tail of ['launch', 'dispatch'] as const) {
    for (const length of [100, 100_000]) {
      const slug = await opts.seed(tail, length)
      // Filler is a progress fact, so it precedes the no-progress streak.
      await seedBuildFiller(store, slug, length)
      for (const instance of ['empty-a', 'empty-b', 'empty-c']) {
        await store.append(slug, {
          actor: DISPATCHER,
          type: 'execution.started',
          payload: { instance, provider: 'remote-test', workspaceRef: 'sandbox-g0' },
        })
        await store.append(slug, {
          actor: DISPATCHER,
          type: 'execution.ended',
          payload: { instance, workspaceRef: 'sandbox-g0', outcome: 'completed', exitCode: 0 },
        })
      }
      // Materialize every build-scoped value the tick reads once, without a
      // tick, which would itself kick the continuation being measured. A
      // first reduction per key is canonical; the measured tick must only
      // advance saved values over its own tail.
      expect((await readBuildFacts(store, slug)).value.executionNoProgress.count).toBe(3)
      for (const reducer of ['buildDigest', 'baseBranchValue', 'publishedBranchHeadValue'])
        await store.getReducerValue({ kind: 'build', slug }, { reducer })
      // The remote provider is recovery-capable, so it owns the workspace.
      await readDispatchBudget(store, slug, true)
      const boundary = buildEventRows(store, slug).at(-1)!.seq
      const rows = { historicalRows: 0, tailRows: 0 }
      const counts = (): Counts => ({ reduced: {}, configReads: 0, tailRows: 0 })
      const tick = counts()
      let atProvision: Counts | undefined
      const getReducerValue = store.getReducerValue.bind(store)
      store.getReducerValue = async (scope, request) => {
        if (scope.kind === 'build' && scope.slug === slug)
          tick.reduced[request.reducer] = (tick.reduced[request.reducer] ?? 0) + 1
        return getReducerValue(scope, request)
      }
      const getArtifact = store.getArtifact.bind(store)
      store.getArtifact = async (...args) => {
        if (args[0] === slug && args[1] === configKind) tick.configReads++
        return getArtifact(...args)
      }
      const append = store.append.bind(store)
      store.append = (async (...args: Parameters<typeof append>) => {
        const result = await append(...args)
        if (args[0] === slug && args[1].type === 'workspace.provisioned')
          atProvision = { ...structuredClone(tick), tailRows: rows.tailRows }
        return result
      }) as typeof store.append
      const restoreRows = instrumentBuildRows(store, slug, () => boundary, rows)
      const launchesBefore = opts.launches()
      try {
        opts.advance()
        const dispatcher = opts.dispatcher()
        await dispatcher.tick({ acceptNewWork: false })
        await dispatcher.drainProvisioning()
      } finally {
        restoreRows()
        Reflect.deleteProperty(store, 'getReducerValue')
        Reflect.deleteProperty(store, 'getArtifact')
        Reflect.deleteProperty(store, 'append')
      }
      tick.tailRows = rows.tailRows
      const appended = buildEventRows(store, slug).at(-1)!.seq - boundary
      expect(rows.historicalRows).toBe(0)
      expect(atProvision).toBeDefined()
      const launchWindow: Counts = {
        reduced: Object.fromEntries(
          Object.entries(tick.reduced).map(([reducer, n]) => [
            reducer,
            n - (atProvision!.reduced[reducer] ?? 0),
          ]),
        ),
        configReads: tick.configReads - atProvision!.configReads,
        tailRows: tick.tailRows - atProvision!.tailRows,
      }
      const events = buildEventRows(store, slug).filter((event) => event.seq > boundary)
      expect(
        events.filter(
          (event) =>
            event.type === 'escalation.raised' &&
            event.payload.policyCause === 'execution-no-progress',
        ),
      ).toHaveLength(1)
      expect(opts.launches()).toBe(launchesBefore)
      // The guarded launch window reads the reduced build facts twice on
      // either tail: the continuation's own queued check, and the guard's
      // read after its refresh. The dispatch tail's completion boundaries
      // already add three on main: the mixed-version check, the discard
      // check, and the pre-launch re-read. The guard's decision reads the
      // pinned config once (the fixture carries no verify pin).
      expect(launchWindow.reduced.buildReadFacts).toBe(tail === 'launch' ? 2 : 5)
      expect(launchWindow.configReads).toBe(1)
      // Tail rows are only rows this invocation appended (each read at most
      // once per reduced read that advances over it).
      expect(launchWindow.tailRows).toBeLessThanOrEqual(appended * tick.reduced.buildReadFacts!)
      results[`${tail}:${length}`] = { tick, launchWindow }
    }
    expect(results[`${tail}:100`]).toEqual(results[`${tail}:100000`]!)
  }
  console.log('provision continuation guard read budget', {
    histories: [100, 100_000],
    launch: results['launch:100000'],
    dispatch: results['dispatch:100000'],
    historicalRows: 0,
  })
}

/** A teardown-abandoned provisioning marker is adopted by the next
 * invocation, and a bounded invocation without budget for the provision
 * defers it. Both recur (every invocation), so each must read no seeded
 * history and the same reduced values at 100 and 100,000 events. The budget
 * gate is clock arithmetic: a deferring tick writes nothing for the build, and
 * repeated deferrals cost the same each time. */
export async function teardownAdoptionReadBudget(opts: {
  store: import('../store/memory').MemoryBuildStore
  /** Seeds a fresh build whose next tick kicks a remote provision
   * continuation, and returns its slug. Called before filler. */
  seed: (length: number) => Promise<string>
  /** A fresh dispatcher per measured invocation: no per-process cache. */
  dispatcher: () => Dispatcher
  advance: () => void
  now: () => number
  /** The provider's provisioning estimate. */
  estimateMs: number
  /** The latest provision request the provider received. */
  lastProvision: () => { adoptAbandoned?: boolean; generation?: number } | undefined
}) {
  const { store } = opts
  type Measured = { reduced: Record<string, number>; appended: number }
  const results: Record<number, { deferred: Measured[]; adopted: Measured }> = {}
  // As in the provision continuation budget, record pass state first (#1493).
  await opts.dispatcher().tick({ acceptNewWork: false })
  for (const length of [100, 100_000]) {
    const slug = await opts.seed(length)
    await seedBuildFiller(store, slug, length)
    const generation = (await readBuildFacts(store, slug)).value.workspaceGenerations
    await store.append(slug, {
      actor: DISPATCHER,
      type: 'workspace.provision-started',
      payload: { provider: 'remote-test', branch: `ab/${slug}`, generation },
    })
    await store.append(slug, {
      actor: DISPATCHER,
      type: 'dispatch.failed',
      payload: {
        stage: 'workspace',
        attempt: 1,
        error: 'provisioning abandoned at dispatcher teardown',
        abandoned: 'teardown',
      },
    })
    const short = () => opts.now() + opts.estimateMs - 1
    // An unmeasured deferring tick writes no provisioning fact, only its own
    // observations; then materialize every build-scoped value once, without a
    // kicking tick, which would itself start the continuation being measured.
    // A second deferring tick visits the build the first one's writes woke, so
    // the measured ticks start from a settled wake watermark (#1493).
    await opts.dispatcher().tick({ acceptNewWork: false, deadlineAt: short() })
    await opts.dispatcher().tick({ acceptNewWork: false, deadlineAt: short() })
    expect((await readBuildFacts(store, slug)).value.provisionMarker).toMatchObject({
      abandoned: 'teardown',
      generation,
    })
    for (const reducer of ['buildDigest', 'baseBranchValue', 'publishedBranchHeadValue'])
      await store.getReducerValue({ kind: 'build', slug }, { reducer })
    await readDispatchBudget(store, slug, true)
    const measure = async (deadlineAt?: () => number): Promise<Measured> => {
      const boundary = buildEventRows(store, slug).at(-1)!.seq
      const rows = { historicalRows: 0, tailRows: 0 }
      const reduced: Record<string, number> = {}
      const getReducerValue = store.getReducerValue.bind(store)
      store.getReducerValue = async (scope, request) => {
        if (scope.kind === 'build' && scope.slug === slug)
          reduced[request.reducer] = (reduced[request.reducer] ?? 0) + 1
        return getReducerValue(scope, request)
      }
      const restoreRows = instrumentBuildRows(store, slug, () => boundary, rows)
      try {
        opts.advance()
        const dispatcher = opts.dispatcher()
        await dispatcher.tick({
          acceptNewWork: false,
          ...(deadlineAt === undefined ? {} : { deadlineAt: deadlineAt() }),
        })
        await dispatcher.drainProvisioning()
      } finally {
        restoreRows()
        Reflect.deleteProperty(store, 'getReducerValue')
      }
      expect(rows.historicalRows).toBe(0)
      return { reduced, appended: buildEventRows(store, slug).at(-1)!.seq - boundary }
    }
    const deferred = [await measure(short), await measure(short)]
    expect(deferred.map((tick) => tick.appended)).toEqual([0, 0])
    expect(deferred[1]).toEqual(deferred[0]!)
    const adopted = await measure()
    expect(opts.lastProvision()).toMatchObject({ adoptAbandoned: true })
    const types = buildEventRows(store, slug).map((event) => event.type)
    expect(types).not.toContain('infrastructure.failed')
    expect(types.at(-1)).toBe('workspace.provisioned')
    results[length] = { deferred, adopted }
  }
  expect(results[100]).toEqual(results[100_000]!)
  console.log('teardown adoption read budget', {
    histories: [100, 100_000],
    deferred: results[100_000]!.deferred[0],
    adopted: results[100_000]!.adopted,
    historicalRows: 0,
  })
}

/** In-memory history seeding for preparation budgets; never used as a recurring read. */
export async function seedPreparationHistory(
  store: BuildStore,
  repo: string,
  facts: number,
  /** Record the pending attempt's creation identity, keyed when `creationKey` is set. */
  creation?: { slug: string; creationKey?: string },
) {
  await store.ensureRepo(repo)
  for (let i = 0; i < facts / 2; i++) {
    const ticket = { source: 'fake', id: `old-${i}` }
    const attempt = `historical-${i}`
    await store.appendRepo(repo, {
      actor: DISPATCHER,
      type: 'ticket-preparation.intended',
      payload: { attempt, ticket, readyState: 'Ready', claimedState: 'Doing' },
    })
    await store.appendRepo(repo, {
      actor: DISPATCHER,
      type: 'ticket-preparation.resolved',
      payload: { attempt, ticket, outcome: 'handed-back' },
    })
  }
  await store.appendRepo(repo, {
    actor: DISPATCHER,
    type: 'ticket-preparation.intended',
    payload: {
      attempt: 'pending',
      ticket: { source: 'fake', id: 'pending' },
      readyState: 'Ready',
      claimedState: 'Doing',
    },
  })
  if (creation)
    await store.appendRepo(repo, {
      actor: DISPATCHER,
      type: 'ticket-preparation.creation-selected',
      payload: { attempt: 'pending', ticket: { source: 'fake', id: 'pending' }, ...creation },
    })
  await store.appendRepo(repo, {
    actor: DISPATCHER,
    type: 'ticket-preparation.recovery-failed',
    payload: {
      attempt: 'pending',
      ticket: { source: 'fake', id: 'pending' },
      error: 'unknown claim outcome',
      retryAt: '2099-01-01T00:00:00.000Z',
    },
  })
}

/** Meter the memory adapter's private ticket-asset storage: `outerScans`
 * counts iterations of the all-tickets map (any listing that walks other
 * tickets or repositories), and `revisionRowsVisited` counts revision rows
 * read from per-name history arrays (a head read is one; a history walk is
 * every row). Install after seeding: arrays created later are not metered. */
export function memoryTicketAssetReadCounter(store: import('../store/memory').MemoryBuildStore) {
  const tickets = Reflect.get(store, 'ticketAssets') as Map<string, Map<string, unknown[]>>
  let outerScans = 0
  let revisionRowsVisited = 0
  for (const key of ['values', 'entries', 'keys', 'forEach', Symbol.iterator] as const) {
    const original = (tickets[key] as (...args: unknown[]) => unknown).bind(tickets)
    Object.defineProperty(tickets, key, {
      configurable: true,
      value: (...args: unknown[]) => {
        outerScans++
        return original(...args)
      },
    })
  }
  for (const names of Map.prototype.values.call(tickets) as IterableIterator<
    Map<string, unknown[]>
  >)
    for (const [name, rows] of [...names])
      names.set(
        name,
        new Proxy(rows, {
          get(target, key, receiver) {
            if (typeof key === 'string' && /^\d+$/.test(key)) revisionRowsVisited++
            return Reflect.get(target, key, receiver)
          },
        }),
      )
  return {
    get outerScans() {
      return outerScans
    },
    get revisionRowsVisited() {
      return revisionRowsVisited
    },
  }
}

/** Count the memory adapter's private reducer-storage event slices, in addition
 * to public history reads. This deliberately observes storage, not a selector. */
export function memoryRepositoryReadCounter(
  store: import('../store/memory').MemoryBuildStore,
  repo: string,
) {
  const repositories = Reflect.get(store, 'repos') as Map<string, { events: unknown[] }>
  const events = repositories.get(repo)?.events
  if (!events) throw new Error(`missing read-budget repository ${repo}`)
  const slice = events.slice.bind(events)
  let rows = 0
  Object.defineProperty(events, 'slice', {
    configurable: true,
    value: (start?: number, end?: number) => {
      const selected = slice(start, end)
      rows += selected.length
      return selected
    },
  })
  let buildRows = 0
  const buildRowsBySlug = new Map<string, number>()
  let reducedCalls = 0
  let buildFactsCalls = 0
  const builds = Reflect.get(store, 'builds') as Map<string, { events: unknown[] }>
  for (const [slug, build] of builds) {
    const original = build.events.slice.bind(build.events)
    Object.defineProperty(build.events, 'slice', {
      configurable: true,
      value: (start?: number, end?: number) => {
        const selected = original(start, end)
        buildRows += selected.length
        if (selected.length)
          buildRowsBySlug.set(slug, (buildRowsBySlug.get(slug) ?? 0) + selected.length)
        return selected
      },
    })
  }
  let seedCalls = 0
  const reducedCallsBySlug = new Map<string, number>()
  const pageCallsBySlug = new Map<string, number>()
  const bump = (map: Map<string, number>, key: string) => map.set(key, (map.get(key) ?? 0) + 1)
  // Per-build digests served inside the repository's batch digest read are
  // the listing's cost, not a point read of that build.
  let inDigestBatch = 0
  const getRepoBuildDigests = store.getRepoBuildDigests.bind(store)
  store.getRepoBuildDigests = async (r) => {
    inDigestBatch++
    try {
      return await getRepoBuildDigests(r)
    } finally {
      inDigestBatch--
    }
  }
  const getReducerValue = store.getReducerValue.bind(store)
  store.getReducerValue = async (scope, request) => {
    reducedCalls++
    if (scope.kind === 'build' && request.reducer === 'buildReadFacts') buildFactsCalls++
    if (scope.kind === 'build' && request.reducer === 'buildStreamSeed') seedCalls++
    if (scope.kind === 'build' && inDigestBatch === 0) bump(reducedCallsBySlug, scope.slug)
    return getReducerValue(scope, request)
  }
  const getBuildEventPage = store.getBuildEventPage.bind(store)
  store.getBuildEventPage = async (build, since, opts) => {
    bump(pageCallsBySlug, build)
    return getBuildEventPage(build, since, opts)
  }
  const getEvents = store.getEvents.bind(store)
  store.getEvents = async (build, since, opts) => {
    bump(pageCallsBySlug, build)
    return getEvents(build, since, opts)
  }
  return {
    get rows() {
      return rows
    },
    get buildRowsBySlug() {
      return new Map(buildRowsBySlug)
    },
    get buildRows() {
      return buildRows
    },
    get reducedCalls() {
      return reducedCalls
    },
    get buildFactsCalls() {
      return buildFactsCalls
    },
    /** Build-scope `buildStreamSeed` reduced reads. */
    get seedCalls() {
      return seedCalls
    },
    /** Build-scope reduced reads per slug, outside the repository digest batch. */
    get reducedCallsBySlug() {
      return new Map(reducedCallsBySlug)
    },
    /** Event reads (`getBuildEventPage`, `getEvents`) per slug. */
    get pageCallsBySlug() {
      return new Map(pageCallsBySlug)
    },
    reset() {
      rows = 0
      buildRows = 0
      buildRowsBySlug.clear()
      reducedCalls = 0
      buildFactsCalls = 0
      seedCalls = 0
      reducedCallsBySlug.clear()
      pageCallsBySlug.clear()
    },
  }
}

/** Polling history proof uses private reducer slices, including on fresh consumers. */
export async function nodePollingReadBudget(opts: {
  store: import('../store/memory').MemoryBuildStore
  slug: string
  tick: () => Promise<unknown>
  advance: (ms: number) => void
  /** Seed every 10th event as a recorded child's issue links: 10 children at
   * 100 events and 10,000 at 100,000, over a bounded issue set. */
  issueLinkChildren?: boolean
  /** Proves the node still waits for a runner slot after each measured tick,
   * so the every-tick admission stage is measured on its waiting path. Its
   * own reads are excluded from the measurement. */
  slotWaiting?: () => Promise<boolean>
  /** Proves an admitted node keeps holding its slot after each measured tick
   * with no further admission: `admissions()` counts its `slot.admitted`
   * facts, `held()` reports `nodeHoldsSlot`. Their own reads are excluded. */
  slotHeld?: { admissions(): Promise<number>; held(): Promise<boolean> }
  /** An optimization node with one in-flight attempt build (#1069): proves
   * its active-hours activity pass. Each change is appended on the attempt
   * build; `pad` appends unrelated events there. */
  activity?: {
    build: string
    start(): Promise<void>
    end(): Promise<void>
    /** A whole start and end pair. */
    between(): Promise<void>
    pad(count: number): Promise<void>
  }
}) {
  const { store, slug } = opts
  const checkpoint = (await readBuildFacts(store, slug)).value.state.nodePolling!
  let seeded = 0
  let baseline: number[] | undefined
  for (const length of [100, 100_000]) {
    for (; seeded < length; seeded++)
      if (opts.issueLinkChildren && seeded % 10 === 0)
        await store.append(slug, {
          actor: DISPATCHER,
          type: 'node.issue-links-recorded',
          payload: {
            build: `child-${seeded}`,
            issueLinks: [
              {
                issue: (seeded % 50) + 1,
                intent: seeded % 7 ? 'closes' : 'refs',
                ...(seeded % 11 === 0 ? { downgraded: true as const } : {}),
              },
            ],
          },
        })
      else
        await store.append(slug, {
          actor: DISPATCHER,
          type: 'node.poll-checked',
          payload: {
            activityKey: checkpoint.activityKey,
            unchangedSince: checkpoint.unchangedSince,
            nodeIdleAfterSeconds: checkpoint.nodeIdleAfterSeconds,
            nodeIdlePollSeconds: checkpoint.nodeIdlePollSeconds,
          },
        })
    await store.append(slug, {
      actor: humanActor('budget'),
      type: 'build.hold-requested',
      payload: { reason: 'budget' },
    })
    // Settle until the wake watermark covers the warm-up's own writes (#1493).
    await settlePassState(store, (await store.getBuild(slug))!.repo, opts.tick)
    const events = Reflect.get(store, 'builds').get(slug)
      .events as import('../events/catalog').AbEvent[]
    const boundary = events.at(-1)!.seq
    const slice = events.slice.bind(events)
    let history = 0
    let rows = 0
    events.slice = (start, end) => {
      const selected = slice(start, end)
      rows += selected.length
      history += selected.filter((event) => event.seq <= boundary).length
      return selected
    }
    const costs: number[] = []
    const admitted = opts.slotHeld ? await opts.slotHeld.admissions() : 0
    let calls = 0
    const getReduced = store.getReducerValue.bind(store)
    store.getReducerValue = async (...args) => {
      calls++
      return getReduced(...args)
    }
    try {
      // Active, threshold, non-due idle and due idle, each with a fresh dispatcher.
      for (const elapsed of [10_000, 600_000, 10_000, 120_000]) {
        opts.advance(elapsed)
        rows = calls = 0
        await opts.tick()
        expect(history).toBe(0)
        expect(rows).toBeLessThanOrEqual(8)
        if (elapsed === 10_000) expect(rows).toBe(0)
        costs.push(rows, calls)
        if (opts.slotWaiting) expect(await opts.slotWaiting()).toBe(true)
        if (opts.slotHeld) {
          expect(await opts.slotHeld.held()).toBe(true)
          expect(await opts.slotHeld.admissions()).toBe(admitted)
        }
        history = 0
      }
    } finally {
      Reflect.deleteProperty(events, 'slice')
      store.getReducerValue = getReduced
    }
    // A status-style read serves the saved reduced value without history.
    history = 0
    events.slice = (start, end) => {
      const selected = slice(start, end)
      history += selected.filter((event) => event.seq <= boundary).length
      return selected
    }
    try {
      const status = (await readBuildFacts(store, slug)).value.state
      if (opts.issueLinkChildren) expect(status.nodeIssueLinks?.builds).toHaveLength(length / 10)
      expect(history).toBe(0)
    } finally {
      Reflect.deleteProperty(events, 'slice')
    }
    if (opts.activity) costs.push(...(await activityBudget(store, slug, opts, opts.activity)))
    if (baseline) expect(costs).toEqual(baseline)
    baseline = costs
  }
}

/** The active-hours activity pass on an optimization node (#1069): an idle
 * tick writes nothing and reads nothing extra; a tick after new attempt
 * execution facts writes one batch and one acknowledgment and reads the
 * attempt's `executionIntervals` value once, with zero history rows on
 * either log, also after a long unrelated gap and with more unacknowledged
 * facts than any window would hold. Every tick is a fresh dispatcher. */
async function activityBudget(
  store: import('../store/memory').MemoryBuildStore,
  slug: string,
  opts: { tick: () => Promise<unknown>; advance: (ms: number) => void },
  activity: NonNullable<Parameters<typeof nodePollingReadBudget>[0]['activity']>,
): Promise<number[]> {
  const { readExecutionIntervals } = await import('./../store/reduced-reads')
  type Logged = import('../events/catalog').AbEvent
  const builds = Reflect.get(store, 'builds') as Map<string, { events: Logged[] }>
  const nodeEvents = builds.get(slug)!.events
  const attemptEvents = builds.get(activity.build)!.events
  const count = (events: Logged[], type: string) =>
    events.filter((event) => event.type === type).length
  // The value is computed once per key; every later read advances it. One
  // warm tick brings the attempt's own values to its log's end.
  await readExecutionIntervals(store, activity.build)
  opts.advance(10_000)
  await opts.tick()
  // Each reduced value of the attempt reads each row at most once over the
  // whole proof; raw event reads of the attempt are never made.
  const readBy = new Map<string, Set<number>>()
  const measure = async (change: () => Promise<void>) => {
    const nodeBoundary = nodeEvents.at(-1)!.seq
    await change()
    const batches = count(nodeEvents, 'optimization.activity-recorded')
    const acks = count(attemptEvents, 'execution.accounted')
    let history = 0
    let reader: string | undefined
    const nodeSlice = nodeEvents.slice.bind(nodeEvents)
    nodeEvents.slice = (start, end) => {
      const selected = nodeSlice(start, end)
      history += selected.filter((event) => event.seq <= nodeBoundary).length
      return selected
    }
    const attemptSlice = attemptEvents.slice.bind(attemptEvents)
    attemptEvents.slice = (start, end) => {
      const selected = attemptSlice(start, end)
      if (reader === undefined) history += selected.length
      else {
        const seen = readBy.get(reader) ?? new Set<number>()
        readBy.set(reader, seen)
        for (const event of selected) {
          if (seen.has(event.seq)) history++
          seen.add(event.seq)
        }
      }
      return selected
    }
    let intervalReads = 0
    const getReduced = store.getReducerValue.bind(store)
    // Serialized while measured, so each slice is attributed to its value.
    let chain: Promise<unknown> = Promise.resolve()
    store.getReducerValue = (scope, request) => {
      if (request.reducer === 'executionIntervals') intervalReads++
      const read = chain.then(async () => {
        reader =
          scope.kind === 'build' && scope.slug === activity.build
            ? `${request.reducer}:${JSON.stringify(request.args ?? {})}`
            : undefined
        try {
          return await getReduced(scope, request)
        } finally {
          reader = undefined
        }
      })
      chain = read.catch(() => {})
      return read
    }
    try {
      opts.advance(10_000)
      await opts.tick()
    } finally {
      Reflect.deleteProperty(nodeEvents, 'slice')
      Reflect.deleteProperty(attemptEvents, 'slice')
      store.getReducerValue = getReduced
    }
    expect(history).toBe(0)
    return {
      batches: count(nodeEvents, 'optimization.activity-recorded') - batches,
      acks: count(attemptEvents, 'execution.accounted') - acks,
      intervalReads,
    }
  }
  const idle = { batches: 0, acks: 0, intervalReads: 0 }
  const recorded = { batches: 1, acks: 1, intervalReads: 1 }
  const vector: number[] = []
  const expectCost = async (change: () => Promise<void>, cost: typeof idle) => {
    const measured = await measure(change)
    expect(measured).toEqual(cost)
    vector.push(measured.batches, measured.acks, measured.intervalReads)
  }
  const nothing = async () => {}
  await expectCost(nothing, idle)
  await expectCost(activity.start, recorded)
  await expectCost(nothing, idle)
  await expectCost(activity.end, recorded)
  await expectCost(activity.between, recorded)
  await expectCost(nothing, idle)
  // A long unrelated gap between execution facts: still one value read.
  await expectCost(async () => {
    await activity.pad(100_000)
    await activity.between()
  }, recorded)
  await expectCost(nothing, idle)
  // More unacknowledged facts than any window would hold: one read, one
  // node event, and the value then holds no facts.
  await expectCost(async () => {
    for (let pair = 0; pair < 75; pair++) await activity.between()
  }, recorded)
  expect((await readExecutionIntervals(store, activity.build)).value.facts).toEqual([])
  await expectCost(nothing, idle)
  return vector
}

/** Node child discovery (AUT-1129) reads only the digest batch plus facts for
 * builds whose digest names the node. Fresh dispatchers (one per hosted
 * invocation) observing an open node spend the same store reads at 10 and at
 * 1,000 unrelated builds, never read an unrelated build outside the digest
 * batch, and read zero event rows on an unchanged tick. */
export async function nodeChildDiscoveryReadBudget(opts: {
  store: import('../store/memory').MemoryBuildStore
  repo: string
  /** One tick on a fresh dispatcher. */
  tick: () => Promise<unknown>
  advance: (ms: number) => void
  /** Exhaustive ticket listings so far: proves observation actually ran. */
  observed: () => number
}) {
  const { store, repo } = opts
  const ticket = { source: 'fake', id: 'UNRELATED' }
  const created = (target?: string, kind?: 'node') => ({
    actor: DISPATCHER,
    type: 'build.created' as const,
    payload: {
      ticket,
      repo,
      baseBranch: 'main',
      ...(kind ? { kind } : {}),
      ...(target ? { target: { ticket, build: target } } : {}),
    },
  })
  const terminal = async (slug: string, target?: string, kind?: 'node') => {
    await store.createBuild({ slug, repo, ticket, created: created(target, kind) })
    await store.append(slug, {
      actor: DISPATCHER,
      type: 'build.completed',
      payload: { outcome: 'merged' },
    })
  }
  // Half the unrelated builds target a different, finished node: the filter
  // is per node, not "has any target".
  await terminal('unrelated-node', undefined, 'node')
  const unrelated = new Set(['unrelated-node'])
  const methods = [
    'getReducerValue',
    'getEvents',
    'getBuild',
    'getArtifact',
    'getLatestArtifactMeta',
    'listArtifacts',
    'getRepoBuildDigests',
    // A roster listing reads every build; a write must not add one.
    'listBuilds',
  ] as const
  let baseline: Record<string, number> | undefined
  // The first round is a warm-up: after it, every observation records the
  // same node write, so the 10- and 1,000-build rounds compare steady state.
  for (const [round, count] of [10, 10, 1000].entries()) {
    while (unrelated.size <= count) {
      const slug = `unrelated-${unrelated.size}`
      await terminal(slug, unrelated.size % 2 ? 'unrelated-node' : undefined)
      unrelated.add(slug)
    }
    // Saved reduced values for the new builds settle once.
    await opts.tick()
    const calls: Record<string, number> = {}
    let strays = 0
    const originals = new Map<string, unknown>()
    for (const method of methods) {
      const original = Reflect.get(store, method) as (...args: unknown[]) => Promise<unknown>
      originals.set(method, original)
      Reflect.set(store, method, (...args: unknown[]) => {
        const [first, second] = args as [unknown, { reducer?: string } | undefined]
        // The per-key reads behind the digest batch are the listing every
        // tick already pays; they are not per-build discovery reads.
        if (method !== 'getReducerValue' || second?.reducer !== 'buildDigest') {
          calls[method] = (calls[method] ?? 0) + 1
          const slug =
            typeof first === 'string'
              ? first
              : first && typeof first === 'object' && 'slug' in first
                ? first.slug
                : undefined
          if (typeof slug === 'string' && unrelated.has(slug)) strays++
        }
        return original.apply(store, args)
      })
    }
    const logs = [
      ...(
        Reflect.get(store, 'builds') as Map<
          string,
          { events: import('../events/catalog').AbEvent[] }
        >
      ).values(),
    ]
    let rows = 0
    for (const { events } of logs) {
      const slice = events.slice.bind(events)
      events.slice = (start, end) => {
        const selected = slice(start, end)
        rows += selected.length
        return selected
      }
    }
    try {
      const listings = opts.observed()
      // Past the integration poll window, so the node observes its children.
      opts.advance(301_000)
      await opts.tick()
      expect(opts.observed()).toBeGreaterThan(listings)
      expect(strays).toBe(0)
      const costs = { ...calls }
      // Nothing changes: a fresh process reads no event rows.
      opts.advance(10_000)
      await opts.tick()
      rows = 0
      opts.advance(10_000)
      await opts.tick()
      expect(rows).toBe(0)
      expect(strays).toBe(0)
      if (baseline) expect(costs).toEqual(baseline)
      if (round > 0) baseline = costs
    } finally {
      for (const { events } of logs) Reflect.deleteProperty(events, 'slice')
      for (const method of methods) Reflect.deleteProperty(store, method)
      for (const [method, original] of originals)
        if (Reflect.get(store, method) !== original) Reflect.set(store, method, original)
    }
  }
}

/** A kernel Git outage is one durable repository condition. Fresh
 * dispatchers (one per hosted invocation) read it from the saved repository
 * value: while nothing changes each tick spends at most one failed Git spawn
 * and reads zero event rows, at 100 and at 100,000 events. */
export async function kernelGitOutageReadBudget(opts: {
  store: import('../store/memory').MemoryBuildStore
  repo: string
  slug: string
  /** One tick on a fresh dispatcher whose kernel Git cannot execute. */
  tick: () => Promise<unknown>
  advance: (ms: number) => void
  /** Kernel Git spawns attempted so far. */
  spawns: () => number
}) {
  const { store, repo, slug } = opts
  const unavailable = async () =>
    (await store.getRepoEvents(repo)).filter(
      (event) => event.type === 'dispatcher.kernel-git-unavailable',
    ).length
  let seeded = 0
  let baseline: number[] | undefined
  for (const length of [100, 100_000]) {
    await padRepoAndBuild(store, repo, slug, seeded, length)
    seeded = length
    // Warm up: the outage tick, then one fresh read that catches up its own
    // append and records the wake watermark past it, then one that catches up
    // that record (#1493). Nothing changes after that.
    for (let n = 0; n < 3; n++) {
      opts.advance(120_000)
      await opts.tick()
    }
    const counter = memoryRepositoryReadCounter(store, repo)
    const costs: number[] = []
    for (let n = 0; n < 3; n++) {
      opts.advance(120_000)
      counter.reset()
      const before = opts.spawns()
      await opts.tick()
      expect(counter.rows).toBe(0)
      expect(counter.buildRows).toBe(0)
      expect(opts.spawns() - before).toBeLessThanOrEqual(1)
      costs.push(counter.rows, counter.buildRows, counter.reducedCalls, opts.spawns() - before)
    }
    expect(await unavailable()).toBe(1)
    if (baseline) expect(costs).toEqual(baseline)
    baseline = costs
  }
}

/** Expired sampled owners resolve once through exact persisted run values;
 * historical abandoned preparations never replay and a new one reports once. */
export async function stoppedOwnerWatchReadBudget() {
  const { MemoryBuildStore } = await import('../store/memory')
  const { manualClock } = await import('./fixed')
  let previousBytes: number | undefined
  const abandon = (store: BuildStore, attempt: string) =>
    store.appendRepo(repo, {
      actor: DISPATCHER,
      type: 'ticket-preparation.resolved',
      payload: {
        attempt,
        ticket: { source: 'fake', id: attempt },
        outcome: 'abandoned',
        reason: 'Ticket no longer exists; ticket unchanged.',
        claimed: false,
      },
    })
  for (const length of [100, 100_000]) {
    const clock = manualClock()
    const store = new MemoryBuildStore({ clock })
    await store.ensureRepo(repo)
    for (let i = 0; i < length; i++) {
      if (i % 1000 === 50) {
        await abandon(store, `historical-${i}`)
        continue
      }
      await store.appendRepo(repo, {
        actor: humanActor('human'),
        type: 'dispatcher.intake-set',
        payload: { enabled: true },
      })
    }
    const start = async (run: string) => {
      await store.appendRepo(repo, {
        actor: DISPATCHER,
        type: 'dispatcher.run-started',
        payload: {
          run,
          pid: 1,
          roleWarnings: [],
          effectiveConfig: { kind: 'config', rev: 0 },
        },
      })
      await store.claimRepoLease(repo, run, 3000)
    }
    const stop = async (run: string) => {
      await store.appendRepo(repo, {
        actor: DISPATCHER,
        type: 'dispatcher.run-stopped',
        payload: { run, outcome: 'normal' },
      })
      await store.releaseRepoLease(repo, run)
    }
    await start('A')
    await readRepositoryFacts(store, repo)
    await readRepositoryAttention(store, repo)
    await readDispatcherRunFacts(store, repo, 'A')
    await readDispatcherRunFacts(store, repo, 'missing')
    const counter = memoryRepositoryReadCounter(store, repo)
    let tick = 0
    let quietCalls = 0
    const output: string[] = []
    await abWatch({
      targetRepo: repo,
      env: {},
      exec,
      storeRef: '/budget',
      openStore: () => store,
      repository: true,
      json: true,
      timeout: '8',
      now: clock,
      stdout: (line) => output.push(line),
      stderr: (line) => {
        throw new Error(line)
      },
      delay: async () => {
        clock.advance(1000)
        tick++
        if (tick === 1) {
          await stop('A')
          await start('B')
        }
        if (tick === 2) {
          await stop('B')
          await start('C')
        }
        if (tick === 3) await abandon(store, 'fresh')
        if (tick === 6) {
          counter.reset()
          quietCalls = counter.reducedCalls
        }
      },
    })
    expect(
      output
        .map((line) => JSON.parse(line))
        .filter((r) => r.observation)
        .map((r) => r.observation.run),
    ).toEqual(['C'])
    expect(
      output
        .map((line) => JSON.parse(line))
        .filter((r) => r.event?.type === 'ticket-preparation.resolved')
        .map((r) => r.event.payload.attempt),
    ).toEqual(['fresh'])
    expect(counter.rows).toBe(0)
    expect(counter.reducedCalls - quietCalls).toBeLessThan(20)
    await readDispatcherRunFacts(store, repo, 'missing')
    counter.reset()
    // Fresh reads, including a missing run, never reconstruct journal history.
    const values = await Promise.all(
      ['A', 'B', 'missing'].map((run) => readDispatcherRunFacts(store, repo, run)),
    )
    const bytes = Buffer.byteLength(JSON.stringify(values.map((value) => value.value)))
    expect(counter.rows).toBe(0)
    expect(counter.reducedCalls).toBe(4)
    if (previousBytes !== undefined) expect(bytes).toBeLessThan(previousBytes + 100)
    previousBytes = bytes
  }
}

/**
 * A no-slug CLI watch follows build announcements (AUT-1221). At 100 and
 * 100,000 journal events and pre-existing build events: attachment and quiet
 * passes read no event rows, a build announced mid-watch costs its own rows
 * and the appended journal rows, and resuming a cursor taken before an
 * announced build costs that gap — never the pre-existing build's log, which
 * is neither replayed nor reconstructed client-side.
 */
export async function cliWatchDiscoveryReadBudget() {
  const { MemoryBuildStore } = await import('../store/memory')
  const { manualClock } = await import('./fixed')
  type Cost = { rows: number; buildRows: number; reducedCalls: number; own?: number }
  const costs: Record<string, Cost>[] = []
  for (const length of [100, 100_000]) {
    const clock = manualClock()
    const store = new MemoryBuildStore({ clock })
    await store.ensureRepo(repo)
    await seedRepoFiller(store, repo, length, {
      actor: humanActor('human'),
      type: 'dispatcher.intake-set',
      payload: { enabled: true },
    })
    await store.createBuild({ slug: 'old', repo })
    await store.append('old', {
      actor: KERNEL,
      type: 'runner.attached',
      payload: { instance: 'i1', host: 'h1', resumedFromSeq: 0 },
    })
    await seedBuildFiller(store, 'old', length, {
      actor: KERNEL,
      type: 'build.paused',
      payload: {},
    })
    let attempts = 0
    const announce = async (build: string) => {
      const attempt = `attempt-${++attempts}`
      const ticket = { source: 'fake', id: attempt }
      await store.appendRepo(repo, {
        actor: DISPATCHER,
        type: 'ticket-preparation.creation-selected',
        payload: { attempt, ticket, slug: build },
      })
      await store.createBuild({ slug: build, repo })
      await store.append(build, {
        actor: KERNEL,
        type: 'runner.attached',
        payload: { instance: 'i1', host: 'h1', resumedFromSeq: 0 },
      })
      for (const id of ['esc_1', 'esc_2'])
        await store.append(build, {
          actor: KERNEL,
          type: 'escalation.raised',
          payload: { id, phase: 'implement', round: 1, source: 'agent', question: id },
        })
      await store.appendRepo(repo, {
        actor: DISPATCHER,
        type: 'ticket-preparation.resolved',
        payload: { attempt, ticket, outcome: 'owned' },
      })
    }
    // Served values exist before the watch, as on any running repository.
    await readRepositoryFacts(store, repo)
    await readRepositoryAttention(store, repo)
    await readBuildDigests(store, repo)
    await readBuildStreamSeed(store, 'old')
    const fromStart: string[] = []
    const getEvents = store.getEvents.bind(store)
    store.getEvents = async (build, sinceSeq, opts) => {
      if (build === 'old' && (sinceSeq ?? 0) === 0) fromStart.push(build)
      return getEvents(build, sinceSeq, opts)
    }
    let counter = memoryRepositoryReadCounter(store, repo)
    const cost = (announced?: string): Cost => ({
      rows: counter.rows,
      buildRows: counter.buildRows,
      reducedCalls: counter.reducedCalls,
      ...(announced !== undefined ? { own: counter.buildRowsBySlug.get(announced) ?? 0 } : {}),
    })
    const sample: Record<string, Cost> = {}
    const output: string[] = []
    let tick = 0
    const watch = (opts: { since?: string; timeout: string; signal?: AbortSignal }) =>
      abWatch({
        targetRepo: repo,
        env: {},
        exec,
        storeRef: '/budget',
        openStore: () => store,
        json: true,
        now: clock,
        stdout: (line) => output.push(line),
        stderr: (line) => {
          throw new Error(line)
        },
        delay: async () => {
          clock.advance(1000)
          tick++
          if (tick === 1) sample.attach = cost()
          if (tick === 2) sample.quiet = cost()
          if (tick === 3) {
            await announce('late')
            // The adapter counter wraps only builds that exist when it is made.
            counter = memoryRepositoryReadCounter(store, repo)
          }
          if (tick === 4) sample.announced = cost('late')
          if (tick === 5) sample.settled = cost()
          counter.reset()
        },
        ...opts,
      })
    await watch({ timeout: '6' })
    const records = output.map((line) => JSON.parse(line) as { id?: string; cursor: string })
    expect(records.filter((r) => r.id !== undefined).map((r) => r.id)).toEqual([
      'build:late:2',
      'build:late:3',
    ])
    const cursor = records.at(-1)!.cursor

    // While no watch runs, another build is announced after the cursor.
    await announce('gap')
    counter = memoryRepositoryReadCounter(store, repo)
    output.length = 0
    await watch({ since: cursor, timeout: '1', signal: AbortSignal.abort() })
    sample.resume = cost('gap')
    expect(
      output
        .map((line) => JSON.parse(line) as { id?: string })
        .filter((r) => r.id !== undefined)
        .map((r) => r.id),
    ).toEqual(['build:gap:2', 'build:gap:3'])

    // Attachment and quiet passes read no event rows at all.
    for (const key of ['attach', 'quiet', 'settled']) {
      expect(sample[key]!.rows).toBe(0)
      expect(sample[key]!.buildRows).toBe(0)
    }
    // The new builds' rows are their own few events; journal rows the gap.
    expect(sample.announced!.own).toBeGreaterThan(0)
    expect(sample.announced!.own).toBeLessThanOrEqual(3 * 3)
    expect(sample.announced!.rows).toBeLessThanOrEqual(2 * 4)
    expect(sample.resume!.own).toBeGreaterThan(0)
    expect(sample.resume!.own).toBeLessThanOrEqual(3 * 3)
    expect(sample.resume!.rows).toBeLessThanOrEqual(2 * 4)
    // The pre-existing build's log is never read from the start.
    expect(fromStart).toEqual([])
    costs.push(sample)
  }
  // History-independent: every pass costs the same at both lengths.
  expect(costs[1]).toEqual(costs[0]!)
}

/**
 * A re-armed `ab watch --since` over many settled builds (#1288). At 100 and
 * 100,000 journal and build events, 40 builds are tracked, then 38 finish
 * while no watch runs. Re-arming delivers each finished build's completion
 * exactly once and drops it from the cursor; afterwards a retired build costs
 * no read of any kind, and an idle active build costs one event read per
 * pass with no `buildStreamSeed` read — locally per tick, and remotely per
 * wait window, where a retired build never opens a held read and the seed
 * count does not grow with the number of windows.
 */
export async function cliWatchSettledRetirementReadBudget() {
  const { MemoryBuildStore } = await import('../store/memory')
  const { manualClock } = await import('./fixed')
  const builds = Array.from({ length: 40 }, (_, i) => `b${String(i).padStart(2, '0')}`)
  const settled = builds.slice(0, 38)
  const [active, finishing] = builds.slice(38) as [string, string]
  const complete = (store: InstanceType<typeof MemoryBuildStore>, build: string) =>
    store.append(build, {
      actor: DISPATCHER,
      type: 'build.completed',
      payload: { outcome: 'merged' },
    })
  type Cost = { rows: number; buildRows: number; seedCalls: number; reducedCalls: number }
  const costs: Record<string, Cost>[] = []
  for (const length of [100, 100_000]) {
    const clock = manualClock()
    const store = new MemoryBuildStore({ clock })
    await store.ensureRepo(repo)
    await seedRepoFiller(store, repo, length)
    for (const build of builds) {
      await store.createBuild({ slug: build, repo })
      await store.append(build, {
        actor: KERNEL,
        type: 'runner.attached',
        payload: { instance: 'i1', host: 'h1', resumedFromSeq: 0 },
      })
    }
    await seedBuildFiller(store, settled[0]!, length)
    // Served values exist before the watch, as on any running repository.
    await readRepositoryFacts(store, repo)
    await readRepositoryAttention(store, repo)
    await readBuildDigests(store, repo)
    for (const build of builds) await readBuildStreamSeed(store, build)
    const output: string[] = []
    const watch = (opts: {
      store?: BuildStore
      storeRef?: string
      since?: string
      timeout?: string
      signal?: AbortSignal
      delay?: () => Promise<void>
    }) =>
      abWatch({
        targetRepo: repo,
        env: {},
        exec,
        storeRef: opts.storeRef ?? '/budget',
        openStore: () => opts.store ?? store,
        json: true,
        events: ['build.completed'],
        now: clock,
        stdout: (line) => output.push(line),
        stderr: (line) => {
          throw new Error(line)
        },
        delay: opts.delay ?? (async () => clock.advance(1000)),
        ...(opts.since !== undefined ? { since: opts.since } : {}),
        ...(opts.timeout !== undefined ? { timeout: opts.timeout } : {}),
        ...(opts.signal !== undefined ? { signal: opts.signal } : {}),
      })
    const lastCursor = () => (JSON.parse(output.at(-1)!) as { cursor: string }).cursor
    const delivered = () =>
      output
        .map((line) => JSON.parse(line) as { id?: string })
        .flatMap((record) => (record.id === undefined ? [] : [record.id]))
    const tracked = (cursor: string, storeRef = '/budget') =>
      Object.keys(decodeCursor(cursor, { store: storeRef, repo }).streams).toSorted()

    await watch({ signal: AbortSignal.abort() })
    const armed = lastCursor()
    expect(tracked(armed)).toEqual(['#repo', ...builds].toSorted())
    for (const build of settled) await complete(store, build)

    // ── Local re-arm: one sequential pass per tick ──
    const counter = memoryRepositoryReadCounter(store, repo)
    const sample: Record<string, Cost> = {}
    const retiredCosts: { pages: number; reduced: number }[] = []
    const cost = (): Cost => ({
      rows: counter.rows,
      buildRows: counter.buildRows,
      seedCalls: counter.seedCalls,
      reducedCalls: counter.reducedCalls,
    })
    const retiredReads = (retired: readonly string[]) => ({
      pages: retired.reduce((n, b) => n + (counter.pageCallsBySlug.get(b) ?? 0), 0),
      reduced: retired.reduce((n, b) => n + (counter.reducedCallsBySlug.get(b) ?? 0), 0),
    })
    let tick = 0
    output.length = 0
    await watch({
      since: armed,
      timeout: '6',
      delay: async () => {
        clock.advance(1000)
        tick++
        if (tick === 1) sample.attach = cost()
        if (tick >= 2)
          retiredCosts.push(retiredReads(tick >= 5 ? [...settled, finishing] : settled))
        if (tick === 2) sample.quiet = cost()
        if (tick === 3) {
          sample.quiet2 = cost()
          await complete(store, finishing)
        }
        if (tick === 4) sample.finishing = cost()
        if (tick === 5) sample.settled = cost()
        counter.reset()
      },
    })
    const ids = delivered()
    expect(ids.toSorted()).toEqual(
      [...settled, finishing].map((b) => `build:${b}:${b === settled[0] ? length + 1 : 2}`).sort(),
    )
    expect(new Set(ids).size).toBe(ids.length)
    const localFinal = lastCursor()
    expect(tracked(localFinal)).toEqual(['#repo', active])
    for (const key of ['quiet', 'quiet2', 'settled']) {
      expect(sample[key]!.rows).toBe(0)
      expect(sample[key]!.buildRows).toBe(0)
      expect(sample[key]!.seedCalls).toBe(0)
    }
    // The finishing build costs its one new row: read by its poll, and
    // folded once by the digest its retirement check advances.
    expect(sample.finishing!.buildRows).toBe(2)
    expect(sample.finishing!.seedCalls).toBe(0)
    for (const retired of retiredCosts) expect(retired).toEqual({ pages: 0, reduced: 0 })

    // ── Remote re-arm: concurrent held reads per stream ──
    // The memory adapter holds on wall time; drop the hold so the injected
    // delay drives every window on the manual clock, recording held reads.
    const remoteRef = 'https://budget.example.test'
    const remote = async (timeout: string) => {
      const held = new Map<string, number>()
      const holding = new Proxy(store, {
        get(target, key) {
          const value = Reflect.get(target, key, target)
          if (typeof value !== 'function') return value
          if (!['getBuildEventPage', 'getEvents', 'getRepoEvents'].includes(key as string))
            return value.bind(target)
          return (build: string, since?: number, opts?: { waitSeconds?: number }) => {
            if ((opts?.waitSeconds ?? 0) > 0) held.set(build, (held.get(build) ?? 0) + 1)
            return value.call(target, build, since, { ...opts, waitSeconds: 0 })
          }
        },
      })
      counter.reset()
      output.length = 0
      await watch({
        store: holding,
        storeRef: remoteRef,
        since: encodeCursorFor(armed, remoteRef),
        timeout,
      })
      expect(tracked(lastCursor(), remoteRef)).toEqual(['#repo', active])
      return {
        held,
        seedCalls: counter.seedCalls,
        pages: counter.pageCallsBySlug,
        delivered: delivered().length,
      }
    }
    const short = await remote('8')
    const long = await remote('40')
    // The local run finished the last build too: 39 settled builds re-arm.
    for (const run of [short, long]) {
      expect(run.delivered).toBe(settled.length + 1)
      for (const build of [...settled, finishing]) {
        expect(run.pages.get(build)).toBe(1)
        expect(run.held.get(build)).toBeUndefined()
      }
    }
    expect(long.held.get(active)!).toBeGreaterThan(short.held.get(active)!)
    // Attach-time seed reads only: more windows add none.
    expect(long.seedCalls).toBe(short.seedCalls)
    costs.push(sample)
  }
  // History-independent: every pass costs the same at both lengths.
  expect(costs[1]).toEqual(costs[0]!)
}

/** Re-issue a cursor's positions for another store reference. */
function encodeCursorFor(cursor: string, storeRef: string): string {
  const payload = JSON.parse(Buffer.from(cursor.slice(3), 'base64url').toString('utf8'))
  return `v1.${Buffer.from(JSON.stringify({ ...payload, store: storeRef }), 'utf8').toString('base64url')}`
}

/** Fresh operator backends must not turn canonical build history into ticket requests. */
export async function operatorTicketAssociationBudget() {
  const { MemoryBuildStore } = await import('../store/memory')
  const { getOperatorTicket, mutateOperatorTicket } = await import('../operator/tickets')
  const legacy = 'ticket-12345678-1234-1234-1234-123456789abc'
  const missing = 'ticket-87654321-4321-4321-4321-cba987654321'
  const config = parseConfig('[tickets]\nsource="hosted"\nteamKey="AUT"\nreadyState="Todo"')
  const putFile = (
    store: InstanceType<typeof MemoryBuildStore>,
    r: string,
    id: string,
    name: string,
  ) =>
    store.putTicketAsset(r, id, {
      kind: 'design',
      name,
      layout: 'file',
      entries: [{ type: 'file', path: name, content: new TextEncoder().encode(name) }],
    })
  for (const [size, withLegacy, history, unrelated] of [1, 200].flatMap((size) =>
    [false, true].flatMap((withLegacy) =>
      [1, 100].flatMap((history) =>
        [0, 100].map((unrelated) => [size, withLegacy, history, unrelated] as const),
      ),
    ),
  )) {
    {
      let tick = 0
      const store = new MemoryBuildStore({ clock: () => new Date(++tick * 1000) })
      await store.ensureRepo(repo)
      // The ticket's own asset history: a live name and a tombstoned one.
      let live: import('../store/ticket-assets').TicketAssetMeta | undefined
      for (let i = 0; i < history; i++) {
        live = await putFile(store, repo, 'AUT-1', 'live')
        await putFile(store, repo, 'AUT-1', 'gone')
      }
      await store.removeTicketAsset(repo, 'AUT-1', 'design', 'gone')
      // Unrelated assets: other tickets here, and other repositories.
      for (let i = 0; i < unrelated; i++)
        for (const [r, id] of [
          [repo, `AUT-${i + 2}`],
          [`${repo}-other-${i}`, 'AUT-1'],
        ] as const)
          for (let revision = 0; revision < 3; revision++) await putFile(store, r, id, 'other')
      for (let i = 0; i < size; i++)
        await store.createBuild({
          slug: `canonical-${i}`,
          repo,
          ticket: { source: 'hosted', id: i === 0 ? 'ticket-1' : `OLD-${i}` },
        })
      if (withLegacy) {
        for (const [slug, id] of [
          ['missing', missing],
          ['missing-again', missing],
          ['alias-old', legacy],
          ['alias-middle', legacy],
          ['alias-new', legacy],
        ])
          await store.createBuild({
            slug: slug!,
            repo,
            ticket: { source: 'hosted', id: id! },
          })
        await store.append('alias-old', {
          actor: DISPATCHER,
          type: 'build.completed',
          payload: { outcome: 'merged' },
        })
      }
      // Count actual public event reads, including reads made by reduced-value recovery.
      let eventReads = 0
      const checked = new Proxy(store, {
        get(target, key) {
          const value = Reflect.get(target, key, target)
          if (key === 'getEvents' || key === 'getRepoEvents')
            return (...args: unknown[]) => {
              eventReads++
              return value.apply(target, args)
            }
          return typeof value === 'function' ? value.bind(target) : value
        },
      })
      for (const operation of ['get', 'update', 'move'] as const) {
        // A new source and backend per call rules out cross-request caching.
        const source = new FakeTicketSource([
          {
            ref: { source: 'hosted', id: 'AUT-1' },
            revision: 'fixture',
            title: 'Undispatched',
            body: '',
            state: 'Triage',
            labels: [],
            resolved: false,
            blockedBy: [],
          },
        ])
        Object.defineProperty(source, 'name', { value: 'hosted' })
        const get = source.get.bind(source)
        const calls: string[] = []
        source.get = async (id) => {
          calls.push(id)
          return get(id === legacy ? 'AUT-1' : id)
        }
        const backend = {
          contextFor: async () => ({
            repo,
            tickets: config.tickets,
            teamKey: 'AUT',
          }),
          sourceFor: () => source,
          statesFor: () => ['Triage', 'Todo'],
        }
        const assetReads = memoryTicketAssetReadCounter(store)
        const detail =
          operation === 'get'
            ? await getOperatorTicket({
                store: checked,
                repo,
                backend,
                id: 'AUT-1',
              })
            : await mutateOperatorTicket({
                store: checked,
                repo,
                backend,
                operation:
                  operation === 'update'
                    ? {
                        kind: 'update',
                        id: 'AUT-1',
                        patch: { title: 'Updated' },
                      }
                    : { kind: 'move', id: 'AUT-1', state: 'Todo' },
              })
        expect(detail.build?.slug ?? null).toBe(withLegacy ? 'alias-new' : null)
        expect(calls.filter((id) => id !== 'AUT-1').sort()).toEqual(
          withLegacy ? [missing, legacy].sort() : [],
        )
        expect(calls.filter((id) => id === 'AUT-1')).toHaveLength(
          operation === 'get' ? 1 : operation === 'update' ? 3 : 2,
        )
        expect(eventReads).toBe(0)
        // The current-asset listing reads one head per name of this ticket,
        // whatever its history or the other tickets and repositories hold.
        expect(assetReads.outerScans).toBe(0)
        if (operation === 'get') {
          expect((detail as import('../operator/tickets').OperatorTicketView).assets).toEqual([
            {
              kind: 'design',
              name: 'live',
              revision: live!.revision,
              size: 4,
              layout: 'file',
              fileCount: 1,
            },
          ])
          expect(assetReads.revisionRowsVisited).toBe(2)
        } else expect(assetReads.revisionRowsVisited).toBe(0)
      }
    }
  }
}

/** Canonical placement stays warm across fresh consumers and long journals. */
export async function placementReadBudget(opts: {
  select?: (repo: string) => Promise<{ viewer: boolean; dispatchedBy?: string }>
  store: import('../store/memory').MemoryBuildStore
  fresh: () => Promise<{
    getDispatchPlacement(
      repo: string,
    ): Promise<import('../kernel/dispatch-placement').DispatchPlacement>
  }>
}) {
  const { readDispatchPlacement } = await import('../store/reduced-reads')
  const repo = 'https://github.com/acme/placement-budget'
  await opts.store.ensureRepo(repo)
  let seeded = 0
  for (const length of [100, 100_000]) {
    for (; seeded < length; seeded++)
      await opts.store.appendRepo(repo, {
        actor: humanActor('test'),
        type: 'dispatcher.intake-set',
        payload: { enabled: true },
      })
    await opts.store.appendRepo(repo, {
      actor: KERNEL,
      type: 'dispatcher.placement-set',
      payload: { hosted: false },
    })
    await readDispatchPlacement(opts.store, repo)
    const counter = memoryRepositoryReadCounter(opts.store, repo)
    counter.reset()
    for (let i = 0; i < 5; i++) {
      const fresh = await opts.fresh()
      expect(await fresh.getDispatchPlacement(repo)).toEqual({
        status: 'known',
        placement: { hosted: false },
      })
    }
    expect(counter.rows).toBe(0)
    expect(counter.reducedCalls).toBe(5)
    if (opts.select) {
      counter.reset()
      for (let i = 0; i < 5; i++) expect(await opts.select(repo)).toEqual({ viewer: false })
      expect(counter.rows).toBe(0)
      expect(counter.reducedCalls).toBe(5)
    }
    await opts.store.appendRepo(repo, {
      actor: KERNEL,
      type: 'dispatcher.placement-set',
      payload: { hosted: true, origin: 'https://store.test' },
    })
    counter.reset()
    if (opts.select) {
      expect(await opts.select(repo)).toEqual({ viewer: true, dispatchedBy: 'store.test' })
      expect(counter.rows).toBe(1)
      counter.reset()
    }
    expect(await (await opts.fresh()).getDispatchPlacement(repo)).toEqual({
      status: 'known',
      placement: { hosted: true, origin: 'https://store.test' },
    })
    expect(counter.rows).toBe(opts.select ? 0 : 1)
    counter.reset()
    if (opts.select) {
      expect(await opts.select(repo)).toEqual({ viewer: true, dispatchedBy: 'store.test' })
      expect(counter.rows).toBe(0)
    }
    counter.reset()
    await (await opts.fresh()).getDispatchPlacement(repo)
    expect(counter.rows).toBe(0)
  }
}

/** Hosted historical seeds: count underlying selections, including the private
 * canonical fold, rather than response lengths. Run at both exact history sizes. */
export async function hostedSeedReadBudget() {
  const { MemoryBuildStore } = await import('../store/memory')
  const { CursorTooOldError, RetiredSeedGenerationError, REPOSITORY_TAIL_WINDOW } = await import(
    '../store/event-reads'
  )
  const { REDUCERS } = await import('../kernel/reducer-registry')
  const { repositoryAttentionReducer } = await import('../kernel/repository-attention')
  const { buildStreamSeedReducer } = await import('../kernel/read-facts')
  const { deriveReducerVersion } = await import('../kernel/reducer-identity')
  const { REDUCER_REVISIONS } = await import('../kernel/reducer-revisions')
  const gapCosts: number[] = []
  for (const length of [100, 10_000]) {
    const store = new MemoryBuildStore()
    const repo = 'seed-budget',
      slug = 'seed-budget'
    await store.ensureRepo(repo)
    await store.createBuild({ slug, repo })
    for (let i = 0; i < length; i++) {
      await store.append(slug, { actor: KERNEL, type: 'build.paused', payload: {} })
      await store.appendRepo(repo, {
        actor: humanActor('budget'),
        type: 'dispatcher.intake-set',
        payload: { enabled: true },
      })
    }
    const counter = memoryRepositoryReadCounter(store, repo)
    const scopes = [
      { kind: 'build', slug },
      { kind: 'repo', repo },
    ] as const
    const requested = length - 7
    const { readReducerValue } = await import('../store/reducer-values')
    const canonicalControl = async (scope: (typeof scopes)[number], name: string) => {
      const events =
        scope.kind === 'build' ? await store.getEvents(slug) : await store.getRepoEvents(repo)
      let rows = 0
      const answer = await readReducerValue(
        scope,
        { reducer: name },
        {
          highWater: async () => length,
          read: async () => null,
          events: async (since, through) => {
            const selected = events.slice(since, through)
            rows += selected.length
            return selected
          },
          put: async () => true,
          repair: async () => true,
        },
      )
      expect(rows).toBe(length)
      return answer
    }
    for (const scope of scopes)
      await canonicalControl(
        scope,
        scope.kind === 'build' ? 'buildStreamSeed' : 'repositoryAttention',
      )
    await Promise.all(
      Array.from({ length: 8 }, () =>
        Promise.all(scopes.map((scope) => store.getStreamSeed(scope, requested))),
      ),
    )
    // One serialized durable canonical rebuild per scope, even with cold races.
    expect(counter.rows).toBe(length)
    expect(counter.buildRows).toBe(length)
    counter.reset()
    for (const scope of scopes) await store.getStreamSeed(scope, requested)
    const fresh = new RepoViewStore(store, { repo })
    for (const scope of scopes) await fresh.getStreamSeed!(scope, requested)
    expect(counter.rows + counter.buildRows).toBe(0)
    const build = await store.getBuildEventPage(slug, requested)
    const repository = await store.getRepositoryTail(repo, requested)
    expect(build.events).toHaveLength(7)
    expect(repository).toHaveLength(7)
    gapCosts.push(counter.rows + counter.buildRows)
    expect(gapCosts.at(-1)).toBe(14)
    counter.reset()
    await store.getRepositoryTail(repo, length)
    await store.getBuildEventPage(slug, length)
    expect(counter.rows + counter.buildRows).toBe(0)
    if (length > REPOSITORY_TAIL_WINDOW) {
      for (const scope of scopes)
        await expect(
          store.getStreamSeed(scope, length - REPOSITORY_TAIL_WINDOW - 1),
        ).rejects.toBeInstanceOf(CursorTooOldError)
      await expect(store.getRepositoryTail(repo, 0)).rejects.toBeInstanceOf(CursorTooOldError)
      expect(counter.rows + counter.buildRows).toBe(0)
      for (const scope of scopes)
        expect((await store.getStreamSeed(scope, length - REPOSITORY_TAIL_WINDOW)).cursor).toBe(
          length - REPOSITORY_TAIL_WINDOW,
        )
    }
    for (const [name, scope, control] of [
      ['buildStreamSeed', scopes[0], buildStreamSeedReducer],
      ['repositoryAttention', scopes[1], repositoryAttentionReducer],
    ] as const) {
      const entry = REDUCERS[name]!.valueRead
      if ('excluded' in entry) throw new Error('missing seed entry')
      const create = entry.create
      const validate = entry.validate
      const identity = create({}).identity!
      /** The ledger with `generation` synthetic revisions of this identity. */
      const ledger = (generation: number) => ({
        ...REDUCER_REVISIONS,
        ...Object.fromEntries(
          Array.from({ length: generation }, (_, index) => [
            `${identity}/shape/seedgen${String(index + 1).padStart(3, '0')}`,
            'read budget',
          ]),
        ),
      })
      // Generation 0: the ledger-derived identity the migration leaves in
      // place reuses every saved value and reads zero event rows.
      try {
        const reducer = create({})
        entry.create = () => ({
          ...reducer,
          version: deriveReducerVersion({ identity, ledger: ledger(0) }),
        })
        expect(entry.create({}).version).toBe(reducer.version)
        counter.reset()
        await store.getStreamSeed(scope, requested)
        await new RepoViewStore(store, { repo }).getStreamSeed!(scope, requested)
        expect(counter.rows + counter.buildRows).toBe(0)
      } finally {
        entry.create = create
      }
      entry.validate = (state) => {
        if (!state || typeof state !== 'object') return false
        const { addedByNewVersion, ...prior } = state as Record<string, unknown>
        return typeof addedByNewVersion === 'number' && validate(prior)
      }
      try {
        // A new reducer requires a field absent from the old accumulator. No
        // upgrader or old implementation is supplied to historical lookup.
        for (let generation = 1; generation <= 2; generation++) {
          const reducer = create({})
          entry.create = () => ({
            ...reducer,
            version: deriveReducerVersion({ identity, ledger: ledger(generation) }),
            initial: () => ({ ...reducer.initial(), addedByNewVersion: 0 }),
            finish: (acc) => ({ ...reducer.finish(acc), addedByNewVersion: acc.addedByNewVersion }),
            advance: (acc, events) => ({
              ...reducer.advance(acc, events),
              addedByNewVersion: (acc.addedByNewVersion ?? 0) + events.length,
            }),
          })
          const baseline = await canonicalControl(scope, name)
          counter.reset()
          const seed = await store.getStreamSeed(scope, requested)
          expect(counter.rows + counter.buildRows).toBe(length)
          const events =
            scope.kind === 'build' ? await store.getEvents(slug) : await store.getRepoEvents(repo)
          expect(seed.value).toMatchObject(
            JSON.parse(JSON.stringify(control.reduce(events.slice(0, requested) as never))),
          )
          expect(seed.value).toMatchObject({ addedByNewVersion: requested })
          expect((await store.getStreamSeed(scope, length)).value).toEqual(baseline.value)
          counter.reset()
          await store.getStreamSeed(scope, requested)
          expect(counter.rows + counter.buildRows).toBe(0)
        }
        entry.create = create
        counter.reset()
        await expect(store.getStreamSeed(scope, requested)).rejects.toBeInstanceOf(
          RetiredSeedGenerationError,
        )
        expect(counter.rows + counter.buildRows).toBe(0)
        const checkpoints = Reflect.get(store, 'seedCheckpoints') as Map<
          string,
          Map<number, unknown>
        >
        for (const values of checkpoints.values()) {
          expect(values.size).toBeLessThanOrEqual(REPOSITORY_TAIL_WINDOW + 1)
          // Representative fixture checkpoints contain state, never an event prefix.
          expect(Buffer.byteLength(JSON.stringify(values.values().next().value))).toBeLessThan(
            64_000,
          )
        }
      } finally {
        entry.create = create
        entry.validate = validate
      }
    }
  }
  expect(gapCosts).toEqual([14, 14])
}

/** The backlog and rejected roles ride the dispatcher's existing ticket reads:
 * a role-aware tick issues exactly as many ticket-source requests as a
 * role-free one, at 100 and at 100,000 repository events, and an unchanged
 * read after it costs zero event rows. `open` returns the source a project
 * with `config` dispatches over and a running count of its source requests.
 *
 * Each tick is followed by the interactive dispatcher's triage sample: exactly
 * `sampleRequests` source requests (one bounded count, or none for a source
 * without counts), never a listing, zero event rows, and the same cost at
 * every log length. */
export async function ticketRoleTickBudget(
  open: (
    config: import('../config/schema').Config,
  ) => Promise<{ tickets: import('../ports/types').TicketSource; requests: () => number }>,
  sampleRequests: 0 | 1,
) {
  const { MemoryBuildStore } = await import('../store/memory')
  const sha = 'a'.repeat(40)
  const perTick = new Map<string, number[]>()
  for (const roles of [false, true]) {
    for (const length of [100, 100_000]) {
      const config = parseConfig(
        `[tickets]\nsource = "hosted"\nteamKey = "ENG"\n${
          roles ? 'backlogState = "icebox"\nrejectedState = "rejected"\n' : ''
        }[verify]\nsteps = []\n[finalize]\nsteps = []\n`,
      )
      const { tickets, requests } = await open(config)
      // Every ready ticket is blocked, so ticks claim nothing and change nothing.
      const seed = async (title: string, state: string, blocker?: string) => {
        const ticket = await tickets.create({ title, body: 'Budget' })
        if (blocker !== undefined) await tickets.addBlocker(ticket.ref.id, blocker)
        await tickets.transition(ticket.ref.id, state)
        return ticket.ref.id
      }
      const rejected = await seed('Rejected blocker', 'rejected')
      const pending = await seed('Incomplete blocker', 'triage')
      await seed('Blocked by rejected', 'ready', rejected)
      await seed('Blocked by incomplete', 'ready', pending)
      await seed('Deferred', 'icebox')

      let now = 1_800_000_000_000
      const clock = () => new Date(now)
      const store = new MemoryBuildStore({ clock })
      const repo = `https://github.com/budget/ticket-roles-${roles}-${length}`
      await store.ensureRepo(repo)
      for (let i = 0; i < length; i++)
        await store.appendRepo(repo, {
          actor: humanActor('budget'),
          type: 'dispatcher.intake-set',
          payload: { enabled: true },
        })
      // The one serialized reduction per key happens before the measured ticks.
      await readRepositoryFacts(store, repo)
      await readBuildDigests(store, repo)
      const counter = memoryRepositoryReadCounter(store, repo)
      const costs: number[] = []
      for (let tick = 0; tick < 2; tick++) {
        now += 60_000
        const forge = new FakeForge()
        forge.seedBranch('main', sha)
        // Every tick observes a forge rate-limit reading: carrying it in tick
        // telemetry is in-memory and must not move the row bound below.
        Object.assign(forge, {
          observeRequests: (observer: import('../ports/forge-failure').ForgeRequestObserver) => {
            observer({
              outcome: 'restPrimary',
              rateLimit: {
                resource: 'core',
                limit: 5000,
                remaining: 4000,
                resetAt: new Date(now + 3_600_000).toISOString(),
              },
            })
            return () => {}
          },
        })
        const dispatcher = new Dispatcher({
          store,
          tickets,
          workspaces: new FakeWorkspaceProvider({
            root: '/ticket-role-budget',
            mode: 'logical',
            base: { source: 'remote', sha },
          }),
          forge,
          config,
          repo,
          exec: async () => ({ stdout: `${sha}\trefs/heads/main\n`, stderr: '', exitCode: 0 }),
          launchRunner: async () => {
            throw new Error('no launches in the ticket role budget')
          },
          ids: sequentialIds(),
          clock,
        })
        const before = requests()
        counter.reset()
        const report = await dispatcher.tick()
        costs.push(requests() - before)
        expect(report.forgeRequests?.rateLimits?.map((limit) => limit.remaining)).toEqual([4000])
        expect(report.dispatched).toBe(0)
        expect(report.dependencyBlocked).toBe(2)
        expect(
          report.dependencyDiagnostics.some((line) => line.endsWith('which was rejected')),
        ).toBe(roles)
        expect(counter.rows).toBeLessThanOrEqual(32)
        // The interactive dispatcher's per-tick triage sample, exactly as it
        // calls it: one bounded count at most, never a listing or an event read.
        const listStates = Object.getOwnPropertyDescriptor(tickets, 'listStates')
        Object.defineProperty(tickets, 'listStates', {
          configurable: true,
          writable: true,
          value: async () => {
            throw new Error('the triage sample never lists ticket states')
          },
        })
        try {
          const sampleBefore = requests()
          counter.reset()
          const triage = await boundedStateCount(tickets, defaultTriageState(config))
          expect(requests() - sampleBefore).toBe(sampleRequests)
          expect(triage === undefined).toBe(sampleRequests === 0)
          expect(counter.rows).toBe(0)
        } finally {
          if (listStates === undefined) Reflect.deleteProperty(tickets, 'listStates')
          else Object.defineProperty(tickets, 'listStates', listStates)
        }
        // Prepare the tick's own tail, then prove an unchanged read costs zero rows.
        await readRepositoryFacts(store, repo)
        await readBuildDigests(store, repo)
        counter.reset()
        await readRepositoryFacts(store, repo)
        await readBuildDigests(store, repo)
        expect(counter.rows).toBe(0)
      }
      perTick.set(`${roles}:${length}`, costs)
      await store.close()
    }
  }
  const [baseline, ...rest] = [...perTick.values()]
  for (const costs of rest) expect(costs).toEqual(baseline!)
  return baseline!
}

/** Intake order by level (AUT-1027, #1354) is an in-memory sort of the one
 * ready listing a due scan already reads: whatever the levels of the ready
 * tickets (all normal, one urgent, high or low, or all four levels at once),
 * a quiet intake tick makes the same source calls and the same store reads, at
 * 100 and 100,000 repository events, and an unchanged follow-up read costs zero
 * rows. Returns the per-method source calls of one tick. */
export async function urgentIntakeReadBudget() {
  const { MemoryBuildStore } = await import('../store/memory')
  const sha = 'a'.repeat(40)
  const plain =
    '[tickets]\nsource = "hosted"\nteamKey = "ENG"\n[verify]\nsteps = []\n[finalize]\nsteps = []\n'
  // Profile selection is pure label matching over the listing the scan
  // already holds (SPEC §9): one selected and one conflicting ticket must
  // cost no extra source request or store row.
  const profiled = `${plain}[profiles.deep]\nlabel = "deep"\n[profiles.cheap]\nlabel = "cheap"\n`
  const methods = ['listReady', 'get', 'dependencyStates', 'listAll'] as const
  const results = new Map<string, { calls: Record<string, number>[]; rows: number[] }>()
  const profileResults = new Map<string, { calls: Record<string, number>[]; rows: number[] }>()
  // The levels of N1, N2 and U1 in each variant.
  type Levels = readonly [TicketPriority, TicketPriority, TicketPriority]
  const normal: Levels = ['normal', 'normal', 'normal']
  const variants: (readonly [string, Levels, boolean])[] = [
    ['normal', normal, false],
    ['urgent', ['normal', 'normal', 'urgent'], false],
    ['high', ['normal', 'normal', 'high'], false],
    ['low', ['normal', 'normal', 'low'], false],
    ['mixed', ['high', 'low', 'urgent'], false],
    ['normal', normal, true],
    ['urgent', ['normal', 'normal', 'urgent'], true],
  ]
  for (const [urgent, levels, profiles] of variants) {
    const config = parseConfig(profiles ? profiled : plain)
    for (const length of [100, 100_000]) {
      const source = new FakeTicketSource([], { createState: 'triage', doneState: 'done' })
      const calls: Record<string, number> = Object.fromEntries(methods.map((name) => [name, 0]))
      const tickets = new Proxy(source, {
        get(target, key) {
          const value = Reflect.get(target, key, target)
          if (typeof value !== 'function') return value
          return (...args: unknown[]) => {
            if (typeof key === 'string' && key in calls) calls[key]! += 1
            return value.apply(target, args)
          }
        },
      })
      // Every ready ticket is blocked by one unresolved ticket, so ticks claim nothing.
      const blocker = await source.create({ title: 'Unresolved blocker', body: 'Budget' })
      for (const [index, title] of ['N1', 'N2', 'U1'].entries()) {
        const ticket = await source.create({
          title,
          body: 'Budget',
          ...(levels[index] !== 'normal' ? { priority: levels[index] } : {}),
          ...(profiles
            ? { labels: index === 0 ? ['deep'] : index === 1 ? ['deep', 'cheap'] : [] }
            : {}),
        })
        await source.addBlocker(ticket.ref.id, blocker.ref.id)
        await source.transition(ticket.ref.id, 'ready')
      }

      let now = 1_800_000_000_000
      const clock = () => new Date(now)
      const store = new MemoryBuildStore({ clock })
      const repo = `https://github.com/budget/urgent-intake-${urgent}-${profiles}-${length}`
      await store.ensureRepo(repo)
      for (let i = 0; i < length; i++)
        await store.appendRepo(repo, {
          actor: humanActor('budget'),
          type: 'dispatcher.intake-set',
          payload: { enabled: true },
        })
      // The one serialized reduction per key happens before the measured ticks.
      await readRepositoryFacts(store, repo)
      await readBuildDigests(store, repo)
      const counter = memoryRepositoryReadCounter(store, repo)
      const perTick: Record<string, number>[] = []
      const rows: number[] = []
      for (let tick = 0; tick < 2; tick++) {
        now += 60_000
        const forge = new FakeForge()
        forge.seedBranch('main', sha)
        const dispatcher = new Dispatcher({
          store,
          tickets,
          workspaces: new FakeWorkspaceProvider({
            root: '/urgent-intake-budget',
            mode: 'logical',
            base: { source: 'remote', sha },
          }),
          forge,
          config,
          repo,
          exec: async () => ({ stdout: `${sha}\trefs/heads/main\n`, stderr: '', exitCode: 0 }),
          launchRunner: async () => {
            throw new Error('no launches in the urgent intake budget')
          },
          ids: sequentialIds(),
          clock,
        })
        const before = { ...calls }
        counter.reset()
        const report = await dispatcher.tick()
        perTick.push(
          Object.fromEntries(methods.map((name) => [name, calls[name]! - before[name]!])),
        )
        rows.push(counter.rows)
        expect(report.dispatched).toBe(0)
        // A conflicting ticket is withheld before dependency checks.
        expect(report.dependencyBlocked).toBe(profiles ? 2 : 3)
        expect(report.invalidTickets).toBe(profiles ? 1 : 0)
        expect(counter.rows).toBeLessThanOrEqual(32)
        // Prepare the tick's own tail, then prove an unchanged read costs zero rows.
        await readRepositoryFacts(store, repo)
        await readBuildDigests(store, repo)
        counter.reset()
        await readRepositoryFacts(store, repo)
        await readBuildDigests(store, repo)
        expect(counter.rows).toBe(0)
      }
      ;(profiles ? profileResults : results).set(`${urgent}:${length}`, {
        calls: perTick,
        rows,
      })
      await store.close()
    }
  }
  const [baseline, ...rest] = [...results.values()]
  for (const result of rest) expect(result).toEqual(baseline!)
  const [profileBaseline, ...profileRest] = [...profileResults.values()]
  for (const result of profileRest) expect(result).toEqual(profileBaseline!)
  // Profiles never add a request or a row; withholding a conflict can only save.
  profileBaseline!.calls.forEach((tick, index) => {
    for (const name of methods)
      expect(tick[name]).toBeLessThanOrEqual(baseline!.calls[index]![name]!)
    expect(profileBaseline!.rows[index]).toBeLessThanOrEqual(baseline!.rows[index]!)
  })
  return baseline!.calls[0]!
}

/** Slot admission order (SPEC §12): urgent and normal parked builds waiting
 * on a full repository cost each idle tick zero historical rows, no append and
 * no ready listing inside the scan interval, at 100 and 100,000 events. Once
 * `free` opens one slot for the normal build, its first deferral forces one
 * listing and admits it with exactly one `slot.admitted` fact; while its
 * launch keeps being refused, idle ticks retry it holding its slot, append
 * nothing, force no further listing and read no history. */
export async function slotAdmissionReadBudget(opts: {
  store: import('../store/memory').MemoryBuildStore
  /** The normal parked build; filler events extend its log. */
  slug: string
  tick: () => Promise<unknown>
  listed: () => number
  launched: () => number
  /** Advance the clock by a small fraction of the scan interval. */
  advance: () => void
  /** Advance the clock past the scan interval, so the next scan is due. */
  advanceDue: () => void
  free: () => Promise<void>
}): Promise<void> {
  const { store, slug } = opts
  const events = buildEventRows(store, slug)
  const appended = () => {
    let total = 0
    for (const build of (
      Reflect.get(store, 'builds') as Map<string, { events: unknown[] }>
    ).values())
      total += build.events.length
    for (const repo of (Reflect.get(store, 'repos') as Map<string, { events: unknown[] }>).values())
      total += repo.events.length
    return total
  }
  const admissions = () => {
    let total = 0
    for (const build of (
      Reflect.get(store, 'builds') as Map<string, { events: { type: string }[] }>
    ).values())
      total += build.events.filter((event) => event.type === 'slot.admitted').length
    return total
  }
  const idle = async (ticks: number, relaunches = false) => {
    const boundary = events.at(-1)!.seq
    const metrics = { historicalRows: 0, tailRows: 0 }
    const restore = instrumentBuildRows(store, slug, () => boundary, metrics)
    const before = { listed: opts.listed(), launched: opts.launched(), appended: appended() }
    try {
      for (let tick = 0; tick < ticks; tick++) {
        opts.advance()
        await opts.tick()
      }
    } finally {
      restore()
    }
    expect(metrics.historicalRows).toBe(0)
    expect(opts.listed() - before.listed).toBe(0)
    // An admitted build holds its slot, so its refused launch is retried
    // (here with no first-claim grace); a waiter is never launched.
    expect(opts.launched() - before.launched).toBe(relaunches ? ticks : 0)
    expect(appended() - before.appended).toBe(0)
  }
  let filler = 0
  for (const length of [100, 100_000]) {
    while (events.length < length)
      await store.append(slug, {
        actor: humanActor('budget'),
        type: 'build.auto-merge-cancelled',
        payload: {},
      })
    filler++
    // Warm the saved reduced values past the filler, and past the warm
    // tick's own acknowledgement, before measuring; the idle window that
    // follows sits inside one scan interval.
    opts.advanceDue()
    await opts.tick()
    opts.advance()
    await opts.tick()
    await idle(3)
  }
  expect(filler).toBe(2)
  await opts.free()
  opts.advance()
  const listed = opts.listed()
  const admitted = admissions()
  await opts.tick()
  // The first deferral forces one listing and admits the build after it:
  // admission is one durable `slot.admitted` fact (SPEC §12 "What holds a
  // slot"), appended once and never per idle tick.
  expect(opts.listed() - listed).toBe(1)
  expect(admissions() - admitted).toBe(1)
  // One tick advances the saved reduced values past that fact; the admitted
  // build then holds its slot and its refused launch is retried, with no
  // listing, append or history read.
  opts.advance()
  await opts.tick()
  await idle(3, true)
  expect(admissions() - admitted).toBe(1)
}

/** A leaf whose question was answered while its runner still worked keeps
 * the slot it never gave up (SPEC §12 "What holds a slot", #1348): idle ticks
 * over it, at 100 and 100,000 events, read no historical event rows, append
 * nothing (no per-tick launch record), force no ready listing, launch nothing,
 * and leave it held. */
export async function runnerRetainedSlotReadBudget(opts: {
  store: import('../store/memory').MemoryBuildStore
  /** The retained leaf; filler events extend its log. */
  slug: string
  tick: () => Promise<unknown>
  listed: () => number
  launched: () => number
  /** Advance the clock by a small fraction of the scan interval. */
  advance: () => void
  /** Advance the clock past the scan interval, so the next scan is due. */
  advanceDue: () => void
  held: () => Promise<boolean>
}): Promise<void> {
  const { store, slug } = opts
  const events = buildEventRows(store, slug)
  const appended = () => {
    let total = 0
    for (const build of (
      Reflect.get(store, 'builds') as Map<string, { events: unknown[] }>
    ).values())
      total += build.events.length
    for (const repo of (Reflect.get(store, 'repos') as Map<string, { events: unknown[] }>).values())
      total += repo.events.length
    return total
  }
  for (const length of [100, 100_000]) {
    while (events.length < length)
      await store.append(slug, {
        actor: humanActor('budget'),
        type: 'build.auto-merge-cancelled',
        payload: {},
      })
    opts.advanceDue()
    await opts.tick()
    opts.advance()
    await opts.tick()
    const boundary = events.at(-1)!.seq
    const metrics = { historicalRows: 0, tailRows: 0 }
    const restore = instrumentBuildRows(store, slug, () => boundary, metrics)
    const before = { listed: opts.listed(), launched: opts.launched(), appended: appended() }
    try {
      for (let tick = 0; tick < 3; tick++) {
        opts.advance()
        await opts.tick()
      }
    } finally {
      restore()
    }
    expect(metrics.historicalRows).toBe(0)
    expect(opts.listed() - before.listed).toBe(0)
    expect(opts.launched() - before.launched).toBe(0)
    expect(appended() - before.appended).toBe(0)
    expect(await opts.held()).toBe(true)
  }
}

/** Open-PR backpressure (SPEC §12 Intake order) counts open root PRs over the
 * capacity builds the tick already loaded and reads its engagement from the
 * advanced repository view: a quiet intake tick with backpressure engaged
 * costs no more store rows or ticket-source requests than the same tick with
 * it disabled, at 100 and 100,000 repository events, and a steady engaged
 * state appends nothing. */
export async function openPrBackpressureReadBudget() {
  const { MemoryBuildStore } = await import('../store/memory')
  const sha = 'a'.repeat(40)
  const plain =
    '[tickets]\nsource = "hosted"\nteamKey = "ENG"\n[verify]\nsteps = []\n[finalize]\nsteps = []\n'
  const methods = ['listReady', 'get', 'dependencyStates', 'listAll'] as const
  const results = new Map<string, { calls: Record<string, number>[]; rows: number[] }>()
  for (const engaged of [false, true]) {
    const config = parseConfig(engaged ? `${plain}[policy]\nmaxOpenPrs = 1\n` : plain)
    for (const length of [100, 100_000]) {
      const source = new FakeTicketSource([], { createState: 'triage', doneState: 'done' })
      const calls: Record<string, number> = Object.fromEntries(methods.map((name) => [name, 0]))
      const tickets = new Proxy(source, {
        get(target, key) {
          const value = Reflect.get(target, key, target)
          if (typeof value !== 'function') return value
          return (...args: unknown[]) => {
            if (typeof key === 'string' && key in calls) calls[key]! += 1
            return value.apply(target, args)
          }
        },
      })
      // Every ready ticket is blocked, so the disabled baseline claims nothing either.
      const blocker = await source.create({ title: 'Unresolved blocker', body: 'Budget' })
      for (const title of ['N1', 'N2']) {
        const ticket = await source.create({ title, body: 'Budget' })
        await source.addBlocker(ticket.ref.id, blocker.ref.id)
        await source.transition(ticket.ref.id, 'ready')
      }

      let now = 1_800_000_000_000
      const clock = () => new Date(now)
      const store = new MemoryBuildStore({ clock })
      const repo = `https://github.com/budget/open-pr-backpressure-${engaged}-${length}`
      await store.ensureRepo(repo)
      // One open root PR, in both variants.
      const slug = 'open-pr'
      await store.createBuild({ slug, repo, branch: `ab/${slug}` })
      await store.append(slug, {
        actor: DISPATCHER,
        type: 'build.created',
        payload: { ticket: { source: 'hosted', id: 'OPEN' }, repo, baseBranch: 'main' },
      })
      await store.append(slug, { actor: DISPATCHER, type: 'build.paused', payload: {} })
      await store.append(slug, {
        actor: KERNEL,
        type: 'finalize.completed',
        payload: { pr: { number: 1, url: 'https://github.com/budget/pr/1', headSha: sha } },
      })
      for (let i = 0; i < length - (engaged ? 1 : 0); i++)
        await store.appendRepo(repo, {
          actor: humanActor('budget'),
          type: 'dispatcher.intake-set',
          payload: { enabled: true },
        })
      if (engaged)
        await store.appendRepo(repo, {
          actor: DISPATCHER,
          type: 'dispatcher.open-pr-backpressure-engaged',
          payload: { openPrs: 1, maxOpenPrs: 1, resumeOpenPrs: 0, excludeHeld: false },
        })
      // The one serialized reduction per key happens before the measured ticks.
      await readRepositoryFacts(store, repo)
      await readBuildDigests(store, repo)
      const counter = memoryRepositoryReadCounter(store, repo)
      const perTick: Record<string, number>[] = []
      const rows: number[] = []
      for (let tick = 0; tick < 3; tick++) {
        now += 60_000
        const forge = new FakeForge()
        forge.seedBranch('main', sha)
        const dispatcher = new Dispatcher({
          store,
          tickets,
          workspaces: new FakeWorkspaceProvider({
            root: '/open-pr-backpressure-budget',
            mode: 'logical',
            base: { source: 'remote', sha },
          }),
          forge,
          config,
          repo,
          exec: async () => ({ stdout: `${sha}\trefs/heads/main\n`, stderr: '', exitCode: 0 }),
          launchRunner: async () => {
            throw new Error('no launches in the open-PR backpressure budget')
          },
          ids: sequentialIds(),
          clock,
        })
        const before = { ...calls }
        const appended = (await store.getRepoEvents(repo)).length
        counter.reset()
        const report = await dispatcher.tick()
        expect(report.dispatched).toBe(0)
        // The warm-up tick makes the once-per-key reductions the open PR's
        // forge work needs (forge health); later ticks are measured.
        if (tick > 0) {
          perTick.push(
            Object.fromEntries(methods.map((name) => [name, calls[name]! - before[name]!])),
          )
          rows.push(counter.rows)
          expect(counter.rows).toBeLessThanOrEqual(32)
        }
        // A steady state records no backpressure transition.
        expect(
          (await store.getRepoEvents(repo, appended)).filter((event) =>
            event.type.startsWith('dispatcher.open-pr-backpressure-'),
          ),
        ).toEqual([])
        await readRepositoryFacts(store, repo)
        await readBuildDigests(store, repo)
        counter.reset()
        await readRepositoryFacts(store, repo)
        await readBuildDigests(store, repo)
        expect(counter.rows).toBe(0)
      }
      results.set(`${engaged}:${length}`, { calls: perTick, rows })
      await store.close()
    }
  }
  const disabled = results.get('false:100')!
  expect(results.get('false:100000')).toEqual(disabled)
  const engaged = results.get('true:100')!
  expect(results.get('true:100000')).toEqual(engaged)
  // Paused intake skips the dependency preflight, so it can only save.
  engaged.calls.forEach((tick, index) => {
    for (const name of methods)
      expect(tick[name]).toBeLessThanOrEqual(disabled.calls[index]![name]!)
    expect(engaged.rows[index]).toBeLessThanOrEqual(disabled.rows[index]!)
  })
  return { disabled, engaged }
}

/** Native identity maintenance (SPEC §15.7) adds one forge identity read per
 * armed, eligible poll and nothing else: a fresh dispatcher's quiet
 * maintenance tick reads no history, spends exactly the store reads of the same
 * tick with the native block skipped, appends nothing, and costs the same at
 * 100 and 10,000 events. */
export async function nativeMaintenanceReadBudget(opts: {
  store: import('../store/memory').MemoryBuildStore
  slug: string
  forge: FakeForge
  tick: () => Promise<unknown>
}) {
  const { store, slug, forge } = opts
  const events = buildEventRows(store, slug)
  let baseline: number[] | undefined
  for (const length of [100, 10_000]) {
    await seedBuildFiller(store, slug, length, INERT_BUILD_FILLER)
    // Warm the saved reduced values past the filler before measuring.
    await opts.tick()
    const boundary = events.at(-1)!.seq
    const metrics = { historicalRows: 0, tailRows: 0 }
    let calls = 0
    const getReduced = store.getReducerValue.bind(store)
    store.getReducerValue = async (...args) => {
      calls++
      return getReduced(...args)
    }
    const restore = instrumentBuildRows(store, slug, () => boundary, metrics)
    const getPrState = forge.getPrState.bind(forge)
    const measure = async () => {
      metrics.historicalRows = metrics.tailRows = calls = 0
      const reads = forge.identityReads.length
      await opts.tick()
      expect(metrics.historicalRows).toBe(0)
      return {
        rows: metrics.tailRows,
        calls,
        identityReads: forge.identityReads.length - reads,
      }
    }
    try {
      const maintenance = await measure()
      forge.getPrState = async (...args) => {
        const { nativeAutoMerge: _omitted, ...state } = (await getPrState(...args)) as PrStateLike
        return state
      }
      const skipped = await measure()
      expect(maintenance.identityReads).toBe(1)
      expect(skipped.identityReads).toBe(0)
      // The identity read is a forge call: its guard's constant cooldown
      // check before and after it is two served repository reads.
      expect(maintenance.calls).toBe(skipped.calls + 2)
      expect(maintenance.rows).toBe(skipped.rows)
      expect(events.at(-1)!.seq).toBe(boundary)
      const costs = [maintenance.rows, maintenance.calls]
      if (baseline) expect(costs).toEqual(baseline)
      baseline = costs
    } finally {
      restore()
      store.getReducerValue = getReduced
      Reflect.deleteProperty(forge, 'getPrState')
    }
  }
}

/** A gated root leaf landing by polling (GraphQL unavailable, PR blocked,
 * current polling fact): each quiet tick costs one conditional PR read and
 * nothing else — no GraphQL, queue, consent or store work beyond a tick
 * that makes no landing call at all — and appends nothing, at 100 and
 * 10,000 events. `settle` then records a human-merge fact: those ticks make
 * no landing call and match the polling tick's store cost. */
export async function gatedPollingReadBudget(opts: {
  store: import('../store/memory').MemoryBuildStore
  slug: string
  forge: FakeForge
  tick: () => Promise<unknown>
  settle: () => Promise<unknown>
}) {
  const { store, slug, forge } = opts
  const events = buildEventRows(store, slug)
  const fill = (length: number) => seedBuildFiller(store, slug, length, INERT_BUILD_FILLER)
  const measure = async () => {
    // Warm the saved reduced values past any new rows before measuring.
    await opts.tick()
    const boundary = events.at(-1)!.seq
    const metrics = { historicalRows: 0, tailRows: 0 }
    let calls = 0
    const getReduced = store.getReducerValue.bind(store)
    store.getReducerValue = async (...args) => {
      calls++
      return getReduced(...args)
    }
    const restore = instrumentBuildRows(store, slug, () => boundary, metrics)
    const before = {
      prReads: forge.getPrStateCalls.length,
      graphql: forge.graphqlRequests,
      activity: forge.activityReads,
      fastPath: forge.pollingFastPath,
      autoMerge: forge.autoMergeCalls.length,
      squash: forge.squashMergeCalls.length,
    }
    try {
      await opts.tick()
    } finally {
      restore()
      store.getReducerValue = getReduced
    }
    expect(metrics.historicalRows).toBe(0)
    expect(events.at(-1)!.seq).toBe(boundary)
    expect(forge.getPrStateCalls.length - before.prReads).toBe(1)
    expect(forge.graphqlRequests - before.graphql).toBe(0)
    expect(forge.activityReads - before.activity).toBe(0)
    expect(forge.autoMergeCalls.length - before.autoMerge).toBe(0)
    expect(forge.squashMergeCalls.length - before.squash).toBe(0)
    return {
      rows: metrics.tailRows,
      calls,
      landingCalls: forge.pollingFastPath - before.fastPath,
    }
  }
  let polling: { rows: number; calls: number; landingCalls: number } | undefined
  for (const length of [100, 10_000]) {
    await fill(length)
    const costs = await measure()
    expect(costs.landingCalls).toBe(1)
    if (polling) expect(costs).toEqual(polling)
    polling = costs
  }
  await opts.settle()
  const settled = await measure()
  expect(settled.landingCalls).toBe(0)
  // No consent read or other store work on a quiet polling tick. The settled
  // tick skips the landing fast path's forge call and its guard's constant
  // cooldown check before and after it (two served repository reads).
  expect({ rows: settled.rows, calls: settled.calls }).toEqual({
    rows: polling!.rows,
    calls: polling!.calls - 2,
  })
}

type PrStateLike = Awaited<ReturnType<FakeForge['getPrState']>> & { nativeAutoMerge?: boolean }
/** The bounded replaced-head record rides in the saved build facts: a warm
 * read touches no event rows, and its size is fixed at any rewrite count. */
export async function replacedHeadsReadBudget(opts: {
  store: BuildStore
  costs: ReducedReadCosts
  fresh: () => Promise<BuildStore>
}) {
  const { store, costs } = opts
  const node = 'replaced-heads-budget'
  const oid = (n: number) => n.toString(16).padStart(40, '0')
  await store.createBuild({ slug: node, repo, branch: 'ab-node/replaced-heads-budget' })
  const log = nodeRestackLog()
  for (const event of log.slice(0, 2)) await store.append(node, event)
  const replaced: string[] = []
  let appended = 0
  let transaction = 0
  const sizes = new Map<number, number>()
  // Both journal lengths hold more rewrites than the record's capacity.
  for (const length of [1_000, 10_000]) {
    while (appended < length) {
      const id = transaction++
      for (const event of log.slice(2)) {
        const payload = JSON.parse(
          JSON.stringify(event.payload)
            .replaceAll('node-tx', `rewrite-${id}`)
            .replaceAll('a'.repeat(40), oid(id * 2 + 1))
            .replaceAll('c'.repeat(40), oid(id * 2 + 2)),
        )
        await store.append(node, { actor: event.actor, type: event.type, payload })
        appended++
      }
      replaced.push(oid(id * 2 + 1))
    }
    expect(replaced.length).toBeGreaterThan(REPLACED_HEADS_CAP)
    for (const reader of [store, await opts.fresh()]) {
      await readBuildFacts(reader, node)
      costs.events = costs.metadata = costs.bytes = 0
      const facts = (await readBuildFacts(reader, node)).value
      expect(costs.events).toBe(0)
      expect(facts.replacedHeads).toEqual(replaced.slice(-REPLACED_HEADS_CAP))
      const size = JSON.stringify(facts.replacedHeads).length
      if (length === 1_000) sizes.set(0, size)
      else expect(size).toBe(sizes.get(0)!)
    }
  }
}

/** A repository with no dispatcher run answers its dashboard poll from the
 * saved reduction: zero event rows once warm, at any journal length. */
export async function noDispatcherRunDashboardBudget() {
  const { MemoryBuildStore } = await import('../store/memory')
  for (const size of [10, 300]) {
    const store = new MemoryBuildStore({ clock: () => new Date(1000) })
    await store.ensureRepo(repo)
    const toggle = async (count: number) => {
      for (let i = 0; i < count; i++)
        await store.appendRepo(repo, {
          actor: humanActor('operator'),
          type: 'dispatcher.intake-set',
          payload: { enabled: i % 2 === 1 },
        })
    }
    await toggle(size)
    const counter = memoryRepositoryReadCounter(store, repo)
    const poll = () => getOperatorDashboard({ store, repo, clock: () => new Date(1000) })
    const warm = await poll()
    expect(warm.model.configuration).toBe('no-dispatcher-run')
    counter.reset()
    for (let i = 0; i < 3; i++) await poll()
    expect(counter.rows).toBe(0)
    // New facts advance the saved value by their delta only.
    await toggle(4)
    counter.reset()
    expect((await poll()).settingsHeader.intake).toBe(true)
    expect(counter.rows).toBeLessThanOrEqual(4)
    counter.reset()
    await poll()
    expect(counter.rows).toBe(0)
  }
}

/** Tally the store requests callers make, by method name: every
 * function-valued store method is counted when entered from outside the store,
 * never when the adapter calls its own methods. `restore` removes the
 * instrumentation. */
export function memoryStoreRequestCounter(store: BuildStore) {
  const inside = new AsyncLocalStorage<true>()
  const counts = new Map<string, number>()
  const names = new Set<string>()
  for (
    let proto: object | null = store;
    proto && proto !== Object.prototype;
    proto = Object.getPrototypeOf(proto)
  )
    for (const name of Object.getOwnPropertyNames(proto))
      if (name !== 'constructor' && typeof Reflect.get(store, name) === 'function') names.add(name)
  const wrapped = new Map<string, { own: boolean; original: (...args: unknown[]) => unknown }>()
  for (const name of names) {
    const original = Reflect.get(store, name) as (...args: unknown[]) => unknown
    wrapped.set(name, { own: Object.hasOwn(store, name), original })
    Reflect.set(store, name, (...args: unknown[]) => {
      if (inside.getStore()) return original.apply(store, args)
      counts.set(name, (counts.get(name) ?? 0) + 1)
      return inside.run(true, () => original.apply(store, args))
    })
  }
  return {
    /** Calls since the last reset, by method name, in sorted order. */
    vector(): Record<string, number> {
      return Object.fromEntries([...counts].sort(([a], [b]) => a.localeCompare(b)))
    },
    reset() {
      counts.clear()
    },
    restore() {
      for (const [name, { own, original }] of wrapped)
        if (own) Reflect.set(store, name, original)
        else Reflect.deleteProperty(store, name)
    },
  }
}

/** A janitor that keeps failing for one build costs every fresh-dispatcher tick
 * the same store requests at 100 and at 100,000 events. The vectors are
 * returned per tick class so a caller can pin them against an earlier
 * implementation: episode start, a failure before attention, the attention
 * failure, a failure before the escalation limit, the threshold failure, a
 * failure after it, and the recovering attempt. */
export async function janitorEscalationRequestBudget(opts: {
  store: import('../store/memory').MemoryBuildStore
  repo: string
  slug: string
  /** One tick on a fresh dispatcher. */
  tick: () => Promise<unknown>
  now: () => Date
  advance: (ms: number) => void
  /** Make the build's janitor work fail (true) or succeed (false). */
  failing: (value: boolean) => void
  /** Episode age at which the threshold failure is expected. */
  limitSeconds: number
  attentionSeconds: number
}) {
  const { store, repo, slug } = opts
  type Vectors = Record<
    'start' | 'preAttention' | 'attention' | 'preLimit' | 'threshold' | 'escalated' | 'recovery',
    Record<string, number>
  >
  const escalations = async () =>
    (await store.getEvents(slug)).filter(
      (event) => String(event.type) === 'build.janitor-escalated',
    ).length
  const results: { length: number; vectors: Vectors; escalations: number }[] = []
  await store.ensureRepo(repo)
  let seeded = 0
  for (const length of [100, 100_000]) {
    await padRepoAndBuild(store, repo, slug, seeded, length)
    seeded = length
    // Warm up: a fresh dispatcher folds the padding once while nothing fails.
    // The second pass visits the build the first one's writes woke, so both
    // lengths start from a settled wake watermark (#1493).
    opts.failing(false)
    await opts.tick()
    await opts.tick()
    opts.failing(true)
    const before = await escalations()
    const counter = memoryStoreRequestCounter(store)
    const vectors: Partial<Vectors> = {}
    try {
      const measure = async () => {
        counter.reset()
        await opts.tick()
        return counter.vector()
      }
      const due = async () => {
        const { state } = (await readBuildFacts(store, slug)).value
        const next = state.janitor && Date.parse(state.janitor.nextAttemptAt)
        if (next) opts.advance(Math.max(0, next - opts.now().getTime()))
        return state.janitor ? Date.parse(state.janitor.firstFailureAt) : undefined
      }
      vectors.start = await measure()
      const first = (await due())!
      vectors.preAttention = await measure()
      for (;;) {
        await due()
        const age = opts.now().getTime() - first
        const vector = await measure()
        if (age >= opts.limitSeconds * 1000) {
          vectors.threshold = vector
          break
        }
        if (age >= opts.attentionSeconds * 1000 && !vectors.attention) vectors.attention = vector
        else if (vectors.attention) vectors.preLimit = vector
      }
      await due()
      vectors.escalated = await measure()
      opts.failing(false)
      await due()
      vectors.recovery = await measure()
    } finally {
      counter.restore()
    }
    expect((await readBuildFacts(store, slug)).value.state.janitor).toBeUndefined()
    results.push({
      length,
      vectors: vectors as Vectors,
      escalations: (await escalations()) - before,
    })
  }
  expect(results[1]!.vectors).toEqual(results[0]!.vectors)
  return { vectors: results[0]!.vectors, escalations: results.map((r) => r.escalations) }
}

/** AUT-1152: a prepared hosted guest re-reads its execution authority at its
 * durable boundaries. Proves the probe is one constant-size served value:
 * after the one-time reduction per key, an unchanged re-read issues the same
 * single request and reads zero event rows, and its response is the same size
 * whether the repository has had one harvest execution or a thousand; one new
 * fact costs exactly one row. */
export async function hostedHarvestAuthorityReadBudget() {
  const { MemoryBuildStore } = await import('../store/memory')
  const repo = '/repo'
  const guest = { execution: 'guest', run: 'h_guest', leaseHolder: 'inv-1' }
  const sizes = [
    { cycles: 1, filler: 100 },
    { cycles: 1_000, filler: 10_000 },
  ]
  const results: Array<{
    warmRows: number
    unchanged: { vector: Record<string, number>; rows: number; size: number }
    appended: { rows: number; size: number }
    replaced: { rows: number; decision: ReturnType<typeof decideHostedHarvestAuthority> }
  }> = []
  for (const { cycles, filler } of sizes) {
    const store = new MemoryBuildStore()
    await seedPreparationHistory(store, repo, filler)
    for (let i = 0; i < cycles; i++) {
      const run = `h_old_${i}`
      const execution = `old-${i}`
      await store.appendRepo(repo, {
        actor: KERNEL,
        type: 'harvest.started',
        payload: {
          run,
          observations: [{ build: `b-${i}`, seq: 1 }],
          scan: { kind: 'harvest-scan', rev: i },
        },
      })
      await store.appendRepo(repo, {
        actor: DISPATCHER,
        type: 'harvest.execution.authorized',
        payload: { execution, run, launch: 'started', leaseHolder: `inv-old-${i}` },
      })
      await store.appendRepo(repo, {
        actor: DISPATCHER,
        type: 'harvest.execution.started',
        payload: { execution, provider: 'p', environmentId: `env-${i}` },
      })
      await store.appendRepo(repo, {
        actor: DISPATCHER,
        type: 'harvest.execution.released',
        payload: { execution, environmentId: `env-${i}`, snapshots: { outcome: 'confirmed' } },
      })
    }
    await store.appendRepo(repo, {
      actor: DISPATCHER,
      type: 'harvest.execution.authorized',
      payload: { ...guest, launch: 'started' },
    })
    const rows = memoryRepositoryReadCounter(store, repo)
    const requests = memoryStoreRequestCounter(store)
    try {
      const probe = async () => {
        rows.reset()
        requests.reset()
        const { value } = await readHostedHarvestAuthority(store, repo)
        return {
          vector: requests.vector(),
          rows: rows.rows,
          size: JSON.stringify(value).length,
          decision: decideHostedHarvestAuthority(value, guest),
        }
      }
      // The one-time reduction of this (repo, reducer) key.
      const warm = await probe()
      const unchanged = await probe()
      expect(unchanged.decision).toEqual({ kind: 'authorized' })
      await store.appendRepo(repo, {
        actor: humanActor('budget'),
        type: 'dispatcher.intake-set',
        payload: { enabled: true },
      })
      const appended = await probe()
      expect(appended.decision).toEqual({ kind: 'authorized' })
      await store.appendRepo(repo, {
        actor: DISPATCHER,
        type: 'harvest.execution.authorized',
        payload: {
          execution: 'successor',
          run: guest.run,
          launch: 'resumed',
          leaseHolder: 'inv-2',
        },
      })
      const replaced = await probe()
      results.push({
        warmRows: warm.rows,
        unchanged: { vector: unchanged.vector, rows: unchanged.rows, size: unchanged.size },
        appended: { rows: appended.rows, size: appended.size },
        replaced: { rows: replaced.rows, decision: replaced.decision },
      })
    } finally {
      requests.restore()
    }
  }
  const [small, large] = results as [(typeof results)[0], (typeof results)[0]]
  for (const result of results) {
    expect(result.unchanged.vector).toEqual({ getReducerValue: 1 })
    expect(result.unchanged.rows).toBe(0)
    expect(result.appended.rows).toBe(1)
    expect(result.replaced.rows).toBe(1)
    expect(result.replaced.decision).toEqual({ kind: 'fenced', reason: 'replaced' })
  }
  expect(large.unchanged.size).toBe(small.unchanged.size)
  expect(large.appended.size).toBe(small.appended.size)
  return { small, large }
}

/** Head path facts are recorded by producers, never derived on the landing
 * poll: an awaiting-PR leaf costs fresh-dispatcher ticks no path-deriving git
 * command, zero `head-paths` artifact reads and zero event rows once warm, and the
 * same store requests at 100 and 100,000 events. Returns the measured vector
 * so a caller can compare a recorded build against a pre-change one. */
export async function headPathsLandingReadBudget(opts: {
  store: import('../store/memory').MemoryBuildStore
  repo: string
  slug: string
  /** Whether the PR head carries a recorded fact. */
  recorded: boolean
  /** Path-predicate merge rules: warm-up must have appended exactly one of
   * these, reading a decided head's complete paths exactly once. */
  warm?: 'landing.decided' | 'landing.deferred'
  /** After a decided warm-up: consent to that decision, then a reconcile's
   * revocation of it, re-warmed once. Revoked consent adds no poll cost. */
  revokedConsent?: true
  /** One tick on a fresh dispatcher. */
  tick: () => Promise<unknown>
  advance: (ms: number) => void
  /** Git commands attempted so far. */
  git: () => readonly string[][]
  /** Seeds the forge's checks at the PR head. With it, the head turns red
   * after the first warm-up: exactly one `pr.checks-failed` is recorded and
   * an unchanged red head then costs the poll no extra store request. */
  failingChecks?: { set: (checks: import('../ports/types').HeadChecks) => void }
  /** Seeds an ended execution: `quiet` closed every session, `session` left
   * a finished verify session open. Warm-up settles that session in place
   * exactly once; afterwards both cost the poll the same. */
  endedExecution?: 'quiet' | 'session'
}) {
  const { store, repo, slug } = opts
  if (opts.endedExecution) {
    const execution = { provider: 'fake', workspaceRef: 'budget', instance: 'budget-runner' }
    await store.append(slug, { actor: DISPATCHER, type: 'execution.started', payload: execution })
    if (opts.endedExecution === 'session')
      await store.append(slug, {
        actor: KERNEL,
        type: 'session.started',
        payload: {
          session: 'budget-verify',
          role: 'verify-e2e',
          runner: 'scripted',
          phase: 'verify:e2e',
          round: 1,
        },
      })
    await store.append(slug, {
      actor: DISPATCHER,
      type: 'execution.ended',
      payload: { instance: 'budget-runner', workspaceRef: 'budget', outcome: 'completed' },
    })
  }
  const settledSessions = async () =>
    (await store.getEvents(slug)).filter(
      (event) =>
        event.type === 'session.ended' &&
        'outcome' in event.payload &&
        event.payload.session === 'budget-verify',
    ).length
  const ciFailures = async () =>
    (await store.getEvents(slug)).filter((event) => event.type === 'pr.checks-failed').length
  /** The commands that derive a head's path facts. */
  const pathFact = /^(merge-base|diff|merge-tree|worktree|cherry-pick|write-tree)$/
  const { candidateHeadPaths, HEAD_PATHS_ARTIFACT, HEAD_PATHS_PREVIEW } = await import(
    '../kernel/head-paths'
  )
  let artifactReads = 0
  let totalArtifactReads = 0
  const getArtifact = store.getArtifact.bind(store)
  store.getArtifact = async (s, kind, rev) => {
    if (kind === HEAD_PATHS_ARTIFACT) {
      artifactReads++
      totalArtifactReads++
    }
    return getArtifact(s, kind, rev)
  }
  await store.ensureRepo(repo)
  // Two ticks fold new rows; the last pass then records nothing new, so the
  // wake watermark covers the warm-up's own writes (#1493).
  const tick = async () => {
    opts.advance(120_000)
    await opts.tick()
  }
  const warm = async () => {
    await tick()
    await tick()
    await settlePassState(store, repo, tick)
  }
  let seeded = 0
  const vectors: Record<string, number>[] = []
  try {
    for (const length of [100, 100_000]) {
      await padRepoAndBuild(store, repo, slug, seeded, length)
      seeded = length
      await warm()
      if (opts.failingChecks && length === 100) {
        opts.failingChecks.set({
          kind: 'known',
          pending: false,
          failing: [{ name: 'unit', source: 'check-run', conclusion: 'failure' }],
        })
        await warm()
        expect(await ciFailures()).toBe(1)
      }
      if (opts.endedExecution) {
        expect(await settledSessions()).toBe(opts.endedExecution === 'session' ? 1 : 0)
        expect((await readBuildFacts(store, slug)).value.state.sessions.open).toEqual([])
      }
      if (opts.warm) {
        const landing = (await store.getEvents(slug)).filter(
          (event) => event.type === 'landing.decided' || event.type === 'landing.deferred',
        )
        expect(landing.map((event) => event.type)).toEqual([opts.warm])
        expect(totalArtifactReads).toBe(opts.warm === 'landing.decided' ? 1 : 0)
      }
      if (opts.revokedConsent && length === 100) {
        const decided = (await store.getEvents(slug)).findLast(
          (event) => event.type === 'landing.decided',
        )
        if (decided?.type !== 'landing.decided') throw new Error('revokedConsent needs a decision')
        const consent = await store.append(slug, {
          actor: humanActor('budget'),
          type: 'build.land-requested',
          payload: { decisionSeq: decided.seq },
        })
        expect((await readBuildFacts(store, slug)).value.state.landing?.command?.rule).toBeDefined()
        const rule = 'index' in decided.payload.rule ? decided.payload.rule : undefined
        if (rule?.snapshot.paths === undefined && rule?.snapshot.within === undefined)
          throw new Error('revokedConsent needs a decision under a path-predicate rule')
        await store.append(slug, {
          actor: KERNEL,
          type: 'landing.consent-revoked',
          payload: {
            commandSeq: consent.seq,
            source: 'reconcile',
            rule,
            previousHead: decided.payload.candidate.head,
            head: decided.payload.candidate.head,
            paths: { total: 1, preview: ['autobuild.toml'] },
          },
        })
        expect((await readBuildFacts(store, slug)).value.state.landing?.command).toBeUndefined()
        await warm()
      }
      const rows = memoryRepositoryReadCounter(store, repo)
      const requests = memoryStoreRequestCounter(store)
      try {
        let vector: Record<string, number> | undefined
        for (let n = 0; n < 3; n++) {
          opts.advance(120_000)
          rows.reset()
          requests.reset()
          artifactReads = 0
          const before = opts.git().length
          await opts.tick()
          const spawned = opts.git().slice(before)
          expect(spawned.filter((cmd) => pathFact.test(cmd[1] ?? ''))).toEqual([])
          expect(artifactReads).toBe(0)
          expect(rows.rows).toBe(0)
          expect(rows.buildRows).toBe(0)
          const measured: Record<string, number> = {
            ...requests.vector(),
            gitSpawns: spawned.length,
          }
          if (vector) expect(measured).toEqual(vector)
          vector = measured
        }
        vectors.push(vector!)
      } finally {
        requests.restore()
      }
    }
  } finally {
    store.getArtifact = getArtifact
  }
  expect(vectors[1]).toEqual(vectors[0])
  // A red head is recorded once and never re-emitted while it stays red.
  if (opts.failingChecks) expect(await ciFailures()).toBe(1)
  const answer = candidateHeadPaths((await readBuildFacts(store, slug)).value.state)
  expect(answer.recorded).toBe(opts.recorded)
  if (answer.recorded) {
    expect(answer.record.total).toBeGreaterThan(HEAD_PATHS_PREVIEW)
    expect(answer.record.preview).toHaveLength(HEAD_PATHS_PREVIEW)
  }
  return vectors[0]!
}

/** Build state carries bounded head path summaries: past the record capacity,
 * with every complete set far beyond the preview, a fresh reader's warm build
 * facts read zero events and serve the same size at 1,000 and 10,000 events. */
export async function headPathsStateReadBudget(opts: {
  store: BuildStore
  costs: ReducedReadCosts
  fresh: () => Promise<BuildStore>
}) {
  const { store, costs } = opts
  const { headPathsWrite, readHeadPaths, HEAD_PATHS_RECORDS } = await import('../kernel/head-paths')
  const slug = 'head-paths-budget'
  const oid = (n: number) => n.toString(16).padStart(40, '0')
  const paths = Array.from({ length: 1_001 }, (_, i) => `src/f${String(i).padStart(5, '0')}.ts`)
  await store.createBuild({ slug, repo, branch: `ab/${slug}` })
  let appended = 0
  let facts = 0
  let size: number | undefined
  for (const length of [1_000, 10_000]) {
    while (appended < length) {
      if (appended % 100 === 0) {
        const { artifacts, makeEvent } = headPathsWrite(
          {
            version: 1,
            head: oid(++facts),
            destination: oid(0x10_0000 + facts),
            mergeBase: oid(0x20_0000 + facts),
            paths,
          },
          'finalize',
          KERNEL,
        )
        await store.appendWithArtifacts(slug, artifacts, makeEvent)
      } else
        await store.append(slug, {
          actor: KERNEL,
          type: 'observation.recorded',
          payload: { id: `obs-${appended}`, kind: 'followup', summary: `padding ${appended}` },
        })
      appended++
    }
    expect(facts).toBeGreaterThan(HEAD_PATHS_RECORDS)
    for (const reader of [store, await opts.fresh()]) {
      await readBuildFacts(reader, slug)
      costs.events = costs.metadata = costs.bytes = 0
      const { state } = (await readBuildFacts(reader, slug)).value
      expect(costs.events).toBe(0)
      const records = state.headPaths ?? []
      expect(records.map((record) => record.head)).toEqual(
        Array.from({ length: HEAD_PATHS_RECORDS }, (_, i) =>
          oid(facts - HEAD_PATHS_RECORDS + 1 + i),
        ),
      )
      // Seqs and revisions grow by a digit; the served summaries do not.
      const served = JSON.stringify(
        records.map(({ seq: _seq, artifact: _artifact, ...summary }) => summary),
      ).length
      if (size === undefined) size = served
      else expect(served).toBe(size)
      expect((await readHeadPaths(reader, slug, records.at(-1)!)).paths).toEqual(paths)
    }
  }
}

/** MCP `repository.events` pages a large backlog through the bounded tail
 * port: every call scans at most one page of disjoint, contiguous rows, the
 * whole backlog costs exactly its length, an unchanged cursor reads zero
 * rows, and nothing falls back to the unbounded journal read. */
export async function repositoryEventsReadBudget() {
  const { MemoryBuildStore } = await import('../store/memory')
  const { repositoryNeedsAttention } = await import('../cli/attention')
  const { REPOSITORY_EVENTS_PAGE } = await import('../operator/repository-events')
  const store = new MemoryBuildStore()
  const repo = 'repository-events-budget'
  await store.ensureRepo(repo)
  const total = 900
  for (let i = 1; i <= total; i++) {
    if (i % 200 === 0)
      await store.appendRepo(repo, {
        actor: DISPATCHER,
        type: 'ticket.handed-back',
        payload: {
          ticket: { source: 'fake', id: `T-${i}` },
          build: `b-${i}`,
          cause: 'abort',
          state: 'Ready',
          role: 'ready',
        },
      })
    else
      await store.appendRepo(repo, {
        actor: humanActor('budget'),
        type: 'dispatcher.intake-set',
        payload: { enabled: true },
      })
  }
  const counter = memoryRepositoryReadCounter(store, repo)
  const ranges: { since: number; through: number | undefined; rows: number }[] = []
  const tail = store.getRepositoryTail.bind(store)
  store.getRepositoryTail = async (r, since, opts) => {
    const before = counter.rows
    const events = await tail(r, since, opts)
    ranges.push({ since: since ?? 0, through: opts?.through, rows: counter.rows - before })
    return events
  }
  store.getRepoEvents = async () => {
    throw new Error('repository.events must never read the unbounded journal')
  }
  const registry = buildRegistry({ store })
  const delivered: unknown[] = []
  let cursor = 0
  for (;;) {
    const page = (await registry.call('repository.events', { repo, cursor })) as {
      events: { seq: number }[]
      cursor: number
      hasMore: boolean
    }
    delivered.push(...page.events)
    cursor = page.cursor
    if (!page.hasMore) break
  }
  const pages = ranges.length
  expect(cursor).toBe(total)
  expect(ranges.every((range) => range.rows <= REPOSITORY_EVENTS_PAGE)).toBe(true)
  expect(ranges.every((range) => range.through === range.since + REPOSITORY_EVENTS_PAGE)).toBe(true)
  ranges.forEach((range, index) => {
    if (index > 0) expect(range.since).toBe(ranges[index - 1]!.since + ranges[index - 1]!.rows)
  })
  expect(ranges.reduce((sum, range) => sum + range.rows, 0)).toBe(total)
  const all = (await tail(repo, 0)).filter(repositoryNeedsAttention)
  expect(delivered).toEqual(all)
  expect(all).toHaveLength(Math.floor(total / 200))
  // Idle polls at the head read zero event rows; a baseline reads none either.
  counter.reset()
  const idle = await registry.call('repository.events', { repo, cursor })
  expect(idle).toEqual({ events: [], cursor, hasMore: false })
  expect(await registry.call('repository.events', { repo })).toEqual({
    events: [],
    cursor: total,
    hasMore: false,
  })
  expect(counter.rows).toBe(0)
  // The attention digest pages the same backlog through the same bounded,
  // disjoint reads and never touches the unbounded journal either.
  ranges.length = 0
  const digested: unknown[] = []
  let digestPages = 0
  cursor = 0
  for (;;) {
    const page = (await registry.call('repository.attention', { repo, cursor })) as {
      events: {
        items: { event: { type: string }; resolve: { tool: string }[] }[]
        cursor: number
        hasMore: boolean
      }
    }
    digestPages++
    for (const item of page.events.items) {
      digested.push(item.event)
      if (item.event.type === 'ticket.handed-back')
        expect(item.resolve[0]!.tool).toBe('tickets.move')
    }
    cursor = page.events.cursor
    if (!page.events.hasMore) break
  }
  expect(digested).toEqual(delivered)
  expect(digestPages).toBe(pages)
  expect(ranges).toHaveLength(pages)
  expect(ranges.every((range) => range.rows <= REPOSITORY_EVENTS_PAGE)).toBe(true)
  ranges.forEach((range, index) => {
    if (index > 0) expect(range.since).toBe(ranges[index - 1]!.since + ranges[index - 1]!.rows)
  })
  counter.reset()
  await registry.call('repository.attention', { repo, cursor })
  await registry.call('repository.attention', { repo })
  expect(counter.rows).toBe(0)
  return pages
}

/**
 * Configured hooks (`processes/hooks.ts`) cost the same at every growth
 * setting: journal length, this repository's historical terminal builds,
 * foreign-repository builds and records already delivered. With two active
 * builds and fixed new work, it measures
 *
 * 1. idle intervals — exactly one `getRepoChangePosition` per interval for
 *    every hook together, zero event rows and zero reduced reads;
 * 2. a changed pass — only the new rows;
 * 3. a fresh process resuming over the same store, discovering a build from
 *    the journal;
 * 4. a build announced, escalated and finished between two passes, which is
 *    delivered and then retires;
 * 5. a long non-matching interval followed by graceful and crashed resumes,
 *    which read none of the old interval; and
 * 6. a brand-new hook's first initialization while a preparation is in flight;
 *    and
 * 7. fresh one-shot invocations (the hosted cron's `drainOnce`, with a new
 *    supervisor each time and no shared change gate): zero event rows and an
 *    identical request vector while unchanged, only the new rows when
 *    changed, and no store request at all with no hooks configured.
 *
 * No measured path lists builds; only (6) reads the repository's digests.
 */
export async function hookReadBudget(): Promise<void> {
  const { MemoryBuildStore } = await import('../store/memory')
  const { manualClock } = await import('./fixed')
  const { HookSupervisor } = await import('../processes/hooks')
  const repo = '/budget/hooks'
  const storeRef = '/budget/hooks.store'
  const settings = [
    { journal: 100, history: 3, foreign: 0, delivered: 0 },
    { journal: 100_000, history: 1_000, foreign: 1_000, delivered: 50 },
  ]
  type Store = InstanceType<typeof MemoryBuildStore>
  const ticket = (attempt: string) => ({ source: 'fake', id: `T-${attempt}` })
  const announce = async (store: Store, slug: string, attempt: string, events = 1) => {
    await store.appendRepo(repo, {
      actor: DISPATCHER,
      type: 'ticket-preparation.intended',
      payload: { attempt, ticket: ticket(attempt), readyState: 'ready', claimedState: 'claimed' },
    })
    await store.appendRepo(repo, {
      actor: DISPATCHER,
      type: 'ticket-preparation.creation-selected',
      payload: { attempt, ticket: ticket(attempt), slug },
    })
    await store.createBuild({ slug, repo })
    for (let i = 0; i < events; i++) await attach(store, slug)
    await store.appendRepo(repo, {
      actor: DISPATCHER,
      type: 'ticket-preparation.resolved',
      payload: { attempt, ticket: ticket(attempt), outcome: 'owned' },
    })
  }
  const attach = (store: Store, slug: string) =>
    store.append(slug, {
      actor: KERNEL,
      type: 'runner.attached',
      payload: { instance: 'i', host: 'h', resumedFromSeq: 0 },
    })
  const escalate = (store: Store, slug: string, id: string) =>
    store.append(slug, {
      actor: KERNEL,
      type: 'escalation.raised',
      payload: { id, phase: 'implement', round: 1, source: 'agent', question: 'q?' },
    })
  const finish = (store: Store, slug: string) =>
    store.append(slug, {
      actor: DISPATCHER,
      type: 'build.completed',
      payload: { outcome: 'merged' },
    })
  const filler = (store: Store) =>
    store.appendRepo(repo, {
      actor: humanActor('operator'),
      type: 'dispatcher.intake-set',
      payload: { enabled: true },
    })
  const settle = async () => {
    for (let i = 0; i < 20; i++) await new Promise((resolve) => setTimeout(resolve, 0))
  }
  const supervisorFor = (
    store: Store,
    clock: ReturnType<typeof manualClock>,
    delivered: string[],
  ) =>
    new HookSupervisor({
      store,
      repo,
      storeRef,
      checkout: repo,
      clock,
      invoke: async (_hook, line) => {
        delivered.push(JSON.parse(line).id)
        return { ok: true }
      },
      warn: (line) => {
        throw new Error(`unexpected hook warning: ${line}`)
      },
      appendRepo: (event) => store.appendRepo(repo, event),
      intervalMs: 1000,
      interval: (signal) =>
        new Promise((resolve) => signal.addEventListener('abort', () => resolve(), { once: true })),
      backoff: async () => {},
    })
  const hooks = {
    notify: { command: 'true', timeoutSeconds: 30 },
    selective: { command: 'true', timeoutSeconds: 30, events: ['escalation.*', 'hook.*'] },
  }
  const quiet = { quiet: { command: 'true', timeoutSeconds: 30, events: ['pr.merged'] } }
  const pulse = async (supervisor: InstanceType<typeof HookSupervisor>) => {
    await settle()
    await supervisor.pulse()
    await settle()
  }
  const listing = (vector: Record<string, number>) => [
    vector.listBuilds ?? 0,
    vector.listBuildsForRepo ?? 0,
    vector.getRepoBuildDigests ?? 0,
  ]
  const measured: unknown[] = []
  for (const setting of settings) {
    const clock = manualClock()
    const store = new MemoryBuildStore({ clock })
    await store.ensureRepo(repo)
    for (let i = 0; i < setting.foreign; i++)
      await store.createBuild({ slug: `foreign-${i}`, repo: '/budget/foreign' })
    for (let i = 0; i < setting.history; i++) {
      await announce(store, `history-${i}`, `h${i}`)
      await finish(store, `history-${i}`)
    }
    const seeded = setting.history * 6
    for (let i = seeded; i < setting.journal; i++) await filler(store)
    await announce(store, 'active-a', 'aa')
    await announce(store, 'active-b', 'ab')
    // Canonical repository values exist before any hook runs, as they do
    // under a running dispatcher; reducing them is not hook cost.
    await readRepositoryFacts(store, repo)
    await readRepositoryAttention(store, repo)
    await readBuildDigests(store, repo)

    const delivered: string[] = []
    let supervisor = supervisorFor(store, clock, delivered)
    await supervisor.reconcile(hooks)
    await pulse(supervisor)
    for (let i = 0; i < setting.delivered; i++) await escalate(store, 'active-a', `warm-${i}`)
    await pulse(supervisor)
    await pulse(supervisor)
    expect(delivered).toHaveLength(2 * setting.delivered)

    // 1. Idle intervals.
    let rows = memoryRepositoryReadCounter(store, repo)
    let requests = memoryStoreRequestCounter(store)
    for (let i = 0; i < 5; i++) await pulse(supervisor)
    const idle = {
      rows: rows.rows,
      buildRows: rows.buildRows,
      reducedCalls: rows.reducedCalls,
      requests: requests.vector(),
    }
    expect(idle).toEqual({
      rows: 0,
      buildRows: 0,
      reducedCalls: 0,
      requests: { getRepoChangePosition: 5 },
    })
    requests.restore()

    // 2. A changed pass with fixed new work.
    const newWork = async (slug: string, attempt: string) => {
      await escalate(store, 'active-a', `${attempt}-escalation`)
      await filler(store)
      await announce(store, slug, attempt, 3)
    }
    const deliveredBefore = delivered.length
    await newWork('new-c', 'nc')
    rows = memoryRepositoryReadCounter(store, repo)
    requests = memoryStoreRequestCounter(store)
    await pulse(supervisor)
    await pulse(supervisor)
    const changed = {
      rows: rows.rows,
      bySlug: Object.fromEntries(rows.buildRowsBySlug),
      requests: requests.vector(),
    }
    expect(delivered.slice(deliveredBefore)).toHaveLength(2)
    // Each new row on a followed build is read once per hook: following a
    // tail reads no per-poll stream seed. An announced build also replays
    // from its seed.
    expect(changed.bySlug).toEqual({ 'active-a': 2, 'new-c': 9 })
    expect(listing(changed.requests)).toEqual([0, 0, 0])
    requests.restore()

    // 3. A fresh process discovers the same work from the journal.
    await supervisor.stop()
    await newWork('new-d', 'nd')
    rows = memoryRepositoryReadCounter(store, repo)
    requests = memoryStoreRequestCounter(store)
    supervisor = supervisorFor(store, clock, delivered)
    await supervisor.reconcile(hooks)
    await pulse(supervisor)
    const fresh = {
      rows: rows.rows,
      bySlug: Object.fromEntries(rows.buildRowsBySlug),
      requests: requests.vector(),
    }
    expect(listing(fresh.requests)).toEqual([0, 0, 0])
    expect(fresh.bySlug['new-d']).toBe(9)
    expect(Object.keys(fresh.bySlug).filter((slug) => slug.startsWith('history-'))).toEqual([])
    requests.restore()

    // 4. Announced, escalated and finished between two passes.
    const beforeQuick = delivered.length
    await announce(store, 'quick', 'q')
    await escalate(store, 'quick', 'quick-escalation')
    await finish(store, 'quick')
    await pulse(supervisor)
    await pulse(supervisor)
    expect(delivered.slice(beforeQuick)).toEqual(['build:quick:2', 'build:quick:2'])
    rows = memoryRepositoryReadCounter(store, repo)
    for (let i = 0; i < 3; i++) await pulse(supervisor)
    expect(rows.buildRowsBySlug.get('quick') ?? 0).toBe(0)
    expect(rows.rows + rows.buildRows).toBe(0)
    await supervisor.stop()

    // 5. A long non-matching interval, then graceful and crashed resumes.
    const longDelivered: string[] = []
    let selective = supervisorFor(store, clock, longDelivered)
    await selective.reconcile(quiet)
    await pulse(selective)
    const interval = Math.min(setting.journal, 20_000)
    for (let done = 0; done < interval; done += 500) {
      for (let i = 0; i < 500; i++) await filler(store)
      for (let i = 0; i < Math.ceil(setting.history / (interval / 500)); i++) {
        const slug = `interval-${done}-${i}`
        await announce(store, slug, `i${done}-${i}`)
        await finish(store, slug)
      }
      clock.advance(1000)
      await pulse(selective)
    }
    clock.advance(30_000)
    await filler(store)
    await pulse(selective)
    // Crash: abandon without a graceful stop; at most the tail after the
    // last checkpoint replays.
    const crashTail = 3
    for (let i = 0; i < crashTail; i++) await filler(store)
    await pulse(selective)
    const resume = async () => {
      // The running dispatcher keeps the canonical repository values current;
      // their shared incremental advance is not hook cost.
      await readRepositoryFacts(store, repo)
      await readRepositoryAttention(store, repo)
      rows = memoryRepositoryReadCounter(store, repo)
      requests = memoryStoreRequestCounter(store)
      const next = supervisorFor(store, clock, longDelivered)
      await next.reconcile(quiet)
      await pulse(next)
      const cost = {
        rows: rows.rows,
        buildRows: rows.buildRows,
        requests: requests.vector(),
      }
      requests.restore()
      return { next, cost }
    }
    const crashed = await resume()
    expect(crashed.cost.rows).toBeLessThanOrEqual(crashTail + 1)
    expect(crashed.cost.buildRows).toBe(0)
    expect(listing(crashed.cost.requests)).toEqual([0, 0, 0])
    await crashed.next.stop()
    selective = crashed.next
    const graceful = await resume()
    expect(graceful.cost.rows).toBe(0)
    expect(graceful.cost.buildRows).toBe(0)
    await graceful.next.stop()
    expect(longDelivered).toEqual([])

    // 6. A brand-new hook initializes while a preparation is in flight.
    await store.appendRepo(repo, {
      actor: DISPATCHER,
      type: 'ticket-preparation.intended',
      payload: {
        attempt: 'np',
        ticket: ticket('np'),
        readyState: 'ready',
        claimedState: 'claimed',
      },
    })
    await store.appendRepo(repo, {
      actor: DISPATCHER,
      type: 'ticket-preparation.creation-selected',
      payload: { attempt: 'np', ticket: ticket('np'), slug: 'pending' },
    })
    await readRepositoryFacts(store, repo)
    await readRepositoryAttention(store, repo)
    rows = memoryRepositoryReadCounter(store, repo)
    requests = memoryStoreRequestCounter(store)
    const firstDelivered: string[] = []
    const brandNew = supervisorFor(store, clock, firstDelivered)
    await brandNew.reconcile({ brandNew: hooks.notify })
    await pulse(brandNew)
    const initialization = {
      rows: rows.rows,
      buildRows: rows.buildRows,
      requests: requests.vector(),
    }
    requests.restore()
    expect(listing(initialization.requests)).toEqual([0, 0, 1])
    await store.createBuild({ slug: 'pending', repo })
    await escalate(store, 'pending', 'pending-escalation')
    await store.appendRepo(repo, {
      actor: DISPATCHER,
      type: 'ticket-preparation.resolved',
      payload: { attempt: 'np', ticket: ticket('np'), outcome: 'owned' },
    })
    await pulse(brandNew)
    expect(firstDelivered).toEqual(['build:pending:1'])
    expect(
      (await store.getRepoEvents(repo)).filter((event) => event.type === 'hook.skipped'),
    ).toEqual([])
    await brandNew.stop()

    // 7. Fresh one-shot (hosted) invocations. Each cron run builds a new
    // supervisor, resumes from durable progress and makes one feed pass.
    const urlHooks = {
      relay: { url: 'https://hooks.example/x', secretEnv: 'HOOK_SECRET', timeoutSeconds: 30 },
    }
    const onceDelivered: string[] = []
    await supervisorFor(store, clock, onceDelivered).drainOnce(urlHooks)
    await supervisorFor(store, clock, onceDelivered).drainOnce(urlHooks)
    expect(onceDelivered).toEqual([])
    await readRepositoryFacts(store, repo)
    await readRepositoryAttention(store, repo)
    const unchangedOnce: { rows: number; buildRows: number; requests: Record<string, number> }[] =
      []
    for (let i = 0; i < 3; i++) {
      rows = memoryRepositoryReadCounter(store, repo)
      requests = memoryStoreRequestCounter(store)
      await supervisorFor(store, clock, onceDelivered).drainOnce(urlHooks)
      unchangedOnce.push({
        rows: rows.rows,
        buildRows: rows.buildRows,
        requests: requests.vector(),
      })
      requests.restore()
    }
    expect(onceDelivered).toEqual([])
    for (const cost of unchangedOnce) {
      expect(cost.rows).toBe(0)
      expect(cost.buildRows).toBe(0)
      expect(cost.requests).toEqual(unchangedOnce[0]!.requests)
      expect(listing(cost.requests)).toEqual([0, 0, 0])
    }
    await escalate(store, 'active-a', 'once-escalation')
    await filler(store)
    await announce(store, 'once-new', 'on', 3)
    rows = memoryRepositoryReadCounter(store, repo)
    requests = memoryStoreRequestCounter(store)
    await supervisorFor(store, clock, onceDelivered).drainOnce(urlHooks)
    const changedOnce = {
      rows: rows.rows,
      bySlug: Object.fromEntries(rows.buildRowsBySlug),
      requests: requests.vector(),
    }
    requests.restore()
    expect(onceDelivered).toHaveLength(1)
    expect(onceDelivered[0]).toStartWith('build:active-a:')
    expect(Object.keys(changedOnce.bySlug).sort()).toEqual(['active-a', 'once-new'])
    expect(listing(changedOnce.requests)).toEqual([0, 0, 0])
    requests = memoryStoreRequestCounter(store)
    await supervisorFor(store, clock, onceDelivered).drainOnce({})
    expect(requests.vector()).toEqual({})
    requests.restore()

    measured.push({
      changed: { rows: changed.rows, requests: changed.requests },
      fresh: { rows: fresh.rows, requests: fresh.requests },
      crashed: crashed.cost,
      graceful: graceful.cost,
      initialization: {
        rows: initialization.rows,
        buildRows: initialization.buildRows,
        // The one digest batch read is constant in calls; its internal
        // per-build reductions are not event rows.
        requests: initialization.requests,
      },
      once: { unchanged: unchangedOnce[0], changed: changedOnce },
    })
  }
  expect(measured[1]).toEqual(measured[0])
}

/**
 * Optimization node reads (SPEC §15.5, RFC 0005 §11.2). For a node with 10
 * and with 10,000 settled attempts, each attempt a build with its own log:
 *
 * 1. the stop and admission inputs come from the node's reduced digest in
 *    BuildState: an identical request vector and a digest of the same size at
 *    both histories;
 * 2. idle reads read zero event rows;
 * 3. one new `attempt.settled` costs exactly its own node row;
 * 4. the ledger advances with only the new node rows, through the store and
 *    through a fresh repository view over it;
 * 5. the objective row (RFC 0005 §12) on the terminal dashboard poll, in the
 *    status summary and from `builds.get` comes from that same digest: an
 *    idle poll reads zero event rows with an identical request vector, and a
 *    row of the same size, at both histories; and
 * 6. no measured read ever touches an attempt build's log; and
 * 7. once the node stops, the dispatcher's stop duty reads at most one
 *    reduced `buildFacts` per unmerged in-flight attempt build not mid-abort, zero
 *    event rows while idle, and never a settled or aborted attempt's build.
 */
export async function optimizationReadBudget(): Promise<void> {
  const { MemoryBuildStore } = await import('../store/memory')
  const { commandObjective } = await import('../kernel/generators/optimization-log')
  const {
    optimizationAdmission,
    optimizationProposerAdmissible,
    optimizationStopCause,
    optimizationStopEligibility,
  } = await import('../kernel/optimization')
  const { enforceOptimizationStop } = await import('../processes/optimization-stop')
  const { reconcileMergedAttempts } = await import('../processes/optimization-merges')
  const { readBuildDigests, readOptimizationLedger } = await import('../store/reduced-reads')
  const { readAttemptContext } = await import('../cli/attempt')
  const { objectiveSummary } = await import('../cli/dashboard/objective-row')
  const { summarizeFrom } = await import('../cli/status')
  const { getOperatorBuild } = await import('../operator/query')
  const repo = '/budget/optimization'
  const node = 'opt-node'
  const sha = (n: number) => n.toString(16).padStart(40, '0')
  const now = new Date('2026-11-18T00:00:00Z')
  const config = parseConfig(
    '[tickets]\nsource="fake"\nreadyState="ready"\n[verify]\nsteps=[]\n[finalize]\nsteps=[]',
  )
  const { verify: _verify, finalize: _finalize, ...root } = config
  const measured: {
    vector: Record<string, number>
    digest: number
    attempt: Record<string, number>
    migrated: Record<string, number>
    poll: Record<string, number>
    objectiveRow: number
    stopVector: Record<string, number>
    slotPoll: Record<string, number>
    slotDigest: number
    reconcileFirst: Record<string, number>
    reconcileIdle: Record<string, number>
  }[] = []
  for (const attempts of [10, 10_000]) {
    const store = new MemoryBuildStore()
    await store.ensureRepo(repo)
    const configArtifact = await store.putRepoArtifact(repo, {
      kind: 'dispatcher-effective-config',
      content: JSON.stringify({ ...root, verify: { steps: [] }, finalize: { steps: [] } }),
    })
    await store.appendRepo(repo, {
      actor: DISPATCHER,
      type: 'dispatcher.run-started',
      payload: {
        run: 'budget-run',
        pid: 1,
        roleWarnings: [],
        effectiveConfig: { kind: configArtifact.kind, rev: configArtifact.revision },
      },
    })
    await store.createBuild({ slug: node, repo, branch: 'ab-node/opt-node' })
    await store.append(node, {
      actor: DISPATCHER,
      type: 'build.created',
      payload: { repo, ticket: { source: 'fake', id: 'NODE' }, baseBranch: 'main', kind: 'node' },
    })
    await store.append(node, {
      actor: DISPATCHER,
      type: 'optimization.objective-accepted',
      payload: {
        objective: commandObjective({ budget: { maxAttempts: 20_000 } }),
        revision: 1,
        harnessPin: sha(1),
        specRev: 0,
      },
    })
    await store.append(node, { actor: DISPATCHER, type: 'node.opened', payload: { sha: sha(1) } })
    await store.append(node, {
      actor: KERNEL,
      type: 'optimization.baseline-measured',
      payload: { revision: 1, head: sha(1), harnessPin: sha(1), samples: 7, median: 50, spread: 1 },
    })
    const proposal = (i: number) => ({
      id: `p${i}`,
      ticket: { source: 'fake', id: `A-${i}` },
      title: `Attempt ${i}`,
      strategy: `strategy ${i}`,
    })
    for (let batch = 0; batch < attempts; batch += 4) {
      const ids = Array.from({ length: Math.min(4, attempts - batch) }, (_, k) => batch + k)
      await store.append(node, {
        actor: DISPATCHER,
        type: 'optimization.attempts-proposed',
        payload: { request: `r${batch}`, proposals: ids.map(proposal) },
      })
      for (const i of ids) {
        const slug = `attempt-${i}`
        await store.createBuild({ slug, repo, branch: `ab/${slug}` })
        await store.append(slug, {
          actor: DISPATCHER,
          type: 'build.created',
          payload: { repo, ticket: proposal(i).ticket, baseBranch: 'ab-node/opt-node' },
        })
        const accepted = i % 50 === 0
        const delta = accepted ? 1 : (i % 3) * 0.1
        await store.append(slug, {
          actor: KERNEL,
          type: 'attempt.measured',
          payload: {
            request: `m${i}`,
            candidate: sha(i + 2),
            baseline: sha(1),
            harnessPin: sha(1),
            revision: 1,
            samples: 7,
            medians: { candidate: 50 - delta, baseline: 50 },
            delta,
            decision: accepted ? 'improved' : 'no-improvement',
          },
        })
        await store.append(node, {
          actor: DISPATCHER,
          type: 'attempt.settled',
          payload: {
            attempt: { proposal: `p${i}`, ticket: proposal(i).ticket, build: slug },
            outcome: accepted ? 'accepted' : i % 2 ? 'declined' : 'no-improvement',
            ...(accepted || i % 2 === 0
              ? { measurement: { revision: 1, baseline: 50, candidate: 50 - delta, delta } }
              : {}),
          },
        })
        // The node sweep's committed rejected-role move.
        if (!accepted)
          await store.append(node, {
            actor: DISPATCHER,
            type: 'attempt.ticket-rejected',
            payload: { proposal: `p${i}`, ticket: proposal(i).ticket, state: 'Rejected' },
          })
      }
    }
    // Two in-flight attempts: one under the configured source, and one whose
    // proposal predates a recorded migration to the `hosted` source.
    const live = { source: 'fake', id: 'LIVE' }
    const moved = { source: 'old', id: 'OLD-1' }
    await store.append(node, {
      actor: DISPATCHER,
      type: 'optimization.attempts-proposed',
      payload: {
        request: 'live',
        proposals: [
          { id: 'p-live', ticket: live, title: 'Live', strategy: 'live' },
          { id: 'p-moved', ticket: moved, title: 'Moved', strategy: 'moved' },
        ],
      },
    })
    await store.appendRepo(repo, {
      actor: { kind: 'human', user: 'operator' },
      type: 'tickets.migration-recorded',
      payload: {
        identity: 'old-to-hosted',
        from: 'old',
        to: 'hosted',
        mapping: { 'OLD-1': 'H-1' },
      },
    })
    const child = async (slug: string, ticket: { source: string; id: string }, target = true) => {
      await store.createBuild({ slug, repo, branch: `ab/${slug}` })
      await store.append(slug, {
        actor: DISPATCHER,
        type: 'build.created',
        payload: {
          repo,
          ticket,
          baseBranch: 'ab-node/opt-node',
          ...(target ? { target: { ticket: { source: 'fake', id: 'NODE' }, build: node } } : {}),
        },
      })
      const state = (await readBuildFacts(store, slug)).value.state
      return { slug, state, repo, ticket }
    }
    const liveChild = await child('live-child', live)
    const movedChild = await child('moved-child', { source: 'hosted', id: 'H-1' })
    const plainChild = await child('plain-child', { source: 'fake', id: 'PLAIN' }, false)
    // Warm-up: each reduced key is computed once and saved.
    await readBuildFacts(store, node)
    await readOptimizationLedger(store, node)
    await readRepositoryFacts(store, repo)
    const rows = memoryRepositoryReadCounter(store, repo)
    const requests = memoryStoreRequestCounter(store)
    const attemptRows = () => [...rows.buildRowsBySlug].filter(([slug]) => slug !== node)
    try {
      // 1. The stop and admission inputs: one reduced read, from the digest.
      const state = (await readBuildFacts(store, node)).value.state
      const digest = state.optimization!
      expect(digest.attempts.filed).toBe(attempts + 2)
      expect(digest.inFlight.map((attempt) => attempt.proposal)).toEqual(['p-live', 'p-moved'])
      optimizationStopEligibility(digest, now)
      optimizationStopCause(digest, now)
      optimizationProposerAdmissible(digest, now)
      optimizationAdmission(digest, now)
      const vector = requests.vector()
      const digestSize = JSON.stringify(digest).length
      expect(rows.buildRows).toBe(0)

      // 1b. Attempt resolution (`ab context`, `ab done`) reads the node's
      // served value once, plus the repository's only for an optimization
      // node; a build without a target reads nothing. No event rows, and no
      // attempt log.
      requests.reset()
      const resolved = await readAttemptContext(store, {
        ...liveChild,
        ticketSource: async () => 'fake',
      })
      expect(resolved?.attempt.proposal).toBe('p-live')
      const attemptVector = requests.vector()
      expect(attemptVector).toEqual({ getRepo: 1, getReducerValue: 2 })
      requests.reset()
      const migrated = await readAttemptContext(store, {
        ...movedChild,
        ticketSource: async () => 'hosted',
      })
      expect(migrated?.attempt.proposal).toBe('p-moved')
      const migratedVector = requests.vector()
      requests.reset()
      expect(
        await readAttemptContext(store, { ...plainChild, ticketSource: async () => 'fake' }),
      ).toBeUndefined()
      expect(requests.vector()).toEqual({})
      expect(rows.buildRows).toBe(0)

      // 1c. The objective row. The dashboard reader lists only the node: the
      // live attempt builds are other rows, outside this surface's cost.
      const record = (await store.getBuild(node))!
      const nodeOnly = new Proxy(store, {
        get(target, property) {
          if (property === 'listBuildsForRepo') return async () => [record]
          const value = Reflect.get(target, property)
          return typeof value === 'function' ? value.bind(target) : value
        },
      }) as BuildStore
      const dashboard = new DashboardBuildPollCache(
        {
          listBuildsForRepo: async () => [record],
          getEvents: store.getEvents.bind(store),
          getReducerValue: store.getReducerValue.bind(store),
        },
        repo,
        config,
      )
      await dashboard.refresh()
      rows.reset()
      requests.reset()
      const polled = (await dashboard.refresh()).builds.find((build) => build.slug === node)
      const pollVector = requests.vector()
      expect(polled?.objectiveRow?.attempts.filed).toBe(attempts + 2)
      expect(polled?.objectiveRow?.attempts.running).toBe(2)
      expect(rows.buildRows).toBe(0)
      expect(summarizeFrom(record, state, now).objective).toEqual(objectiveSummary(state, now))
      await getOperatorBuild({ store: nodeOnly, repo, slug: node, now })
      rows.reset()
      const operator = await getOperatorBuild({ store: nodeOnly, repo, slug: node, now })
      expect(rows.buildRows).toBe(0)
      expect(operator.detail.objective).toEqual(objectiveSummary(state, now))
      expect(operator.dashboardRow?.objectiveRow).toEqual(polled!.objectiveRow!)

      // 1d. Slot-holding conditions ride on the same digest: an unmeasured
      // merge marked on an in-flight attempt, and a settled attempt's branch
      // obligation. The marker costs exactly its own node row; the poll and
      // the operator detail then read zero event rows and no attempt log.
      await store.append(node, {
        actor: DISPATCHER,
        type: 'optimization.attempts-proposed',
        payload: {
          request: 'cleanup',
          proposals: [
            {
              id: 'p-clean',
              ticket: { source: 'fake', id: 'CLEAN' },
              title: 'Clean',
              strategy: 'clean',
            },
          ],
        },
      })
      await store.append(node, {
        actor: DISPATCHER,
        type: 'attempt.settled',
        payload: {
          attempt: {
            proposal: 'p-clean',
            ticket: { source: 'fake', id: 'CLEAN' },
            build: 'clean-child',
            branch: 'ab/clean-child',
          },
          outcome: 'declined',
        },
      })
      await readBuildFacts(store, node)
      await store.append(node, {
        actor: DISPATCHER,
        type: 'attempt.merged-unmeasured',
        payload: {
          proposal: 'p-live',
          ticket: live,
          build: 'live-child',
          sha: sha(9),
          reason: 'absent',
        },
      })
      rows.reset()
      const slotState = (await readBuildFacts(store, node)).value.state
      expect(rows.buildRowsBySlug.get(node)).toBe(1)
      expect(rows.buildRows).toBe(1)
      await dashboard.refresh()
      rows.reset()
      requests.reset()
      const slotRow = (await dashboard.refresh()).builds.find((build) => build.slug === node)
      const slotPoll = requests.vector()
      expect(rows.buildRows).toBe(0)
      expect(slotRow?.objectiveRow?.unmeasuredMerges).toBe(1)
      await getOperatorBuild({ store: nodeOnly, repo, slug: node, now })
      rows.reset()
      const slotDetail = (await getOperatorBuild({ store: nodeOnly, repo, slug: node, now })).detail
      expect(rows.buildRows).toBe(0)
      expect(slotDetail.unmeasuredMerges?.map((merge) => merge.proposal)).toEqual(['p-live'])
      expect(slotDetail.pendingCleanups).toEqual([
        { proposal: 'p-clean', build: 'clean-child', branch: 'ab/clean-child' },
      ])
      const slotDigest = JSON.stringify(slotState.optimization).length
      expect(attemptRows()).toEqual([])
      await store.append(node, {
        actor: DISPATCHER,
        type: 'attempt.ticket-rejected',
        payload: {
          proposal: 'p-clean',
          ticket: { source: 'fake', id: 'CLEAN' },
          state: 'Rejected',
        },
      })
      await readBuildFacts(store, node)
      await readOptimizationLedger(store, node)

      // 2. Idle reads read zero event rows.
      rows.reset()
      for (let i = 0; i < 5; i++) {
        const idle = (await readBuildFacts(store, node)).value.state.optimization!
        optimizationAdmission(idle, now)
        await readOptimizationLedger(store, node)
      }
      expect(rows.buildRows).toBe(0)

      // 3. One new settlement costs exactly its own node row.
      await store.append(node, {
        actor: DISPATCHER,
        type: 'optimization.attempts-proposed',
        payload: { request: 'last', proposals: [proposal(attempts)] },
      })
      await readBuildFacts(store, node)
      await readOptimizationLedger(store, node)
      await store.append(node, {
        actor: DISPATCHER,
        type: 'attempt.settled',
        payload: {
          attempt: { proposal: `p${attempts}`, ticket: proposal(attempts).ticket },
          outcome: 'declined',
        },
      })
      rows.reset()
      const advanced = (await readBuildFacts(store, node)).value.state.optimization!
      expect(advanced.attempts.filed).toBe(attempts + 4)
      expect(rows.buildRowsBySlug.get(node)).toBe(1)

      // 4. The ledger advances with only the new node row, also through a
      // fresh repository view over the same store.
      rows.reset()
      const ledger = (await readOptimizationLedger(store, node)).value
      expect(ledger.entries).toHaveLength(attempts + 2)
      expect(rows.buildRowsBySlug.get(node)).toBe(1)
      rows.reset()
      const view = new RepoViewStore(store, { repo })
      expect((await readOptimizationLedger(view, node)).value.entries).toHaveLength(attempts + 2)
      expect(rows.buildRows).toBe(0)

      // 6. No attempt log was read at any point.
      expect(attemptRows()).toEqual([])

      // Settle the attempts used by the upstream context-read checks before
      // exercising the stop duty at its four-attempt concurrency bound.
      for (const attempt of [
        { proposal: 'p-live', ticket: live },
        { proposal: 'p-moved', ticket: moved },
      ]) {
        await store.append(node, {
          actor: DISPATCHER,
          type: 'attempt.settled',
          payload: { attempt, outcome: 'declined' },
        })
      }

      // 7. A stopped node with concurrency attempts in flight: one never
      // built, one aborted, two holding a pending abort. The stop duty reads
      // only the two non-terminal attempt builds.
      const inFlight = [1, 2, 3, 4].map((k) => attempts + k)
      await store.append(node, {
        actor: DISPATCHER,
        type: 'optimization.attempts-proposed',
        payload: { request: 'stopping', proposals: inFlight.map(proposal) },
      })
      for (const i of inFlight.slice(1)) {
        const slug = `attempt-${i}`
        await store.createBuild({ slug, repo, branch: `ab/${slug}`, ticket: proposal(i).ticket })
        await store.append(slug, {
          actor: DISPATCHER,
          type: 'build.created',
          payload: {
            repo,
            ticket: proposal(i).ticket,
            baseBranch: 'ab-node/opt-node',
            target: { ticket: { source: 'fake', id: 'NODE' }, build: node },
          },
        })
        await store.append(slug, {
          actor: humanActor('op'),
          type: 'build.abort-requested',
          payload: {},
        })
      }
      await store.append(`attempt-${inFlight[1]}`, {
        actor: DISPATCHER,
        type: 'build.aborted',
        payload: {},
      })
      await store.append(node, {
        actor: DISPATCHER,
        type: 'optimization.stopped',
        payload: { cause: 'operator', mode: 'abort' },
      })
      const repoView = new RepoViewStore(store, { repo })
      const deps = {
        store: repoView,
        clock: () => now,
        migrations: { migrations: [] },
        ticketSource: 'fake',
      }
      const listing = async () => {
        const digests = await readBuildDigests(store, repo)
        return (await store.listBuilds())
          .filter((record) => record.repo === repo)
          .map((record) => ({ record, digest: digests.get(record.slug)! }))
      }
      const stopTick = async () => {
        const builds = await listing()
        const before = (await readBuildFacts(store, node)).value.state
        rows.reset()
        requests.restore()
        const counted = memoryStoreRequestCounter(store)
        const wrote = await enforceOptimizationStop(
          deps,
          builds.find((b) => b.record.slug === node)!.record,
          before,
          builds,
        )
        const cost = { wrote, vector: counted.vector() }
        counted.restore()
        return cost
      }
      // The enforcer settles only the unbuilt attempt; cleanup owns the aborted one.
      expect((await stopTick()).wrote).toBe(true)
      const touched = attemptRows().map(([slug]) => slug)
      expect(
        touched.every((slug) =>
          [inFlight[2], inFlight[3]].map((i) => `attempt-${i}`).includes(slug),
        ),
      ).toBe(true)
      const settled = (await readBuildFacts(store, node)).value.state.optimization!
      expect(settled.inFlight.map((a) => a.proposal)).toEqual([
        `p${inFlight[1]}`,
        `p${inFlight[2]}`,
        `p${inFlight[3]}`,
      ])
      // Idle ticks: reduced reads of the two pending-abort attempts, no rows.
      await stopTick()
      const idle = await stopTick()
      expect(idle.wrote).toBe(false)
      expect(rows.buildRows).toBe(0)
      // One saved reduced value per non-terminal attempt build, nothing else.
      expect(idle.vector).toEqual({ getReducerValue: settled.inFlight.length - 1 })

      // 8. Reconciliation of a merged attempt no settlement or marker
      // recorded (an upgrade from before the marker): the first tick reads
      // that one child's reduced value and writes the marker; every later
      // tick is a pure scan of the listing it already has, with zero store
      // requests. Unmerged and aborted attempts are never read.
      const mergedTicket = { source: 'fake', id: 'MERGED' }
      await store.append(node, {
        actor: DISPATCHER,
        type: 'optimization.attempts-proposed',
        payload: {
          request: 'merged',
          proposals: [{ id: 'p-merged', ticket: mergedTicket, title: 'M', strategy: 'm' }],
        },
      })
      await store.createBuild({
        slug: 'merged-child',
        repo,
        branch: 'ab/merged-child',
        ticket: mergedTicket,
      })
      await store.append('merged-child', {
        actor: DISPATCHER,
        type: 'build.created',
        payload: {
          repo,
          ticket: mergedTicket,
          baseBranch: 'ab-node/opt-node',
          target: { ticket: { source: 'fake', id: 'NODE' }, build: node },
        },
      })
      await store.append('merged-child', {
        actor: DISPATCHER,
        type: 'pr.opened',
        payload: { pr: { number: 9, url: 'https://forge/9', headSha: sha(9) } },
      })
      await store.append('merged-child', {
        actor: DISPATCHER,
        type: 'pr.merged',
        payload: { sha: sha(9) },
      })
      await store.append('merged-child', {
        actor: DISPATCHER,
        type: 'build.completed',
        payload: { outcome: 'merged' },
      })
      await readBuildFacts(store, 'merged-child')
      const reconcileTick = async () => {
        const builds = await listing()
        const before = (await readBuildFacts(store, node)).value.state
        rows.reset()
        requests.restore()
        const counted = memoryStoreRequestCounter(store)
        const wrote = await reconcileMergedAttempts(
          deps,
          builds.find((b) => b.record.slug === node)!.record,
          before,
          builds,
        )
        const cost = { wrote, vector: counted.vector(), rows: rows.buildRows }
        counted.restore()
        return cost
      }
      const first = await reconcileTick()
      expect(first.wrote).toBe(true)
      expect(first.rows).toBe(0)
      const reconciled = (await readBuildFacts(store, node)).value.state.optimization!
      expect(
        reconciled.inFlight.find((a) => a.proposal === 'p-merged')?.unmeasuredMerge,
      ).toMatchObject({
        build: 'merged-child',
        sha: sha(9),
        reason: 'absent',
      })
      const reconcileIdle = await reconcileTick()
      expect(reconcileIdle).toEqual({ wrote: false, vector: {}, rows: 0 })
      expect((await reconcileTick()).vector).toEqual({})
      measured.push({
        vector,
        digest: digestSize,
        attempt: attemptVector,
        migrated: migratedVector,
        poll: pollVector,
        objectiveRow: JSON.stringify(polled!.objectiveRow).length,
        stopVector: idle.vector,
        slotPoll,
        slotDigest,
        reconcileFirst: first.vector,
        reconcileIdle: reconcileIdle.vector,
      })
    } finally {
      requests.restore()
    }
  }
  expect(measured[1]!.stopVector).toEqual(measured[0]!.stopVector)
  expect(measured[1]!.slotPoll).toEqual(measured[0]!.slotPoll)
  expect(Math.abs(measured[1]!.slotDigest - measured[0]!.slotDigest)).toBeLessThanOrEqual(16)
  expect(measured[1]!.reconcileFirst).toEqual(measured[0]!.reconcileFirst)
  expect(measured[1]!.reconcileIdle).toEqual(measured[0]!.reconcileIdle)
  expect(measured[1]!.vector).toEqual(measured[0]!.vector)
  expect(measured[1]!.attempt).toEqual(measured[0]!.attempt)
  expect(measured[1]!.migrated).toEqual(measured[0]!.migrated)
  expect(Math.abs(measured[1]!.digest - measured[0]!.digest)).toBeLessThanOrEqual(16)
  expect(measured[1]!.poll).toEqual(measured[0]!.poll)
  expect(Math.abs(measured[1]!.objectiveRow - measured[0]!.objectiveRow)).toBeLessThanOrEqual(16)
}

/**
 * Judge panel sessions (SPEC §13.1.1) on the build's session rows. With a
 * short and a padded build log, each holding a panel whose judges fell back
 * from their primary to an alternate:
 *
 * 1. an idle terminal dashboard poll and an operator build-detail read read
 *    zero event rows, with an identical request vector at both lengths;
 * 2. the reduced panel state counts a substituted failure as no failure; and
 * 3. the polled session rows carry each judge session with its phase and
 *    stream, and nothing that names the order a judge was given.
 */
export async function judgePanelSessionReadBudget(): Promise<void> {
  const { MemoryBuildStore } = await import('../store/memory')
  const { PanelLogBuilder, panelStarted } = await import('../kernel/generators/panel-log')
  const { countedFailures } = await import('../kernel/panel')
  const { getOperatorBuild } = await import('../operator/query')
  const repo = '/budget/judge-panel'
  const slug = 'attempt-panel'
  const now = new Date('2026-11-18T00:00:00Z')
  const config = parseConfig(
    '[tickets]\nsource="fake"\nreadyState="ready"\n[verify]\nsteps=[]\n[finalize]\nsteps=[]',
  )
  const { verify: _verify, finalize: _finalize, ...root } = config
  const measured: Array<{ poll: Record<string, number>; operator: Record<string, number> }> = []
  for (const padding of [10, 10_000]) {
    const store = new MemoryBuildStore()
    await store.ensureRepo(repo)
    const configArtifact = await store.putRepoArtifact(repo, {
      kind: 'dispatcher-effective-config',
      content: JSON.stringify({ ...root, verify: { steps: [] }, finalize: { steps: [] } }),
    })
    await store.appendRepo(repo, {
      actor: DISPATCHER,
      type: 'dispatcher.run-started',
      payload: {
        run: 'budget-run',
        pid: 1,
        roleWarnings: [],
        effectiveConfig: { kind: configArtifact.kind, rev: configArtifact.revision },
      },
    })
    await store.createBuild({ slug, repo, branch: `ab/${slug}` })
    await store.append(slug, {
      actor: DISPATCHER,
      type: 'build.created',
      payload: { repo, ticket: { source: 'fake', id: 'PANEL' }, baseBranch: 'main' },
    })
    for (let i = 0; i < padding; i++)
      await store.append(slug, {
        actor: KERNEL,
        type: 'observation.recorded',
        payload: { id: `obs-${i}`, kind: 'followup', summary: `budget padding ${i}` },
      })
    const log = new PanelLogBuilder(slug).started(panelStarted({ judges: 2 }))
    for (const judge of [1, 2]) {
      const primary = `s_${judge}a`
      const alternate = `s_${judge}b`
      log
        .judgeStarted(judge, primary, 'candidate-first', 'panel-1', {
          runner: 'codex',
          stream: `st_${primary}`,
        })
        .ended(judge, primary, 'failed')
        .substituted(
          judge,
          alternate,
          'candidate-first',
          { session: primary, index: 0, runner: 'codex' },
          { runner: 'claude', stream: `st_${alternate}` },
        )
        .ended(judge, alternate, 'failed')
    }
    for (const event of log.events) await store.append(slug, event)

    const record = (await store.getBuild(slug))!
    const single = new Proxy(store, {
      get(target, property) {
        if (property === 'listBuildsForRepo') return async () => [record]
        const value = Reflect.get(target, property)
        return typeof value === 'function' ? value.bind(target) : value
      },
    }) as BuildStore
    const dashboard = new DashboardBuildPollCache(
      {
        listBuildsForRepo: async () => [record],
        getEvents: store.getEvents.bind(store),
        getReducerValue: store.getReducerValue.bind(store),
      },
      repo,
      config,
    )
    // Warm-up: each reduced key is computed once and saved.
    await dashboard.refresh()
    await getOperatorBuild({ store: single, repo, slug, now })
    const rows = memoryRepositoryReadCounter(store, repo)
    const requests = memoryStoreRequestCounter(store)
    try {
      // 1. Idle reads: zero event rows.
      rows.reset()
      requests.reset()
      const polled = (await dashboard.refresh()).builds.find((build) => build.slug === slug)
      const poll = requests.vector()
      expect(rows.buildRows).toBe(0)
      rows.reset()
      requests.reset()
      const operator = await getOperatorBuild({ store: single, repo, slug, now })
      const operatorVector = requests.vector()
      expect(rows.buildRows).toBe(0)
      expect(operator.detail.slug).toBe(slug)

      // 2. Each launch fell back once and exhausted: one counted failure.
      rows.reset()
      const panel = (await readBuildFacts(store, slug)).value.state.panel!
      expect(rows.buildRows).toBe(0)
      expect(countedFailures(panel, 1)).toEqual(['failed'])
      expect(countedFailures(panel, 2)).toEqual(['failed'])

      // 3. The session rows name each judge session's target and stream.
      const sessions = polled!.sessions ?? []
      expect(
        sessions.map((session) => [session.id, session.phase, session.runtime, session.stream]),
      ).toEqual([
        ['s_1a', 'judge:panel-1:1', 'codex', 'st_s_1a'],
        ['s_1b', 'judge:panel-1:1', 'claude', 'st_s_1b'],
        ['s_2a', 'judge:panel-1:2', 'codex', 'st_s_2a'],
        ['s_2b', 'judge:panel-1:2', 'claude', 'st_s_2b'],
      ])
      expect(JSON.stringify(sessions)).not.toContain('first')
      measured.push({ poll, operator: operatorVector })
    } finally {
      requests.restore()
    }
  }
  expect(measured[1]).toEqual(measured[0])
}

/**
 * The measurement landing gate and the rejected-role sweep (AUT-1226) have
 * bounded read cost, at 10 and at 1,000 settled attempts plus 2,000 terminal
 * builds in the repository, each poll from a fresh dispatcher:
 *
 * 1. with no pending rejection, the sweep makes zero store requests;
 * 2. with pending rejections and a tracker that refuses the move, every poll
 *    costs the same requests, never lists builds or reads repository digests,
 *    reads at most `concurrency` build facts and zero event rows; the pending
 *    entries stay within `concurrency` and admission reports no slot;
 * 3. once the move succeeds the entry clears and its slot returns;
 * 4. the gate, with a would-be request waiting behind another attempt's
 *    landing turn, reads zero event rows while nothing changes, never lists
 *    builds or reads repository digests (its turn candidates come from the
 *    janitor's listing), and reads at most one reduced value per in-flight
 *    attempt plus the node;
 * 5. a completed node without pending rejections leaves the janitor's work
 *    set; a late settlement re-arms it through its incremental digest, which
 *    reads only the new row, never the node's history.
 */
export async function optimizationLandingReadBudget(): Promise<void> {
  const { MemoryBuildStore } = await import('../store/memory')
  const { commandObjective } = await import('../kernel/generators/optimization-log')
  const { optimizationAdmission } = await import('../kernel/optimization')
  const { isWorkDigest } = await import('../processes/repo-view')
  const repo = '/budget/optimization-landing'
  const node = 'opt-node'
  const concurrency = 3
  const sha = 'a'.repeat(40)
  const config = parseConfig(
    '[tickets]\nsource = "file"\nreadyState = "Ready"\nrejectedState = "Rejected"\n[verify]\nsteps = []\n[finalize]\nsteps = []\n',
  )
  const vectors: Record<string, Record<string, number>[]>[] = []
  for (const history of [10, 1_000]) {
    const store = new MemoryBuildStore()
    const tickets = new FakeTicketSource()
    await store.ensureRepo(repo)
    const created = async (slug: string, kind?: 'node', target?: string, ticket?: TicketRef) => {
      const ref = ticket ?? { source: 'fake', id: slug.toUpperCase() }
      await store.createBuild({ slug, repo, branch: `ab/${slug}`, ticket: ref })
      await store.append(slug, {
        actor: DISPATCHER,
        type: 'build.created',
        payload: {
          repo,
          ticket: ref,
          baseBranch: 'main',
          ...(kind ? { kind } : {}),
          ...(target ? { target: { build: target, ticket: { source: 'fake', id: 'NODE' } } } : {}),
        },
      })
    }
    const completed = (slug: string) =>
      store.append(slug, {
        actor: DISPATCHER,
        type: 'build.completed',
        payload: { outcome: 'abandoned' },
      })
    for (let i = 0; i < 2 * history; i++) {
      await created(`old-${i}`)
      await completed(`old-${i}`)
    }
    await created(node, 'node')
    await store.append(node, {
      actor: DISPATCHER,
      type: 'optimization.objective-accepted',
      payload: {
        objective: commandObjective({
          budget: { maxAttempts: 100_000 },
          proposer: { concurrency },
        }),
        revision: 1,
        harnessPin: sha,
        specRev: 0,
      },
    })
    const propose = async (id: string) => {
      const ticket = await tickets.create({ title: id, body: 'Attempt' })
      await store.append(node, {
        actor: DISPATCHER,
        type: 'optimization.attempts-proposed',
        payload: {
          request: `r-${id}`,
          proposals: [{ id, ticket: ticket.ref, title: id, strategy: id }],
        },
      })
      return ticket.ref
    }
    const settle = (
      id: string,
      ticket: TicketRef,
      build: string,
      outcome: 'declined' | 'aborted',
    ) =>
      store.append(node, {
        actor: DISPATCHER,
        type: 'attempt.settled',
        payload: { attempt: { proposal: id, ticket, build }, outcome },
      })
    // Settled history, every ticket already moved.
    for (let i = 0; i < history; i++) {
      const ticket = await propose(`h${i}`)
      await settle(`h${i}`, ticket, `old-${i}`, 'declined')
      await store.append(node, {
        actor: DISPATCHER,
        type: 'attempt.ticket-rejected',
        payload: { proposal: `h${i}`, ticket, state: 'Rejected' },
      })
    }
    // Live: two settled attempts whose moves are pending (one build done, one
    // still cleaning up), and one in flight.
    const live: TicketRef[] = []
    for (let i = 0; i < concurrency; i++) {
      live.push(await propose(`p${i}`))
      await created(`attempt-${i}`, undefined, node, live[i])
    }
    await completed('attempt-0')
    await settle('p0', live[0]!, 'attempt-0', 'declined')
    await settle('p1', live[1]!, 'attempt-1', 'aborted')
    // A child holding an unsampled request whose baseline a later
    // `target.moved` superseded (stage 7).
    await created('stale-child', undefined, node)
    await store.append('stale-child', {
      actor: DISPATCHER,
      type: 'attempt.measurement-requested',
      payload: {
        id: 'stale',
        node,
        candidate: 'c'.repeat(40),
        baseline: sha,
        harnessPin: sha,
        revision: 1,
      },
    })
    await store.append('stale-child', {
      actor: DISPATCHER,
      type: 'target.moved',
      payload: { branch: `ab/${node}`, sha: 'd'.repeat(40) },
    })

    const forge = new FakeForge()
    const dispatcher = () =>
      new Dispatcher({
        store,
        tickets,
        workspaces: new FakeWorkspaceProvider({
          root: '/optimization-landing-budget',
          mode: 'logical',
          base: { source: 'remote', sha },
        }),
        forge,
        config,
        repo,
        exec: async () => ({ stdout: '', stderr: '', exitCode: 0 }),
        launchRunner: async () => {
          throw new Error('no launches in the optimization landing budget')
        },
        ids: sequentialIds(),
        clock: () => new Date('2026-11-18T00:00:00Z'),
      })
    const call = <T>(d: Dispatcher, name: string, ...args: unknown[]): Promise<T> =>
      (Reflect.get(d, name) as (...a: unknown[]) => Promise<T>).apply(d, args)
    const nodeState = async () => (await readBuildFacts(store, node)).value.state
    // Warm-up: each reduced key is computed once and saved.
    await nodeState()
    for (let i = 0; i < concurrency; i++) await readBuildFacts(store, `attempt-${i}`)
    await readBuildFacts(store, 'stale-child')
    await readBuildDigests(store, repo)
    const nodeRecord = (await store.getBuild(node))!
    const rows = memoryRepositoryReadCounter(store, repo)
    const requests = memoryStoreRequestCounter(store)
    const measured: Record<string, Record<string, number>[]> = {
      refused: [],
      gate: [],
      cleanup: [],
      superseded: [],
    }
    try {
      // 1. Nothing pending: zero requests.
      const idle = { ...(await nodeState()) }
      idle.optimization = { ...idle.optimization!, rejections: [] }
      requests.reset()
      expect(await call<boolean>(dispatcher(), 'sweepAttemptRejections', nodeRecord, idle)).toBe(
        false,
      )
      expect(requests.vector()).toEqual({})

      // 2. A refusing tracker: constant cost, bounded entries, no slot.
      const transition = tickets.transition.bind(tickets)
      tickets.transition = async () => {
        throw new Error('tracker refused the move')
      }
      for (let poll = 0; poll < 3; poll++) {
        const state = await nodeState()
        expect(state.optimization!.rejections.length).toBeLessThanOrEqual(concurrency)
        expect(optimizationAdmission(state.optimization!, new Date()).slots).toBe(0)
        rows.reset()
        requests.reset()
        await expect(
          call(dispatcher(), 'sweepAttemptRejections', nodeRecord, state),
        ).rejects.toThrow('tracker refused the move')
        const vector = requests.vector()
        expect(vector.listBuilds).toBeUndefined()
        expect(vector.getRepoBuildDigests).toBeUndefined()
        expect(rows.buildFactsCalls).toBeLessThanOrEqual(concurrency)
        expect(rows.buildRows).toBe(0)
        measured.refused!.push(vector)
      }
      expect(new Set(measured.refused!.map((v) => JSON.stringify(v))).size).toBe(1)

      // 3. The move succeeds: the done attempt's entry clears; the other waits
      // for its build to finish.
      tickets.transition = transition
      expect(
        await call<boolean>(dispatcher(), 'sweepAttemptRejections', nodeRecord, await nodeState()),
      ).toBe(true)
      let state = await nodeState()
      expect(state.optimization!.rejections.map((entry) => entry.proposal)).toEqual(['p1'])
      expect(optimizationAdmission(state.optimization!, new Date()).slots).toBe(1)
      expect((await tickets.get(live[0]!.id))?.state).toBe('Rejected')
      expect((await tickets.get(live[1]!.id))?.state).not.toBe('Rejected')

      // 4. The gate and its landing turn: attempt-2 has a known pair and
      // would request a measurement, but attempt-3, overtaken three times,
      // holds the turn. Zero event rows while unchanged, no listing or digest
      // read beyond the janitor's own, and one reduced read per in-flight
      // attempt plus the node.
      const turnTicket = await propose('p3')
      await created('attempt-3', undefined, node, turnTicket)
      for (let i = 0; i < 4; i++)
        await store.append('attempt-3', {
          actor: DISPATCHER,
          type: 'attempt.measurement-requested',
          payload: {
            id: `m${i}`,
            node,
            candidate: 'c'.repeat(40),
            baseline: String(i).repeat(40),
            harnessPin: sha,
            revision: 1,
          },
        })
      await store.append('attempt-2', {
        actor: KERNEL,
        type: 'workspace.provisioned',
        payload: {
          provider: 'fake',
          remote: false,
          ref: 'attempt-2',
          branch: 'ab/attempt-2',
          base: { source: 'remote', sha },
        },
      })
      await store.append('attempt-2', {
        actor: DISPATCHER,
        type: 'target.moved',
        payload: { branch: 'main', sha },
      })
      await store.append('attempt-2', {
        actor: DISPATCHER,
        type: 'pr.opened',
        payload: { pr: { number: 2, url: 'https://forge/2', headSha: 'b'.repeat(40) } },
      })
      await nodeState()
      for (const slug of ['attempt-2', 'attempt-3']) await readBuildFacts(store, slug)
      await readBuildDigests(store, repo)
      const record = (await store.getBuild('attempt-2'))!
      const tick = async () => {
        const d = dispatcher()
        // The landing gate must not discover the repository, even through
        // a cached view. Janitor now supplies only targeted entries.
        let listings = 0
        for (const name of ['listBuilds', 'getRepoBuildDigests'])
          Reflect.set(Reflect.get(d, 'store'), name, async () => {
            listings += 1
            return name === 'listBuilds' ? [] : new Map()
          })
        return { d, listings: () => listings }
      }
      await call((await tick()).d, 'landingVerdict', record, node)
      for (let poll = 0; poll < 3; poll++) {
        const { d, listings } = await tick()
        rows.reset()
        requests.reset()
        const verdict = await call<{ verdict: string }>(d, 'landingVerdict', record, node)
        expect(verdict.verdict).toBe('wait-turn')
        expect(listings()).toBe(0)
        expect(rows.buildRows).toBe(0)
        expect(rows.buildFactsCalls).toBeLessThanOrEqual(concurrency + 1)
        const vector = requests.vector()
        expect(vector.listBuilds).toBeUndefined()
        expect(vector.getRepoBuildDigests).toBeUndefined()
        measured.gate!.push(vector)
      }
      expect(new Set(measured.gate!.map((v) => JSON.stringify(v))).size).toBe(1)

      // 5. The node completes; its last pending move then clears it from the
      // work set, and a late settlement re-arms it incrementally.
      await completed(node)
      await completed('attempt-1')
      await call(dispatcher(), 'sweepAttemptRejections', nodeRecord, await nodeState())
      state = await nodeState()
      expect(state.optimization!.rejections).toEqual([])
      rows.reset()
      let digest = (await readBuildDigests(store, repo)).get(node)!
      expect(digest.terminal).toBe('done')
      expect(digest.rejectionsPending).toBeUndefined()
      expect(isWorkDigest(digest)).toBe(false)
      await settle('p2', live[2]!, 'attempt-2', 'aborted')
      rows.reset()
      digest = (await readBuildDigests(store, repo)).get(node)!
      expect(digest.rejectionsPending).toBe(true)
      expect(isWorkDigest(digest)).toBe(true)
      expect(rows.buildRowsBySlug.get(node)).toBe(1)
      expect(rows.buildRows).toBe(1)

      // 6. A declined attempt that published: its branch obligation is one
      // forge delete per poll while failing, with the same request vector
      // each poll and one failure fact per distinct error; then the delete
      // and the move clear it. No listing, digest or event-row read.
      const cleanupTicket = await propose('p4')
      await created('attempt-4', undefined, node, cleanupTicket)
      await completed('attempt-4')
      await store.append(node, {
        actor: DISPATCHER,
        type: 'attempt.settled',
        payload: {
          attempt: {
            proposal: 'p4',
            ticket: cleanupTicket,
            build: 'attempt-4',
            branch: 'ab/attempt-4',
          },
          outcome: 'declined',
        },
      })
      for (let poll = 0; poll < 3; poll++) forge.failNextDeleteBranch('forge refused the delete')
      const failures = async () =>
        (await store.getEvents(node)).filter((e) => e.type === 'attempt.branch-cleanup-failed')
      for (let poll = 0; poll < 3; poll++) {
        const current = await nodeState()
        rows.reset()
        requests.reset()
        await call(dispatcher(), 'sweepAttemptRejections', nodeRecord, current)
        const vector = requests.vector()
        expect(vector.listBuilds).toBeUndefined()
        expect(vector.getRepoBuildDigests).toBeUndefined()
        expect(rows.buildRows).toBe(0)
        expect(rows.buildFactsCalls).toBeLessThanOrEqual(concurrency)
        // The first poll records the failure; the next ones repeat only the delete.
        if (poll > 0) measured.cleanup!.push(vector)
      }
      expect(new Set(measured.cleanup!.map((v) => JSON.stringify(v))).size).toBe(1)
      expect(await failures()).toHaveLength(1)
      expect(forge.deleteBranchCalls.map((c) => c.branch)).toEqual(Array(3).fill('ab/attempt-4'))
      expect((await tickets.get(cleanupTicket.id))?.state).not.toBe('Rejected')
      await call(dispatcher(), 'sweepAttemptRejections', nodeRecord, await nodeState())
      state = await nodeState()
      expect(state.optimization!.rejections.map((entry) => entry.proposal)).toEqual(['p2'])
      expect((await tickets.get(cleanupTicket.id))?.state).toBe('Rejected')
      expect(forge.deleteBranchCalls.map((c) => c.branch)).toEqual(Array(4).fill('ab/attempt-4'))

      // 7. A superseded measurement request: capacity assembly from a fresh
      // dispatcher asks no slot for it, reads zero event rows and appends
      // nothing, at the same cost every poll.
      const staleLog = (await store.getEvents('stale-child')).length
      // Earlier stages changed other builds; one assembly advances their
      // saved values before nothing changes.
      await call(dispatcher(), 'capacityBuilds')
      for (let poll = 0; poll < 3; poll++) {
        const d = dispatcher()
        rows.reset()
        requests.reset()
        const builds = await call<CapacityBuild[]>(d, 'capacityBuilds')
        const child = builds.find((build) => build.record.slug === 'stale-child')!
        expect(child.state.attemptMeasurement?.observedHead).toBe('d'.repeat(40))
        expect(slotRequest(child, new Date('2026-11-18T00:00:00Z'))).toBeUndefined()
        expect(rows.buildRows).toBe(0)
        measured.superseded!.push({ ...requests.vector(), buildFacts: rows.buildFactsCalls })
      }
      expect(new Set(measured.superseded!.map((v) => JSON.stringify(v))).size).toBe(1)
      expect((await store.getEvents('stale-child')).length).toBe(staleLog)
    } finally {
      requests.restore()
    }
    vectors.push(measured)
    await store.close()
  }
  expect(vectors[1]).toEqual(vectors[0]!)
}

/** AUT-1245: a judge's atomic preference write is one served delegation read
 * and one conditional append per uncontended attempt, the same request vector
 * at 100 and 100,000 build events, and zero historical event rows once the
 * key's one-time reduction is saved. A refused retry costs one read and only
 * the new rows since the saved cursor. No path reads the log. */
export async function judgePreferenceReadBudget() {
  const { MemoryBuildStore } = await import('../store/memory')
  const { appendJudgePreference } = await import('../store/judge-authority')
  const { sampleBuildInput } = await import('../store/contract')
  const { agentActor } = await import('../events/envelope')
  const repo = 'acme/judge-budget'
  const build = 'judge-budget'
  const scope = { build, panel: 'panel-1', judge: 1, session: 's_judge' }
  const write = (preference: 'A' | 'B') => ({
    actor: agentActor('judge', scope.session),
    type: 'panel.preferred' as const,
    payload: {
      panel: scope.panel,
      judge: scope.judge,
      session: scope.session,
      preference,
      reason: 'A follows the rubric',
    },
  })
  const results: Array<{
    recorded: { vector: Record<string, number>; rows: number }
    refused: { vector: Record<string, number>; rows: number }
  }> = []
  for (const filler of [100, 100_000]) {
    const store = new MemoryBuildStore()
    await store.createBuild({ ...sampleBuildInput(build), repo })
    await store.ensureRepo(repo)
    await store.append(build, {
      actor: KERNEL,
      type: 'panel.started',
      payload: {
        panel: scope.panel,
        candidate: 'c'.repeat(40),
        baseline: 'b'.repeat(40),
        harnessPin: 'a'.repeat(40),
        purpose: 'clear prose',
        rubric: 'evals/rubric.md',
        harness: ['evals/**'],
        judges: 1,
      },
    })
    await store.append(build, {
      actor: KERNEL,
      type: 'panel.judge-started',
      payload: {
        panel: scope.panel,
        judge: scope.judge,
        session: scope.session,
        order: 'candidate-first',
        runner: 'scripted',
      },
    })
    for (let i = 0; i < filler; i++)
      await store.append(build, {
        actor: KERNEL,
        type: 'observation.recorded',
        payload: { id: `obs-${i}`, kind: 'followup', summary: `budget padding ${i}` },
      })
    // The one-time reduction of this (build, buildDelegation) key.
    await store.getReducerValue({ kind: 'build', slug: build }, { reducer: 'buildDelegation' })
    const rows = memoryRepositoryReadCounter(store, repo)
    const requests = memoryStoreRequestCounter(store)
    try {
      const measure = async (preference: 'A' | 'B') => {
        rows.reset()
        requests.reset()
        const result = await appendJudgePreference(store, scope, write(preference))
        return { result, vector: requests.vector(), rows: rows.buildRows }
      }
      const recorded = await measure('A')
      expect(recorded.result.kind).toBe('recorded')
      const refused = await measure('B')
      expect(refused.result).toEqual({
        kind: 'refused',
        reason: 'this judge already recorded its preference',
      })
      results.push({
        recorded: { vector: recorded.vector, rows: recorded.rows },
        refused: { vector: refused.vector, rows: refused.rows },
      })
    } finally {
      requests.restore()
    }
  }
  const [small, large] = results as [(typeof results)[0], (typeof results)[0]]
  expect(small.recorded.vector).toEqual({ appendIfCurrent: 1, getReducerValue: 1 })
  expect(small.refused.vector).toEqual({ getReducerValue: 1 })
  expect(small.recorded.rows).toBe(0)
  expect(small.refused.rows).toBeLessThanOrEqual(1)
  expect(large).toEqual(small)
  return { small, large }
}

/**
 * Panel progress selection (SPEC §15.5). For a panel node whose history is
 * 100 and 100,000 events of accepted attempts each measured for progress:
 *
 * 1. idle selection (`progressMeasurementDue`, `nodeMeasurementDue`, slot
 *    request, capacity and the engine decision) reads zero event rows with an
 *    identical request vector at both sizes;
 * 2. a new accepted settlement costs exactly its own node row, after which
 *    progress is due for its head, the node requests a runner and the engine
 *    decides `measure-progress`;
 * 3. the recorded progress costs its own row and clears the selection, and
 *    the landing gate holds (`wait-progress`) and then lands from the same
 *    digest with no extra reads.
 */
export async function panelProgressReadBudget(): Promise<void> {
  const { MemoryBuildStore } = await import('../store/memory')
  const { panelObjective } = await import('../kernel/generators/optimization-log')
  const { nodeMeasurementDue, progressMeasurementDue } = await import('../kernel/measurement')
  const { occupiesCapacity, slotRequest, strandedNodeWorkspace } = await import(
    '../kernel/dispatch-capacity'
  )
  const { landingMeasurementGate } = await import('../kernel/landing-measurement')
  const repo = '/budget/panel-progress'
  const node = 'panel-node'
  const sha = (n: number) => n.toString(16).padStart(40, '0')
  const now = new Date('2026-11-18T00:00:00Z')
  const config = parseConfig(
    '[tickets]\nsource="fake"\nreadyState="ready"\n[verify]\nsteps=[]\n[finalize]\nsteps=[]',
  )
  const ticket = (i: number) => ({ source: 'fake', id: `A-${i}` })
  const measured: {
    idle: Record<string, number>
    accepted: Record<string, number>
    rows: number[]
  }[] = []
  for (const events of [100, 100_000]) {
    const store = new MemoryBuildStore()
    await store.ensureRepo(repo)
    await store.createBuild({ slug: node, repo, branch: 'ab-node/panel-node' })
    await store.append(node, {
      actor: DISPATCHER,
      type: 'build.created',
      payload: { repo, ticket: { source: 'fake', id: 'NODE' }, baseBranch: 'main', kind: 'node' },
    })
    await store.append(node, {
      actor: DISPATCHER,
      type: 'optimization.objective-accepted',
      payload: {
        objective: { ...panelObjective(), budget: { maxAttempts: 1_000_000 } },
        revision: 1,
        harnessPin: sha(1),
        specRev: 0,
      },
    })
    await store.append(node, { actor: DISPATCHER, type: 'node.opened', payload: { sha: sha(1) } })
    await store.append(node, {
      actor: KERNEL,
      type: 'optimization.baseline-measured',
      payload: {
        revision: 1,
        head: sha(1),
        harnessPin: sha(1),
        samples: 5,
        median: 0.5,
        spread: 0,
      },
    })
    const accept = (i: number) =>
      store.append(node, {
        actor: DISPATCHER,
        type: 'attempt.settled',
        payload: {
          attempt: { proposal: `p${i}`, ticket: ticket(i) },
          outcome: 'accepted',
          measurement: { revision: 1, baseline: 0.5, candidate: 0.6, delta: 0.1 },
          head: sha(i + 2),
        },
      })
    const progress = (i: number) =>
      store.append(node, {
        actor: KERNEL,
        type: 'optimization.progress-measured',
        payload: { revision: 1, head: sha(i + 2), start: sha(1), winRate: 0.6, judges: 5 },
      })
    // Cycles of one proposal, its acceptance and its progress.
    const cycles = Math.floor((events - 4) / 3)
    for (let i = 0; i < cycles; i++) {
      await store.append(node, {
        actor: DISPATCHER,
        type: 'optimization.attempts-proposed',
        payload: {
          request: `r${i}`,
          proposals: [{ id: `p${i}`, ticket: ticket(i), title: `Attempt ${i}`, strategy: 's' }],
        },
      })
      await accept(i)
      await progress(i)
    }
    await store.append(node, {
      actor: DISPATCHER,
      type: 'optimization.attempts-proposed',
      payload: {
        request: 'r-next',
        proposals: [{ id: `p${cycles}`, ticket: ticket(cycles), title: 'Next', strategy: 's' }],
      },
    })
    const record = (await store.getBuild(node))!
    // Warm-up: the reduced key is computed once and saved.
    await readBuildFacts(store, node)
    const rows = memoryRepositoryReadCounter(store, repo)
    const requests = memoryStoreRequestCounter(store)
    const select = async () => {
      const facts = (await readBuildFacts(store, node)).value
      const build = { record, state: facts.state, workspace: false }
      return {
        due: progressMeasurementDue(facts.state),
        node: nodeMeasurementDue(facts.state),
        request: slotRequest(build, now),
        occupies: occupiesCapacity(build, now),
        decision: decideNextFromFacts(facts.state, facts.log, config),
        digest: facts.state.optimization!,
      }
    }
    const gate = (digest: Parameters<typeof landingMeasurementGate>[0]['digest']) =>
      landingMeasurementGate({
        digest,
        attempt: 'in-flight',
        lm: {
          request: {
            id: 'm',
            node,
            candidate: sha(0xfff),
            baseline: sha(0xffe),
            harnessPin: sha(1),
            revision: 1,
            seq: 1,
          },
          result: {
            request: 'm',
            candidate: sha(0xfff),
            baseline: sha(0xffe),
            harnessPin: sha(1),
            revision: 1,
            samples: 5,
            winRate: 0.9,
            delta: 0.4,
            decision: 'improved',
            seq: 2,
          },
          overtakes: 0,
        },
        candidate: sha(0xfff),
        nodeHead: sha(0xffe),
        self: 'attempt',
      })
    try {
      // 1. Idle selection: zero event rows, repeatedly.
      for (let repeat = 0; repeat < 5; repeat++) {
        const idle = await select()
        expect(idle.due).toBeUndefined()
        expect(idle.node).toBe(false)
        expect(idle.request).toBeUndefined()
        expect(idle.occupies).toBe(false)
        expect(idle.decision).toEqual({ kind: 'wait', reason: 'awaiting-pr' })
        expect(gate(idle.digest)).toBe('land')
      }
      expect(rows.buildRows).toBe(0)
      const idle = requests.vector()
      const rowCounts = [rows.buildRows]

      // 2. A new acceptance costs its own row and makes progress due.
      await accept(cycles)
      rows.reset()
      requests.reset()
      const due = await select()
      expect(rows.buildRows).toBe(1)
      rowCounts.push(rows.buildRows)
      expect(due.due).toEqual({
        revision: 1,
        head: sha(cycles + 2),
        start: sha(1),
        harnessPin: sha(1),
      })
      expect(due.node).toBe(true)
      expect(due.request).toBe('verification')
      expect(due.decision).toMatchObject({ kind: 'measure-progress', head: sha(cycles + 2) })
      // Proposer arbitration uses these same reduced facts, with no reads:
      // an unstarted request waits, an admitted session finishes, and neither
      // cleanup path can release a workspace still owed a panel.
      const facts = (await readBuildFacts(store, node)).value
      const state = structuredClone(facts.state)
      state.optimization!.proposal = {
        id: 'waiting',
        head: sha(cycles + 2),
        room: 1,
        requestedAt: now.toISOString(),
        round: 100,
      }
      const shared = { record, state, workspace: true }
      const before = requests.vector()
      for (let repeat = 0; repeat < 5; repeat++) {
        expect(slotRequest(shared, now)).toBe('verification')
        expect(decideNextFromFacts(state, facts.log, config).kind).toBe('measure-progress')
        expect(strandedNodeWorkspace(shared, now)).toBe(false)
        state.currentPhase = { phase: 'propose', round: 100, seq: state.lastSeq }
        expect(slotRequest(shared, now)).toBe('propose')
        expect(decideNextFromFacts(state, facts.log, config)).toMatchObject({
          kind: 'run-phase',
          phase: 'propose',
        })
        expect(strandedNodeWorkspace(shared, now)).toBe(false)
        delete state.currentPhase
      }
      expect(rows.buildRows).toBe(1)
      expect(gate(due.digest)).toBe('wait-progress')
      expect(requests.vector()).toEqual(before)
      const accepted = requests.vector()

      // 3. Recorded progress costs its own row and clears the selection.
      await progress(cycles)
      rows.reset()
      const cleared = await select()
      expect(rows.buildRows).toBe(1)
      expect(cleared.due).toBeUndefined()
      expect(cleared.node).toBe(false)
      expect(gate(cleared.digest)).toBe('land')
      rows.reset()
      await select()
      expect(rows.buildRows).toBe(0)
      rowCounts.push(rows.buildRows)
      measured.push({ idle, accepted, rows: rowCounts })
    } finally {
      requests.restore()
    }
  }
  expect(measured[1]).toEqual(measured[0])
}

/** What one pass of check verification cost a leaf build. */
export interface VerifyCheckBaseCosts {
  /** Store calls per method across the check runs. */
  calls: Record<string, number>
  /** Event rows the store returned, and how many of them predate the runs. */
  rows: number
  historicalRows: number
  /** Keyed reads of the standalone verify diff base selector. */
  verifyDiffBaseReads: number
  /** The `AB_VERIFY_BASE` each check command received, in launch order;
   * null when the runner did not pass the key, so an inherited value leaks. */
  bases: (string | undefined | null)[]
  /** Node mode: whether the running check's signal was aborted. */
  aborted?: boolean
}

/**
 * Check verification hands every command the verify diff base from the build
 * facts the runner already reads. A leaf build carries `length` events of
 * history, rich in `restack.*` and `phase.failed` facts that move or neighbour
 * the base; its saved values are warmed once, then one unconditional check,
 * one conditional check and both members of a staged pair (the stage's
 * per-member resolve-then-run) execute against a scripted shell. The costs
 * must be identical at any history length. `provisioned: false` omits the
 * workspace fact, so the build has no base, and runs only the unconditional
 * check (a conditional one requires a base).
 *
 * `node` runs one check of a node's prepared verification cycle under an
 * attached runner, firing `beats` live heartbeats while the command runs, so
 * the landing interruption (a lapsed beat during a node check) is proved to
 * add no subscription and no reads while the lease stays live.
 */
export async function verifyCheckBaseReadBudget(opts: {
  length: number
  provisioned?: boolean
  node?: { beats: number }
}): Promise<VerifyCheckBaseCosts> {
  const { MemoryBuildStore } = await import('../store/memory')
  const { BuildRunner } = await import('../processes/build-runner')
  const { readBuildFacts, readPhaseFailures } = await import('../store/reduced-reads')
  const { steppingClock } = await import('./fixed')
  const slug = 'verify-base'
  const base = 'b'.repeat(40)
  const store = new MemoryBuildStore()
  await store.createBuild({ slug, repo: 'repo', branch: `ab/${slug}` })
  const config = parseConfig(
    '[tickets]\nsource = "file"\nreadyState = "ready"\n\n[roles.default]\nruntime = "scripted"\n',
  )
  const nodeHead = 'c'.repeat(40)
  await store.append(slug, {
    actor: DISPATCHER,
    type: 'build.created',
    payload: {
      ticket: { source: 'file', id: 'T-1' },
      repo: 'repo',
      baseBranch: 'main',
      ...(opts.node ? { kind: 'node' as const } : {}),
    },
  })
  if (opts.node) {
    const { integrationConfig } = await import('../kernel/integration-state')
    await store.append(slug, { actor: DISPATCHER, type: 'node.opened', payload: { sha: base } })
    await store.append(slug, {
      actor: DISPATCHER,
      type: 'node.compared',
      payload: { parentSha: base, headSha: nodeHead, ahead: 1 },
    })
    await store.append(slug, {
      actor: DISPATCHER,
      type: 'integration.observed',
      payload: { openChildren: [], diagnostics: [], contributions: ['child'] },
    })
    await store.append(slug, {
      actor: DISPATCHER,
      type: 'integration.prepared',
      payload: { id: 'cycle', parent: base, head: nodeHead, config: integrationConfig(config) },
    })
  }
  if (opts.provisioned !== false)
    await store.append(slug, {
      actor: DISPATCHER,
      type: 'workspace.provisioned',
      payload: {
        provider: 'fake',
        ref: 'ws',
        branch: `ab/${slug}`,
        base: { source: 'remote', sha: 'a'.repeat(40) },
      },
    })
  // One validated append of each history fact, copied in rotation.
  const templates = [
    // A node's history has no leaf restack facts.
    ...(opts.node
      ? []
      : [
          await store.append(slug, {
            actor: KERNEL,
            type: 'restack.advanced',
            payload: {
              trigger: 'wait-resume',
              cycle: 1,
              observation: 1,
              branch: `ab/${slug}`,
              from: 'a'.repeat(40),
              to: base,
            },
          }),
        ]),
    await store.append(slug, {
      actor: KERNEL,
      type: 'phase.failed',
      payload: { phase: 'implement', round: 1, attempt: 1, error: 'transient', willRetry: true },
    }),
    await store.append(slug, {
      actor: humanActor('budget'),
      type: 'build.auto-merge-cancelled',
      payload: {},
    }),
  ]
  const events = buildEventRows(store, slug)
  while (events.length < opts.length)
    events.push({
      ...templates[events.length % templates.length]!,
      seq: events.length + 1,
    } as (typeof events)[number])
  const bases: (string | undefined | null)[] = []
  let beat: (() => void) | undefined
  let aborted = false
  const exec: Exec = async (cmd, execOpts) => {
    if (cmd[0] === 'sh') {
      bases.push(
        execOpts.env && 'AB_VERIFY_BASE' in execOpts.env ? execOpts.env.AB_VERIFY_BASE : null,
      )
      // Live beats while the command runs; each settles before the next.
      for (let i = 0; i < (opts.node?.beats ?? 0); i++) {
        beat!()
        for (let turn = 0; turn < 10; turn++) await Promise.resolve()
      }
      aborted = execOpts.signal?.aborted ?? false
      return { stdout: '', stderr: '', exitCode: 0 }
    }
    if (opts.node && cmd[0] === 'git' && cmd[1] === 'rev-parse' && cmd.includes('HEAD'))
      return { stdout: `${nodeHead}\n`, stderr: '', exitCode: 0 }
    if (cmd[0] === 'git' && cmd[1] === 'diff')
      return { stdout: 'src/changed.ts\0', stderr: '', exitCode: 0 }
    return { stdout: '', stderr: '', exitCode: 0 }
  }
  const runner = new BuildRunner({
    store: store.scopeBuild(slug),
    config,
    runtimes: {
      scripted: {
        runner: new ScriptedAgentRunner({ script: () => defaultTurnResult() }),
        servesModels: [''],
      },
    },
    workspacePath: '/ws',
    branch: `ab/${slug}`,
    slug,
    exec,
    forge: new FakeForge(),
    ids: sequentialIds(),
    clock: steppingClock(),
    instance: 'runner-1',
    host: 'test',
    runtimeIdentity: {
      version: '0.0.0-test',
      commit: 'unknown',
      source: { kind: 'package', location: '/autobuild' },
    },
    opts: {
      scheduleHeartbeat: (fn) => {
        beat = fn
        return () => {
          beat = undefined
        }
      },
    },
  })
  type Check = { kind: 'run-check'; step: string; command: string; attempt: number }
  const internals = runner as unknown as {
    stopHeartbeat(): void
    runCheck(decision: Check): Promise<void>
    evaluateVerify(decision: unknown): Promise<void>
    resolveVerify(decision: unknown): Promise<Check>
  }
  const check = (step: string): Check => ({ kind: 'run-check', step, command: step, attempt: 1 })
  const conditional = (step: string) => ({
    kind: 'evaluate-verify',
    step,
    attempt: 1,
    paths: ['src/**'],
    action: check(step),
  })
  const steps = ['unit', 'dashboard', 'lint', 'docs']
  // A node check runs under an attached runner, whose heartbeat is armed.
  if (opts.node) await runner.attach()
  // Warm every saved value the runs read: computed once per key, then served.
  await readBuildFacts(store, slug)
  for (const step of steps) await readPhaseFailures(store, slug, `verify:${step}`, 1)
  const boundary = events.at(-1)!.seq
  let verifyDiffBaseReads = 0
  const getReducerValue = store.getReducerValue.bind(store)
  store.getReducerValue = (async (...args: Parameters<typeof getReducerValue>) => {
    if (args[1].reducer === 'verifyDiffBaseValue') verifyDiffBaseReads += 1
    return getReducerValue(...args)
  }) as typeof store.getReducerValue
  const metrics = await measureStoreReads(store, async () => {
    await internals.runCheck(check('unit'))
    if (opts.provisioned === false || opts.node) return
    await internals.evaluateVerify(conditional('dashboard'))
    // A stage resolves each member, then runs the resolved check.
    const members = await Promise.all([
      internals.resolveVerify(conditional('lint')),
      Promise.resolve(check('docs')),
    ])
    await Promise.all(members.map((member) => internals.runCheck(member)))
  })
  Reflect.deleteProperty(store, 'getReducerValue')
  internals.stopHeartbeat()
  return {
    calls: metrics.calls,
    rows: metrics.rows,
    historicalRows: metrics.read.filter((row) => row.seq <= boundary).length,
    verifyDiffBaseReads,
    bases,
    ...(opts.node ? { aborted } : {}),
  }
}

/** Operator single-ticket start requests (AUT-1293) cost nothing while none
 * is pending and one targeted `get` per pending request per tick otherwise,
 * independent of journal length and of how many unrelated builds are active.
 * Two identical worlds tick in lockstep with intake off, one with a request,
 * so the difference is exactly the start stage's cost. Hosted builds' canonical
 * identities are projected once per build, durably: a fresh dispatcher and a
 * later request resolve none again. Returns the steady per-tick difference. */
export async function ticketStartReadBudget(): Promise<{
  gets: number
  calls: Record<string, number>
  rows: number
  repoRows: number
}> {
  // While a request waits at full capacity, or is admitted, capacity comes
  // from named slot candidates. Lazy refresh does not preload those builds;
  // the pending world's extra reads are pinned to that candidate set.
  const { MemoryBuildStore } = await import('../store/memory')
  const { CONFORMING_BODY } = await import('../scenarios/harness')
  const { requestTicketStart } = await import('../operator/ticket-start')
  const sha = 'a'.repeat(40)
  type Source = import('../ports/types').TicketSource
  type Run = { gets: number; calls: Record<string, number>; rows: number; repoRows: number }
  const results = new Map<string, Run[]>()
  const open = async (
    builds: number,
    history: number,
    capacity: number,
    label: string,
    /** AB-0 waits on a blocker whose dependency read fails. */
    blocked = false,
    /** Further ready tickets, as `[id, level]`. */
    extra: readonly (readonly [string, import('../ports/types').TicketPriority])[] = [],
  ) => {
    let now = 1_800_000_000_000
    const clock = () => new Date(now)
    const store = new MemoryBuildStore({ clock })
    const repo = `https://github.com/budget/ticket-start-${label}-${builds}-${history}`
    await store.ensureRepo(repo)
    for (let i = 0; i < history; i++)
      await store.appendRepo(repo, {
        actor: humanActor('budget'),
        type: 'dispatcher.intake-set',
        payload: { enabled: false },
      })
    const ticket = (id: string): import('../ports/types').Ticket => ({
      revision: 'budget',
      ref: { source: 'hosted', id },
      title: id,
      body: CONFORMING_BODY,
      state: 'ready',
      resolved: false,
      labels: [],
    })
    const fake = new FakeTicketSource(
      [
        { ...ticket('AB-0'), ...(blocked ? { blockedBy: ['AB-B'] } : {}) },
        { ...ticket('AB-W'), state: 'doing' },
        ticket('AB-S'),
        ...Array.from({ length: builds }, (_, i) => ticket(`AB-${i + 1}`)),
        ...extra.map(([id, level]) => ({
          ...ticket(id),
          ...(level === 'normal' ? {} : { priority: level }),
        })),
      ],
      { doneState: 'done' },
    )
    const gets: string[] = []
    const claims: string[] = []
    const launches: string[] = []
    const listings = { count: 0 }
    // A hosted-named source whose `get` also resolves legacy `ticket-<n>` aliases.
    const tickets = new Proxy(fake, {
      get(target, key) {
        if (key === 'name') return 'hosted'
        // Hosted sources own their assets; the memory store stands in.
        if (key === 'assets') return store
        if (key === 'get')
          return (id: string) => {
            gets.push(id)
            return target.get(id.replace(/^ticket-/, 'AB-'))
          }
        if (key === 'claim')
          return (id: string) => {
            claims.push(id)
            return target.claim(id)
          }
        if (key === 'listReady')
          return (...args: Parameters<typeof target.listReady>) => {
            listings.count += 1
            return target.listReady(...args)
          }
        if (key === 'dependencyStates' && blocked)
          return async () => {
            throw new Error('dependency read failed')
          }
        return Reflect.get(target, key, target)
      },
    }) as unknown as Source
    // Unrelated active builds: legacy aliases and readable ids in mixed case.
    // Each runs under an attached runner's live lease, so it holds its slot
    // for the whole budget: a build blocked by a failed dispatch boundary
    // would hold none (SPEC §12 "What holds a slot").
    for (let i = 1; i <= builds; i++) {
      const ref = { source: 'hosted', id: i % 2 ? `ticket-${i}` : `ab-${i}` }
      await store.createBuild({
        slug: `active-${i}`,
        repo,
        ticket: ref,
        branch: `ab/active-${i}`,
        created: {
          actor: DISPATCHER,
          type: 'build.created',
          payload: { ticket: ref, repo, baseBranch: 'main' },
        },
      })
      await store.append(`active-${i}`, {
        actor: KERNEL,
        type: 'runner.attached',
        payload: { instance: `runner-active-${i}`, host: 'budget' },
      })
      await store.claimLease(`active-${i}`, `runner-active-${i}`, 365 * 24 * 3_600_000)
    }
    // Unrelated builds this runtime defers for a newer writer's decisive
    // fact, one per five active builds: they hold slots and their deferral
    // check reads them on every tick, so capacity must serve that read.
    const { newerFact, seedNewerMemoryFact } = await import('./newer-writer')
    const deferred = Math.ceil(builds / 5)
    for (let i = 1; i <= deferred; i++) {
      const slug = `deferred-${i}`
      const ref = { source: 'fake', id: `DEFERRED-${i}` }
      await store.createBuild({
        slug,
        repo,
        ticket: ref,
        branch: `ab/${slug}`,
        created: {
          actor: DISPATCHER,
          type: 'build.created',
          payload: { ticket: ref, repo, baseBranch: 'main' },
        },
      })
      const seq = (await store.getEvents(slug)).length + 1
      seedNewerMemoryFact(store, newerFact(seq, 'decisive', slug))
    }
    // The default scan cadence: each tick advances the clock past it.
    const config = parseConfig(
      `capacity = ${capacity + deferred}\n[tickets]\nsource = "hosted"\nteamKey = "ENG"\n[verify]\nsteps = []\n[finalize]\nsteps = []\n`,
    )
    const dispatcher = () => {
      const forge = new FakeForge()
      forge.seedBranch('main', sha)
      return new Dispatcher({
        store,
        tickets,
        workspaces: new FakeWorkspaceProvider({
          root: '/ticket-start-budget',
          mode: 'logical',
          base: { source: 'remote', sha },
        }),
        forge,
        config,
        repo,
        exec: async () => ({ stdout: `${sha}\trefs/heads/main\n`, stderr: '', exitCode: 0 }),
        launchRunner: async (slug: string) => {
          launches.push(slug)
          return 'scheduled' as const
        },
        ids: sequentialIds(),
        clock,
      })
    }
    // The one serialized reduction per key happens before the measured ticks.
    await readRepositoryFacts(store, repo)
    await readBuildDigests(store, repo)
    let current = dispatcher()
    return {
      store,
      repo,
      /** Each deferred build recorded its deferral once and never ran. */
      deferredHeld: async () => {
        for (let i = 1; i <= deferred; i++) {
          const events = await store.getEvents(`deferred-${i}`)
          expect(events.filter((e) => e.type === 'build.compatibility-deferred')).toHaveLength(1)
        }
        expect(launches.filter((slug) => slug.startsWith('deferred-'))).toEqual([])
      },
      gets,
      claims,
      tickets,
      fresh: () => {
        current = dispatcher()
      },
      tick: async (acceptNewWork = false) => {
        now += 60_000
        gets.length = 0
        listings.count = 0
        const before = (await store.getRepoEvents(repo)).length
        const metrics = await measureStoreReads(store, async () => {
          await current.tick({ acceptNewWork })
        })
        // The dispatcher's own pass state (#1493) is not a start or
        // projection write.
        const appended = (await store.getRepoEvents(repo))
          .slice(before)
          .filter((event) => event.type !== 'dispatcher.pass-state')
        return {
          gets: [...gets],
          listReady: listings.count,
          calls: metrics.calls,
          rows: metrics.rows,
          repoRows: metrics.repoRows,
          appended,
        }
      },
    }
  }
  const difference = (a: Record<string, number>, b: Record<string, number>) => {
    const out: Record<string, number> = {}
    for (const key of new Set([...Object.keys(a), ...Object.keys(b)])) {
      const delta = (a[key] ?? 0) - (b[key] ?? 0)
      if (delta !== 0) out[key] = delta
    }
    return out
  }
  /** Source reads the pending world made beyond the lockstep control's. */
  const subtract = (measured: readonly string[], base: readonly string[]) => {
    const extra = [...measured]
    for (const id of base) {
      const index = extra.indexOf(id)
      expect(index).toBeGreaterThanOrEqual(0)
      extra.splice(index, 1)
    }
    return extra
  }
  // Two ticket identity probes plus one slot-candidate query (#1511).
  const REQUEST_LOOKUP = { listWorkBuilds: 3 }
  // Lazy epochs no longer preload active slot candidates. A pending start
  // resolves exactly those identities, once each, beyond the idle control.
  const capacityReads = (builds: number) =>
    Object.fromEntries(
      ['getBuild', 'getReducerValue', 'readValue', 'snapshot', 'state'].map((key) => [
        key,
        builds + Math.ceil(builds / 5),
      ]),
    )
  const withoutCapacityReads = (calls: Record<string, number>, builds: number) => {
    const extra = difference(calls, capacityReads(builds))
    // Deferred candidates may need another compatibility value, plus one
    // repository value after pass-state persistence. Neither replays events.
    for (const key of ['getReducerValue', 'readValue', 'state']) {
      expect(extra[key] ?? 0).toBeGreaterThanOrEqual(0)
      expect(extra[key] ?? 0).toBeLessThanOrEqual(Math.ceil(builds / 5) + 1)
      delete extra[key]
    }
    expect(extra.snapshotTail ?? 0).toBeGreaterThanOrEqual(0)
    expect(extra.snapshotTail ?? 0).toBeLessThanOrEqual(builds + 2 * Math.ceil(builds / 5))
    delete extra.snapshotTail
    expect(extra.putSnapshot ?? 0).toBeGreaterThanOrEqual(0)
    expect(extra.putSnapshot ?? 0).toBeLessThanOrEqual(1)
    delete extra.putSnapshot
    return extra
  }
  // History length at a small fleet, fleet size at a short history.
  for (const [builds, history] of [
    [5, 100],
    [5, 5_000],
    [20, 100],
  ] as const) {
    // Full capacity: the request waits for a slot.
    const control = await open(builds, history, builds, 'control')
    const pending = await open(builds, history, builds, 'pending')
    // The operator invocation: one get, one reduced value, at most one append.
    pending.gets.length = 0
    const invocation = await measureStoreReads(pending.store, async () => {
      await requestTicketStart({
        store: pending.store,
        repo: pending.repo,
        source: pending.tickets,
        id: 'AB-0',
        user: 'budget',
      })
    })
    expect(pending.gets).toEqual(['AB-0'])
    expect(invocation.calls.getReducerValue).toBe(1)
    expect(invocation.calls.appendRepo).toBe(1)
    expect(invocation.calls.getRepoEvents).toBeUndefined()
    expect(invocation.calls.listBuilds).toBeUndefined()
    // Projection (#1520): each build's janitor visit projects its identity,
    // at most 16 reads per tick and each build once in total, in both worlds
    // alike: the pending request adds only its own read.
    const projectionTicks = Math.ceil(builds / 16)
    const resolved: string[] = []
    for (let tick = 0; tick < projectionTicks; tick++) {
      const base = await control.tick()
      const measured = await pending.tick()
      expect(subtract(measured.gets, base.gets)).toEqual(['AB-0'])
      expect(measured.appended.map((event) => event.type)).toEqual(['ticket.identity-recorded'])
      const identities = measured.appended.flatMap((event) =>
        event.type === 'ticket.identity-recorded' ? event.payload.identities : [],
      )
      expect(identities.length).toBeLessThanOrEqual(16)
      resolved.push(...identities.map(({ recorded }) => recorded))
    }
    const recorded = Array.from({ length: builds }, (_, i) =>
      (i + 1) % 2 ? `ticket-${i + 1}` : `ab-${i + 1}`,
    )
    expect(resolved.sort()).toEqual(recorded.sort())
    // Steady state: one get per tick, no identity read, no write, no claim.
    for (const fresh of [false, true]) {
      if (fresh) {
        control.fresh()
        pending.fresh()
      }
      // Capacity is measured from the facts the tick's own stages read, so
      // even a fresh process's first waiting tick reads no build the control
      // does not.
      for (let i = 0; i < (fresh ? 1 : 2); i++) {
        const base = await control.tick()
        const measured = await pending.tick()
        expect(measured.rows - base.rows).toBe(0)
        // Only journal snapshot maintenance may differ while the journals'
        // lengths differ; no served value or event read is extra. The
        // measurement lists its slot candidates once (#1511).
        const {
          putSnapshot: _put,
          snapshotTail: _tail,
          ...reads
        } = difference(measured.calls, base.calls)
        // The request's own lookup (#1520): one indexed `{ticket}` query per
        // candidate ref (its id and the `database` alias), whatever the
        // fleet size; no build matches, so no record is read.
        expect(withoutCapacityReads(reads, builds)).toEqual(REQUEST_LOOKUP)
      }
      // Each tick advances the clock past the default scan interval, so
      // nothing the stage serves expires with time.
      let calls: Record<string, number> = {}
      let rows = 0
      let repoRows = 0
      let extra: string[] = []
      for (let i = 0; i < 2; i++) {
        const base = await control.tick()
        const measured = await pending.tick()
        extra = subtract(measured.gets, base.gets)
        expect(extra).toEqual(['AB-0'])
        expect(measured.appended).toEqual([])
        expect(pending.claims).toEqual([])
        // The pending world reads no build facts the control does not.
        rows = measured.rows - base.rows
        repoRows = measured.repoRows - base.repoRows
        expect(rows).toBe(0)
        expect(repoRows).toBeLessThanOrEqual(projectionTicks + 1)
        calls = difference(measured.calls, base.calls)
        for (const replay of ['getEvents', 'getRepoEvents', 'getBuildEventPage'])
          expect(calls[replay]).toBeUndefined()
        expect(withoutCapacityReads(calls, builds)).toEqual(REQUEST_LOOKUP)
      }
      const key = `${builds}:${fresh}`
      const run = { gets: extra.length, calls: withoutCapacityReads(calls, builds), rows, repoRows }
      results.set(key, [...(results.get(key) ?? []), run])
    }
    await pending.deferredHeld()
    // Cancelling ends the request; the tick after it settles nothing.
    await pending.store.appendRepo(pending.repo, {
      actor: humanActor('budget'),
      type: 'ticket.start-cancelled',
      payload: {
        request: (await readRepositoryFacts(pending.store, pending.repo)).value.ticketStarts
          .pending['hosted:AB-0']!.seq,
        ticket: { source: 'hosted', id: 'AB-0' },
      },
    })
    await control.tick()
    await pending.tick()
    // No request pending: the stage reads nothing, not even identities.
    const base = await control.tick()
    const idle = await pending.tick()
    expect(idle.gets).toEqual(base.gets)
    expect(difference(idle.calls, base.calls)).toEqual({})
    expect(idle.appended).toEqual([])
    await control.store.close()
    await pending.store.close()
  }
  // Identical at every history length; source reads and requests beyond
  // the named capacity budget are identical at every build count.
  for (const runs of results.values()) for (const run of runs) expect(run).toEqual(runs[0]!)
  const baseline = results.get('5:false')![0]!
  for (const runs of results.values()) {
    expect(runs[0]!.gets).toBe(baseline.gets)
    expect(runs[0]!.calls).toEqual(baseline.calls)
  }

  // A free slot: a wait the slot cannot end (a failed dependency read),
  // repeated on a warm and on a fresh process, then an admission. Each costs
  // the same beyond the lockstep control and named capacity reads at every fleet size.
  const admissions = new Map<number, Record<string, number>[]>()
  for (const builds of [5, 20]) {
    const control = await open(builds, 100, builds + 1, 'admission-control')
    const world = await open(builds, 100, builds + 1, 'admission', true)
    const start = (id: string) =>
      requestTicketStart({
        store: world.store,
        repo: world.repo,
        source: world.tickets,
        id,
        user: 'budget',
      })
    // `active-1` records the legacy alias `ticket-1` of AB-1, which is
    // Ready: its request matches through the identity projection and is
    // never claimed. AB-W is not ready, so its request waits until the
    // projection is complete, then settles.
    await start('AB-1')
    await start('AB-W')
    const projection = Math.ceil(builds / 16)
    const settled: unknown[] = []
    for (let tick = 0; tick < projection; tick++) {
      await control.tick()
      const measured = await world.tick()
      expect(measured.appended[0]?.type).toBe('ticket.identity-recorded')
      settled.push(
        ...measured.appended
          .filter((event) => event.type === 'ticket.start-settled')
          .map((event) => event.payload),
      )
    }
    expect(settled).toEqual([
      expect.objectContaining({ outcome: 'already-building', slug: 'active-1' }),
      expect.objectContaining({ outcome: 'not-ready' }),
    ])
    // Settle both worlds' relaunches before measuring.
    for (let tick = 0; tick < 2; tick++) {
      await control.tick()
      await world.tick()
    }
    const measure = async (fresh: boolean) => {
      if (fresh) {
        control.fresh()
        world.fresh()
      }
      const base = await control.tick()
      const measured = await world.tick()
      expect(measured.rows - base.rows).toBe(0)
      const {
        putSnapshot: _put,
        snapshotTail: _tail,
        ...calls
      } = difference(measured.calls, base.calls)
      for (const replay of ['getEvents', 'getRepoEvents', 'getBuildEventPage'])
        expect(calls[replay]).toBeUndefined()
      return {
        calls: difference(difference(calls, capacityReads(builds)), {
          getReducerValue: Math.ceil(builds / 5),
          readValue: Math.ceil(builds / 5),
          state: Math.ceil(builds / 5),
        }),
        settled: measured.appended
          .filter((event) => event.type === 'ticket.start-settled')
          .map((event) => event.payload as { outcome: string; ticket: { id: string } }),
      }
    }
    // AB-0's blocker read fails: the request stays pending, unclaimed.
    await start('AB-0')
    const waits = []
    for (const fresh of [false, false, true]) {
      const wait = await measure(fresh)
      expect(wait.settled).toEqual([])
      waits.push(wait.calls)
    }
    expect(world.claims).toEqual([])
    for (const wait of waits) expect(wait).toEqual(waits[0]!)
    // AB-S takes the free slot beside the still-waiting AB-0.
    await start('AB-S')
    const admitted = await measure(false)
    expect(admitted.settled).toEqual([
      expect.objectContaining({ outcome: 'started', ticket: { source: 'hosted', id: 'AB-S' } }),
    ])
    expect(world.claims).toEqual(['AB-S'])
    await world.deferredHeld()
    admissions.set(builds, [waits[0]!, admitted.calls])
    await control.store.close()
    await world.store.close()
  }
  // After accounting for named capacity/compatibility reads, admission's
  // remaining requests are identical at 5 and at 20 active builds.
  expect(admissions.get(20)).toEqual(admissions.get(5))

  // Priority tiers at full capacity: a normal request is read only by the
  // post-dispatch pass, once per tick; re-requesting another priority is one
  // append; a manual request with intake on forces no ready listing. Each is
  // identical at a short and a long history.
  const tiers = new Map<number, Record<string, number>[]>()
  for (const history of [100, 5_000]) {
    const control = await open(5, history, 5, 'tiers-control')
    const world = await open(5, history, 5, 'tiers')
    const request = (priority: 'manual' | 'urgent' | 'normal') =>
      requestTicketStart({
        store: world.store,
        repo: world.repo,
        source: world.tickets,
        id: 'AB-0',
        user: 'budget',
        priority,
      })
    const steady = async (acceptNewWork = false) => {
      const base = await control.tick(acceptNewWork)
      const measured = await world.tick(acceptNewWork)
      expect(subtract(measured.gets, base.gets)).toEqual(['AB-0'])
      expect(measured.listReady).toBe(base.listReady)
      expect(measured.rows - base.rows).toBe(0)
      // With intake on, both worlds record the same ordinary scan.
      const types = (events: { type: string }[]) => events.map((event) => event.type)
      expect(types(measured.appended)).toEqual(types(base.appended))
      // Snapshot upkeep after the request's own append is not a read.
      const {
        putSnapshot: _put,
        snapshotTail: _tail,
        ...calls
      } = difference(measured.calls, base.calls)
      for (const replay of ['getEvents', 'getRepoEvents', 'getBuildEventPage'])
        expect(calls[replay]).toBeUndefined()
      return calls
    }
    await request('normal')
    // The identity projection ticks first in both worlds.
    await control.tick()
    await world.tick()
    const normal = await steady()
    world.gets.length = 0
    const update = await measureStoreReads(world.store, async () => {
      expect(await request('urgent')).toMatchObject({ updated: true })
    })
    expect(world.gets).toEqual(['AB-0'])
    expect(update.calls.appendRepo).toBe(1)
    expect(update.calls.getReducerValue).toBe(1)
    const urgent = await steady()
    await request('manual')
    const manual = await steady(true)
    expect(world.claims).toEqual([])
    tiers.set(history, [normal, urgent, manual])
    await control.store.close()
    await world.store.close()
  }
  expect(tiers.get(5_000)).toEqual(tiers.get(100))
  for (const calls of tiers.get(100)!)
    expect(withoutCapacityReads(calls, 5)).toEqual(REQUEST_LOOKUP)

  // More start requests than one tick evaluates, beside ready tickets at
  // every level, with free slots for all of them. Intake runs a late pass
  // before each level's first ready ticket, yet a tick evaluates at most eight
  // early-tier and eight late-tier requests; a request left unevaluated stays
  // ahead of ready tickets at its level and below until a later scan.
  const ids = (tier: string, from: number, to: number) =>
    Array.from({ length: to - from + 1 }, (_, i) => `R-${tier}-${from + i}`)
  const requested = [
    ...ids('urgent', 1, 8).map((id) => [id, 'urgent'] as const),
    ...(['high', 'normal', 'low'] as const).flatMap((tier) =>
      ids(tier, 1, 9).map((id) => [id, tier] as const),
    ),
  ]
  for (const history of [100, 5_000]) {
    const world = await open(0, history, 64, 'levels', false, [
      ...requested.map(([id]) => [id, 'normal'] as const),
      ['RU', 'urgent'],
      ['RH', 'high'],
      ['RL', 'low'],
    ])
    for (const [id, tier] of requested)
      await requestTicketStart({
        store: world.store,
        repo: world.repo,
        source: world.tickets,
        id,
        user: 'budget',
        priority: tier,
      })
    // The first tick, before any build exists whose identity a later tick
    // projects: a started request's claim reads its ticket again, so count
    // each evaluated request once.
    const measured = await world.tick(true)
    expect([...new Set(measured.gets.filter((id) => id.startsWith('R-')))]).toEqual([
      ...ids('urgent', 1, 8),
      ...ids('high', 1, 8),
    ])
    // R-high-9 was not evaluated: RH and every lower ready ticket wait.
    expect(world.claims).toEqual([...ids('urgent', 1, 8), 'RU', ...ids('high', 1, 8)])
    world.claims.length = 0
    await world.tick(true)
    // R-normal-8 and R-normal-9 were not evaluated: normal and low wait.
    expect(world.claims).toEqual(['R-high-9', 'RH', ...ids('normal', 1, 7)])
    await world.store.close()
  }
  return baseline
}

/** `sandbox.status` is a recurring poll (#1223): pad the repository journal
 * with `history` unrelated facts, open a ready memory sandbox, warm one status
 * call, then measure a second. The call vector and rows must not depend on
 * `history`, the repeat over an unchanged journal reads zero event rows, and
 * status writes nothing. */
/** `sandbox.status`'s store cost over `history` unrelated repository facts.
 * The default measures a steady poll after the outcome was journaled. With
 * `settle: 'lost'` the attempt's own settle handler never fires (its
 * `settled` promise never resolves, as when the serving process froze), so
 * the first measured status is the one that records the outcome through the
 * compare-and-append, `next` the poll after it (which folds that one fact
 * into the saved value) and `steady` the poll after that. */
export async function operatorSandboxStatusReadBudget(opts: { history: number; settle?: 'lost' }) {
  const { MemoryBuildStore } = await import('../store/memory')
  const { createOperatorSandboxService } = await import('../operator/sandbox')
  const { memoryOperatorSandbox } = await import('./memory-operator-sandbox')
  const repo = 'https://github.com/example/sandbox-status-budget'
  const store = new MemoryBuildStore()
  await store.ensureRepo(repo)
  for (let i = 0; i < opts.history; i++) {
    await store.appendRepo(repo, {
      actor: humanActor('human'),
      type: 'dispatcher.intake-set',
      payload: { enabled: i % 2 === 0 },
    })
  }
  const lost = opts.settle === 'lost'
  const sandbox = memoryOperatorSandbox('memory-sandbox', lost ? { provisioning: 'deferred' } : {})
  const base = sandbox.provider.orchestratorSandbox!
  const service = await createOperatorSandboxService({
    store,
    repo,
    provider: sandbox.provider,
    sandbox: { idleMinutes: 30, environmentVariables: [] },
    baseBranch: 'main',
    ...(lost
      ? {
          capability: {
            ...base,
            open: async (input: Parameters<typeof base.open>[0]) => {
              const opened = await base.open(input)
              return opened.settled === undefined
                ? opened
                : { status: opened.status, settled: new Promise<never>(() => {}) }
            },
          },
        }
      : {}),
  })
  const registry = buildRegistry({ store, sandbox: service })
  const ctx = { identity: 'ada@example.com' }
  await registry.call('sandbox.open', { repo }, ctx)
  if (lost) sandbox.complete('ready')
  else await registry.call('sandbox.status', { repo }, ctx)
  const measure = async () => {
    const before = (await store.getRepoEvents(repo)).length
    const counter = memoryStoreRequestCounter(store)
    let metrics: StoreReadMetrics
    try {
      metrics = await measureStoreReads(store, async () => {
        await registry.call('sandbox.status', { repo }, ctx)
      })
    } finally {
      counter.restore()
    }
    const appended = (await store.getRepoEvents(repo)).length - before
    return {
      callVector: counter.vector(),
      rows: metrics.rows,
      repoRows: metrics.repoRows,
      appended,
    }
  }
  const first = await measure()
  const next = await measure()
  return { ...first, next, steady: await measure() }
}

/** One hosted sandbox tool call's store cost (#1219): the resolver's gate
 * plus the sandbox service's own reads, measured on the second of two
 * consecutive `sandbox.exec` calls over `revisions` deposited effective
 * configs (the last enables `[orchestrator]`). The vector and row counts
 * must not depend on `revisions`, and two calls must issue at most one store
 * credential and compose once. */
export async function operatorSandboxCallReadBudget(opts: { revisions: number }) {
  const { MemoryBuildStore } = await import('../store/memory')
  const { historicalEffectiveConfig } = await import('../config/effective-artifact.fixture')
  const { createOperatorSandboxResolver } = await import('../operator/sandbox-resolver')
  const { createOperatorSandboxService } = await import('../operator/sandbox')
  const { memoryOperatorSandbox } = await import('./memory-operator-sandbox')
  const { DISPATCHER_EFFECTIVE_CONFIG_ARTIFACT } = await import('../store/retention')
  const sandboxRepo = 'https://github.com/example/sandbox-budget'
  const store = new MemoryBuildStore({ retention: { maxRevisions: opts.revisions + 1 } })
  await store.ensureRepo(sandboxRepo)
  for (let revision = 1; revision <= opts.revisions; revision++) {
    await store.putRepoArtifact(sandboxRepo, {
      kind: DISPATCHER_EFFECTIVE_CONFIG_ARTIFACT,
      content: JSON.stringify(historicalEffectiveConfig(revision === opts.revisions)),
    })
  }
  const deposited = await store.listRepoArtifacts(sandboxRepo, DISPATCHER_EFFECTIVE_CONFIG_ARTIFACT)
  expect(deposited).toHaveLength(opts.revisions)
  const sandbox = memoryOperatorSandbox()
  let issued = 0
  let composed = 0
  const resolver = createOperatorSandboxResolver({
    store,
    canPublish: true,
    issueStoreToken: async () => `token-${++issued}`,
    compose: async ({ repo, config }) => {
      composed++
      return createOperatorSandboxService({
        store,
        repo,
        provider: sandbox.provider,
        sandbox: config.orchestrator.sandbox,
        baseBranch: config.baseBranch,
        forge: new FakeForge(),
      })
    },
  })
  const registry = buildRegistry({ store, sandboxResolution: { canPublish: true } })
  const call = () =>
    registry.call(
      'sandbox.exec',
      { repo: sandboxRepo, command: 'echo hi' },
      { identity: 'ada@example.com', sandboxFor: () => resolver.resolve(sandboxRepo) },
    )
  await registry.call(
    'sandbox.open',
    { repo: sandboxRepo },
    { identity: 'ada@example.com', sandboxFor: () => resolver.resolve(sandboxRepo) },
  )
  await call()
  const counter = memoryStoreRequestCounter(store)
  let rows = 0
  try {
    const metrics = await measureStoreReads(store, async () => {
      await call()
    })
    rows = metrics.rows + metrics.repoRows
  } finally {
    counter.restore()
  }
  return { callVector: counter.vector(), rows, issued, composed }
}

/** Agent-context stage (`processes/agent-context.ts`) read budget. At an
 * unchanged base head a warm stage makes no store call, and a fresh process
 * makes exactly one pointer read; neither reads an event row, a tree or a
 * blob, at 100 or at 10,000 repository journal events. Reading the latest
 * record costs one latest-revision artifact read at 1 and at 1,000 stored
 * revisions. */
export async function agentContextReadBudget(): Promise<void> {
  const { MemoryBuildStore } = await import('../store/memory')
  const { AgentContextCapture } = await import('../processes/agent-context')
  const { encodeAgentContext, readAgentContext, AGENT_CONTEXT_ARTIFACT } = await import(
    '../store/agent-context'
  )
  const { buildRegistry } = await import('../operator/registry')
  const canonical = async () => ({
    version: '0.0.0-budget',
    skills: [{ installName: 'ab-x', files: [{ path: 'SKILL.md', content: '# x' }] }],
  })
  const head = 'a'.repeat(40)
  const unchangedHeadCost = async (events: number) => {
    const store = new MemoryBuildStore()
    const repo = `agent-context-budget-${events}`
    await store.ensureRepo(repo)
    for (let i = 0; i < events; i++)
      await store.appendRepo(repo, {
        actor: humanActor('budget'),
        type: 'dispatcher.intake-set',
        payload: { enabled: true },
      })
    const forge = new FakeForge()
    forge.seedTree(head, {
      '.agents/skills/x/SKILL.md': '# x',
      'AGENTS.md': 'agents',
    })
    forge.remoteBranches.set('main', head)
    // Every run is past the head-poll interval: the head is really read.
    let elapsed = 0
    const paced = () => (elapsed += 60_000)
    const warm = new AgentContextCapture({ store, repo, forge, elapsed: paced })
    expect(await warm.run({ baseBranch: 'main' })).toEqual([])
    const forgeReads = () => [forge.treeReads.length, forge.blobReads.length]
    const before = forgeReads()
    const warmTick = await measureStoreReads(store, async () => {
      expect(await warm.run({ baseBranch: 'main' })).toEqual([])
    })
    const freshTick = await measureStoreReads(store, async () => {
      expect(
        await new AgentContextCapture({ store, repo, forge, elapsed: paced }).run({
          baseBranch: 'main',
        }),
      ).toEqual([])
    })
    expect(forgeReads()).toEqual(before)
    // `repoState` is the memory store's own private lookup, not a store call.
    const publicCalls = (calls: Record<string, number>) =>
      Object.fromEntries(Object.entries(calls).filter(([name]) => name !== 'repoState'))
    return {
      warm: publicCalls(warmTick.calls),
      fresh: publicCalls(freshTick.calls),
      rows: warmTick.rows + warmTick.repoRows + freshTick.rows + freshTick.repoRows,
    }
  }
  const small = await unchangedHeadCost(100)
  expect(small).toEqual({ warm: {}, fresh: { getRepoArtifact: 1 }, rows: 0 })
  expect(await unchangedHeadCost(10_000)).toEqual(small)

  const latestCost = async (revisions: number) => {
    const store = new MemoryBuildStore({ retention: { maxRevisions: 5_000 } })
    const repo = `agent-context-revisions-${revisions}`
    await store.ensureRepo(repo)
    for (let i = 0; i < revisions; i++) {
      const encoded = encodeAgentContext({
        version: 1,
        commit: i.toString(16).padStart(40, '0'),
        baseBranch: 'main',
        skills: [],
        instructions: [
          {
            paths: ['AGENTS.md'],
            directory: '',
            oid: `o${i}`,
            bytes: 1,
            text: `${i % 10}`,
            imports: [],
          },
        ],
        imports: [],
        links: [],
        omitted: [],
      })
      await store.putRepoArtifact(repo, {
        kind: AGENT_CONTEXT_ARTIFACT,
        content: encoded.content,
        metadata: { digest: encoded.digest },
      })
    }
    const measure = async (read: () => Promise<unknown>) => {
      const metrics = await measureStoreReads(store, async () => {
        await read()
      })
      const calls = Object.fromEntries(
        Object.entries(metrics.calls).filter(([name]) => name !== 'repoState'),
      )
      return { calls, rows: metrics.rows + metrics.repoRows }
    }
    const record = await measure(async () => {
      expect((await readAgentContext(store, repo))?.meta.revision).toBe(revisions - 1)
    })
    // The context tools serve the same record: one latest-revision read each.
    const registry = buildRegistry({ store, canonicalSkills: canonical })
    const list = await measure(() => registry.call('context.list', { repo }))
    const read = await measure(() => registry.call('context.read', { repo, path: 'AGENTS.md' }))
    return { record, list, read }
  }
  const one = { calls: { getRepoArtifact: 1 }, rows: 0 }
  expect(await latestCost(1)).toEqual({ record: one, list: one, read: one })
  expect(await latestCost(1_000)).toEqual({ record: one, list: one, read: one })

  // With no record: the same one (null) read, then the injected bundle.
  const empty = new MemoryBuildStore()
  await empty.ensureRepo('agent-context-none')
  const registry = buildRegistry({ store: empty, canonicalSkills: canonical })
  for (const [name, input] of [
    ['context.list', { repo: 'agent-context-none' }],
    ['context.read', { repo: 'agent-context-none', path: '.agents/skills/ab-x/SKILL.md' }],
  ] as const) {
    const metrics = await measureStoreReads(empty, async () => {
      await registry.call(name, input)
    })
    const calls = Object.fromEntries(
      Object.entries(metrics.calls).filter(([call]) => call !== 'repoState'),
    )
    expect({ calls, rows: metrics.rows + metrics.repoRows }).toEqual(one)
  }
}

/** Count the build records and digest entries callers receive from a memory
 * store: record entries from `listBuilds`, `listBuildsForRepo`, a found
 * `getBuild`, `listOpenBuilds` and `listMergedBuildsPage` items; digest
 * entries from `getRepoBuildDigests`,
 * `listOpenBuilds` and outer `buildDigest` reductions. Calls the adapter
 * makes to itself are not counted. */
function memoryListingEntryCounter(store: import('../store/memory').MemoryBuildStore) {
  const inside = new AsyncLocalStorage<true>()
  let records = 0
  let digests = 0
  const restore: (() => void)[] = []
  const wrap = (name: string, count: (result: unknown, args: unknown[]) => void) => {
    const original = Reflect.get(store, name) as (...args: unknown[]) => Promise<unknown>
    Reflect.set(store, name, async (...args: unknown[]) => {
      if (inside.getStore()) return original.apply(store, args)
      const result = await inside.run(true, () => original.apply(store, args))
      count(result, args)
      return result
    })
    restore.push(() => Reflect.deleteProperty(store, name))
  }
  wrap('listBuilds', (result) => (records += (result as unknown[]).length))
  wrap('listBuildsForRepo', (result) => (records += (result as unknown[]).length))
  wrap('getBuild', (result) => (records += result === null ? 0 : 1))
  wrap('listOpenBuilds', (result) => {
    records += (result as unknown[]).length
    digests += (result as unknown[]).length
  })
  wrap('getRepoBuildDigests', (result) => (digests += (result as Map<string, unknown>).size))
  wrap(
    'listMergedBuildsPage',
    (result) => (records += (result as { builds: unknown[] }).builds.length),
  )
  wrap('getReducerValue', (_result, args) => {
    if ((args[1] as { reducer: string }).reducer === 'buildDigest') digests++
  })
  return {
    get vector() {
      return { records, digests }
    },
    reset() {
      records = 0
      digests = 0
    },
    restore() {
      for (const undo of restore) undo()
    },
  }
}

/** Operator reads that list active work — `builds.list` active and queued,
 * `merges.list`, the dashboard snapshot and `repository.status` with its
 * held-config capacity — receive the same record and digest entries at 1 and
 * 30 settled builds and at 100 and 100,000 events, each through a fresh
 * store handle (the stand-in for a fresh process), and read zero event rows
 * while nothing changes (#1230). Every answer reports slot state (#1341).
 * With `commands`, `ab builds`, `ab build status` and `ab repository status`
 * JSON also report it with zero event rows; they read checkout files, so only
 * an integration test passes it. Returns the per-surface entry vectors. */
export async function openBuildListingReadBudget(opts: { commands?: boolean } = {}) {
  const { MemoryBuildStore } = await import('../store/memory')
  const { listOperatorLandings } = await import('../operator/landings')
  const { getOperatorAttention } = await import('../operator/attention')
  const { readRepositoryCapacity, abRepositoryStatus } = await import('../cli/repository-status')
  const { abBuilds, abBuildStatus } = await import('../cli/status')
  const repo = '/open-listing-budget'
  const now = new Date(1000)
  const created = (slug: string) => ({
    actor: DISPATCHER,
    type: 'build.created' as const,
    payload: { ticket: { source: 'file', id: slug }, repo, baseBranch: 'main' },
  })
  const seed = async (settled: number, padding: number) => {
    const store = new MemoryBuildStore({ clock: () => now })
    await store.ensureRepo(repo)
    const config = parseConfig(
      '[tickets]\nsource="file"\nreadyState="ready"\n[verify]\nsteps=[]\n[finalize]\nsteps=[]',
    )
    const { verify: _verify, finalize: _finalize, ...root } = config
    const artifact = await store.putRepoArtifact(repo, {
      kind: 'dispatcher-effective-config',
      content: JSON.stringify({ ...root, verify: { steps: [] }, finalize: { steps: [] } }),
    })
    await store.appendRepo(repo, {
      actor: DISPATCHER,
      type: 'dispatcher.run-started',
      payload: {
        run: 'budget-run',
        pid: 1,
        roleWarnings: [],
        effectiveConfig: { kind: artifact.kind, rev: artifact.revision },
      },
    })
    await store.claimRepoLease(repo, 'budget-run', 3_600_000)
    await seedRepoFiller(store, repo, padding)
    // Open builds: queued, settled awaiting consent, aborted in cleanup.
    await store.createBuild({ slug: 'open-queued', repo, created: created('open-queued') })
    await store.createBuild({
      slug: 'open-consent',
      repo,
      branch: 'branch/open-consent',
      created: created('open-consent'),
    })
    await store.append('open-consent', {
      actor: KERNEL,
      type: 'runner.attached',
      payload: { instance: 'runner', host: 'host' },
    })
    await store.append('open-consent', {
      actor: KERNEL,
      type: 'workspace.provisioned',
      payload: {
        provider: 'local',
        ref: 'local',
        path: '/workspace',
        branch: 'branch/open-consent',
        base: { source: 'local', remoteError: 'offline', sha: 'base' },
      },
    })
    const finalized = await store.append('open-consent', {
      actor: KERNEL,
      type: 'finalize.completed',
      payload: { pr: { number: 1, url: 'https://forge/1', headSha: 'head' } },
    })
    await store.append('open-consent', {
      actor: DISPATCHER,
      type: 'landing.decided',
      payload: {
        candidate: { head: 'head', parent: 'base', cycle: String(finalized.seq) },
        from: 'leaf',
        into: { kind: 'root' },
        labels: [],
        mode: 'consent',
        rule: { default: true },
      },
    })
    await store.createBuild({ slug: 'open-aborted', repo, created: created('open-aborted') })
    await store.append('open-aborted', { actor: KERNEL, type: 'build.aborted', payload: {} })
    // Done builds with a post-completion escalation: one still open, one
    // acknowledged. Only the open one is listed, through `doneEscalations`.
    for (const slug of ['done-escalated', 'done-acknowledged']) {
      await store.createBuild({ slug, repo, created: created(slug) })
      await store.append(slug, {
        actor: DISPATCHER,
        type: 'build.completed',
        payload: { outcome: 'merged' },
      })
      await store.append(slug, {
        actor: KERNEL,
        type: 'escalation.raised',
        payload: {
          id: 'integration-audit-op',
          phase: 'verify:integration',
          source: 'agent',
          question: 'Integration result requires attention',
        },
      })
    }
    await store.append('done-acknowledged', {
      actor: humanActor('op'),
      type: 'escalation.answered',
      payload: { id: 'integration-audit-op', answer: 'ack', resolution: 'retry' },
    })
    // Aborted while blocked: the abort closed its escalation (#1387), so it
    // is listed nowhere and adds no read.
    await store.createBuild({
      slug: 'done-abort-closed',
      repo,
      created: created('done-abort-closed'),
    })
    await store.append('done-abort-closed', {
      actor: KERNEL,
      type: 'escalation.raised',
      payload: { id: 'abort-closed', phase: 'implement', source: 'agent', question: 'q' },
    })
    await store.append('done-abort-closed', {
      actor: DISPATCHER,
      type: 'build.aborted',
      payload: {},
    })
    await store.append('done-abort-closed', {
      actor: DISPATCHER,
      type: 'build.completed',
      payload: { outcome: 'abandoned' },
    })
    for (let i = 0; i < settled; i++) {
      const slug = `settled-${i}`
      await store.createBuild({ slug, repo, created: created(slug) })
      if (i === 0) await seedBuildFiller(store, slug, padding, INERT_BUILD_FILLER)
      await store.append(slug, {
        actor: DISPATCHER,
        type: 'build.completed',
        payload: { outcome: 'merged' },
      })
    }
    return { store, artifact: (await store.getRepoArtifact(repo, artifact.kind))! }
  }
  const surfaces = {
    active: (store: BuildStore) => listOperatorBuilds({ store, repo, scope: 'active', now }),
    queued: (store: BuildStore) => listOperatorBuilds({ store, repo, scope: 'queued', now }),
    landings: (store: BuildStore) => listOperatorLandings({ store, repo }),
    dashboard: (store: BuildStore) => getOperatorDashboard({ store, repo, clock: () => now }),
    status: (store: BuildStore) => getRepositoryStatus(store, repo, now),
    attention: (store: BuildStore) => getOperatorAttention({ store, repo, now }),
    get: (store: BuildStore) => getOperatorBuild({ store, repo, slug: 'open-consent', now }),
    history: (store: BuildStore) => listOperatorBuilds({ store, repo, scope: 'all', now }),
  }
  type Vector = { records: number; digests: number; calls: Record<string, number> }
  // The CLI status commands over the same store: each prints its JSON once.
  const exec = async (args: string[]) =>
    args[1] === 'remote'
      ? { stdout: '', stderr: 'no origin', exitCode: 2 }
      : { stdout: `${repo}/.git\n${repo}/.git\n${repo}\n`, stderr: '', exitCode: 0 }
  const cli = async (
    store: BuildStore,
    command: (opts: {
      targetRepo: string
      env: Record<string, string>
      exec: typeof exec
      storeRef: string
      openStore: () => BuildStore
      now: () => Date
      json: true
      stdout: (line: string) => void
    }) => Promise<void>,
  ) => {
    const lines: string[] = []
    // A handle whose close leaves the shared memory store open.
    const handle = new Proxy(store, {
      get(target, property) {
        if (property === 'close') return async () => {}
        const value = Reflect.get(target, property)
        return typeof value === 'function' ? value.bind(target) : value
      },
    })
    await command({
      targetRepo: repo,
      env: {},
      exec,
      // A named store reads no checkout configuration.
      storeRef: '/budget',
      openStore: () => handle,
      now: () => now,
      json: true,
      stdout: (line) => lines.push(line),
    })
    return JSON.parse(lines.join('\n'))
  }
  const commands = opts.commands
    ? {
        builds: (store: BuildStore) => cli(store, abBuilds),
        buildStatus: (store: BuildStore) =>
          cli(store, (command) => abBuildStatus({ ...command, slug: 'open-consent' })),
        repositoryStatus: (store: BuildStore) => cli(store, abRepositoryStatus),
      }
    : {}
  let baseline: Record<string, Vector> | undefined
  const history = new Map<number, number>()
  for (const settled of [1, 30])
    for (const padding of [100, 100_000]) {
      const { store, artifact } = await seed(settled, padding)
      const facts = (await readRepositoryFacts(store, repo)).value
      const capacity = (target: BuildStore) =>
        readRepositoryCapacity(target, repo, facts, artifact, now)
      const head = await store.getRepoHighWater(repo)
      const attentionAtHead = (target: BuildStore) =>
        getOperatorAttention({ store: target, repo, cursor: head, now })
      const all = { ...surfaces, capacity, attentionAtHead }
      // Warm-up: every once-per-key reduction happens here. The seeded
      // surfaces answer real work, so the counted reads are meaningful.
      for (const run of [...Object.values(all), ...Object.values(commands)]) await run(store)
      expect((await surfaces.landings(store)).map((entry) => entry.slug)).toEqual(['open-consent'])
      // Every answer reports slot state (#1341) from the facts it already read.
      const held = { state: 'held' } as const
      const none = { state: 'none' } as const
      // The consent leaf has not recorded `pipeline.settled`: it still holds.
      const slots = { 'open-queued': held, 'open-consent': held, 'open-aborted': none }
      for (const scope of ['active', 'queued'] as const)
        for (const row of await surfaces[scope](store))
          expect({ slug: row.slug, slot: row.slot }).toEqual({
            slug: row.slug,
            slot: slots[row.slug as keyof typeof slots],
          })
      const dashboardRows = (await surfaces.dashboard(store)).model.builds
      expect(Object.fromEntries(dashboardRows.map((row) => [row.slug, row.slot]))).toEqual(slots)
      // Repository status projects capacity as the dispatcher does, without
      // the aborted build in cleanup.
      const { 'open-aborted': _aborted, ...admitted } = slots
      expect((await surfaces.status(store)).capacity?.slots).toEqual(admitted)
      expect((await capacity(store))?.slots).toEqual(admitted)
      const got = await surfaces.get(store)
      expect([got.detail.slot, got.dashboardRow?.slot]).toEqual([held, held])
      expect(
        (await surfaces.dashboard(store)).model.builds.map((build) => build.slug).sort(),
      ).toEqual(['done-escalated', 'open-aborted', 'open-consent', 'open-queued'])
      // The escalated done build is a blocked row that holds no slot.
      const escalatedRow = dashboardRows.find((row) => row.slug === 'done-escalated')
      expect(escalatedRow).toMatchObject({ status: 'blocked', statusBasis: { done: true } })
      expect(escalatedRow).not.toHaveProperty('slot')
      expect((await surfaces.status(store)).capacity).toBeDefined()
      const digest = await surfaces.attention(store)
      expect(digest.merges.map((merge) => merge.slug)).toEqual(['open-consent'])
      expect(digest.escalations.map(({ slug, status }) => ({ slug, status }))).toEqual([
        { slug: 'done-escalated', status: 'done' },
      ])
      expect(JSON.stringify(digest)).not.toMatch(/open-aborted|done-abort-closed|settled-/)
      const rows = memoryRepositoryReadCounter(store, repo)
      const entries = memoryListingEntryCounter(store)
      const calls = memoryStoreRequestCounter(store)
      const vectors: Record<string, Vector> = {}
      try {
        for (const [name, run] of Object.entries(all)) {
          // A fresh handle shares no store-identity-keyed cache.
          const fresh = new Proxy(store, {
            get(target, property) {
              const value = Reflect.get(target, property)
              return typeof value === 'function' ? value.bind(target) : value
            },
          })
          rows.reset()
          entries.reset()
          calls.reset()
          await run(fresh)
          expect({ name, rows: rows.rows, buildRows: rows.buildRows }).toEqual({
            name,
            rows: 0,
            buildRows: 0,
          })
          if (name === 'history') history.set(settled, entries.vector.records)
          else vectors[name] = { ...entries.vector, calls: calls.vector() }
        }
        // The CLI listing iterates every record (pre-existing), so it stays
        // out of the flat vectors; it still reads no event row.
        for (const [name, run] of Object.entries(commands)) {
          rows.reset()
          const output = await run(store)
          expect({ name, rows: rows.rows, buildRows: rows.buildRows }).toEqual({
            name,
            rows: 0,
            buildRows: 0,
          })
          const reported =
            name === 'builds'
              ? Object.fromEntries(
                  (output as { slug: string; slot?: unknown }[]).map((row) => [row.slug, row.slot]),
                )
              : name === 'buildStatus'
                ? { 'open-consent': output.slot }
                : output.capacity.slots
          expect({ name, reported }).toEqual({
            name,
            // `ab builds` lists the active scope: the queued build is under --queued.
            reported: name === 'repositoryStatus' ? admitted : { 'open-consent': held },
          })
        }
      } finally {
        calls.restore()
        entries.restore()
      }
      if (baseline) expect(vectors).toEqual(baseline)
      baseline = vectors
    }
  // The counter bites: the explicit history listing grows with settled builds.
  expect(history.get(30)).toBeGreaterThan(history.get(1)!)
  await mergedBuildListingReadBudget()
  return baseline!
}

/** `builds.list` scope `merged` with `since`, `until` and `limit: 5`, cold
 * (nothing has read a reducer value) and again after post-merge writes, costs
 * the same store requests and entries at 10 and 1,000 merged builds and at 100
 * and 100,000 padding events: exactly one `listMergedBuildsPage` per page and
 * zero event rows. No warm-up: the first access is the measured one. */
async function mergedBuildListingReadBudget() {
  const { MemoryBuildStore } = await import('../store/memory')
  const repo = '/merged-listing-budget'
  const t0 = Date.parse('2026-11-30T00:00:00.000Z')
  const at = (ms: number) => new Date(t0 + ms).toISOString()
  type Item = { slug: string; mergedAt: string; kind: string; pr?: unknown; target?: unknown }
  type Vector = { records: number; digests: number; calls: Record<string, number> }
  let baseline: Vector[] | undefined
  for (const count of [10, 1000])
    for (const padding of [100, 100_000]) {
      let now = at(0)
      const store = new MemoryBuildStore({ clock: () => new Date(now) })
      await store.ensureRepo(repo)
      await seedRepoFiller(store, repo, padding)
      const ticket = (id: string) => ({ source: 'file', id })
      const create = (slug: string, extra: Record<string, unknown> = {}) =>
        store.createBuild({
          slug,
          repo,
          ticket: ticket(slug),
          created: {
            actor: DISPATCHER,
            type: 'build.created',
            payload: { ticket: ticket(slug), repo, baseBranch: 'main', ...extra },
          },
        })
      const merge = (slug: string, ms: number) => {
        now = at(ms)
        return store.append(slug, {
          actor: DISPATCHER,
          type: 'build.completed',
          payload: { outcome: 'merged' },
        })
      }
      for (let i = 0; i < count; i++) {
        const slug = `merged-${String(i).padStart(4, '0')}`
        await create(slug)
        // The most recently merged leaf carries a long log.
        if (i === count - 1) await seedBuildFiller(store, slug, padding, INERT_BUILD_FILLER)
        await store.append(slug, {
          actor: KERNEL,
          type: 'finalize.completed',
          payload: { pr: { number: i + 1, url: `https://forge/${i + 1}`, headSha: 'head' } },
        })
        await merge(slug, (i + 1) * 1000)
      }
      await create('merged-node', { kind: 'node' })
      await merge('merged-node', (count + 1) * 1000)
      await create('merged-child', {
        target: { build: 'merged-node', ticket: ticket('merged-node') },
      })
      await merge('merged-child', (count + 2) * 1000)
      const window = { since: at((count - 4) * 1000), until: at((count + 3) * 1000) }
      const expected = [
        [
          'merged-child',
          'merged-node',
          ...[1, 2, 3].map((k) => `merged-${String(count - k).padStart(4, '0')}`),
        ],
        [4, 5].map((k) => `merged-${String(count - k).padStart(4, '0')}`),
      ]

      const rows = memoryRepositoryReadCounter(store, repo)
      const entries = memoryListingEntryCounter(store)
      const calls = memoryStoreRequestCounter(store)
      const vectors: Vector[] = []
      const pages: Item[][] = []
      const walk = async () => {
        let cursor: string | undefined
        for (const slugs of expected) {
          // A fresh handle and registry: the stand-in for a fresh process.
          const fresh = new Proxy(store, {
            get(target, property) {
              const value = Reflect.get(target, property)
              return typeof value === 'function' ? value.bind(target) : value
            },
          })
          rows.reset()
          entries.reset()
          calls.reset()
          const page = (await buildRegistry({ store: fresh }).call('builds.list', {
            repo,
            scope: 'merged',
            limit: 5,
            ...window,
            ...(cursor === undefined ? {} : { cursor }),
          })) as { builds: Item[]; next: string | null }
          expect(page.builds.map((build) => build.slug)).toEqual(slugs)
          expect({ rows: rows.rows, buildRows: rows.buildRows }).toEqual({ rows: 0, buildRows: 0 })
          const vector = { ...entries.vector, calls: calls.vector() }
          expect(vector).toEqual({
            records: slugs.length,
            digests: 0,
            calls: { listMergedBuildsPage: 1 },
          })
          vectors.push(vector)
          pages.push(page.builds)
          cursor = page.next ?? undefined
        }
        expect(cursor).toBeUndefined()
      }
      try {
        await walk()
        // Post-merge writes move `updatedAt`, never the merge time.
        now = at((count + 10) * 1000)
        for (const slug of ['merged-child', 'merged-node']) {
          await store.append(slug, {
            actor: KERNEL,
            type: 'observation.recorded',
            payload: { id: `o-${slug}`, kind: 'followup', summary: 'after the merge' },
          })
          await store.append(slug, {
            actor: KERNEL,
            type: 'escalation.raised',
            payload: { id: `e-${slug}`, phase: 'implement', source: 'agent', question: 'q' },
          })
        }
        await walk()
      } finally {
        calls.restore()
        entries.restore()
      }
      const [cold, , warm] = pages
      expect(warm).toEqual(cold)
      expect(cold!.slice(0, 3)).toMatchObject([
        {
          slug: 'merged-child',
          mergedAt: at((count + 2) * 1000),
          kind: 'leaf',
          target: { build: 'merged-node', ticket: ticket('merged-node') },
        },
        { slug: 'merged-node', mergedAt: at((count + 1) * 1000), kind: 'node' },
        { kind: 'leaf', pr: { number: count, url: `https://forge/${count}` } },
      ])
      if (baseline) expect(vectors).toEqual(baseline)
      baseline = vectors
    }
}

/** The repository-scoped MCP listing gate (`sandboxToolsListed`) over a
 * repository holding `revisions` deposited effective configs, the latest
 * enabling `[orchestrator]`. Proves the listing cost is one repository read
 * plus the latest artifact, independent of revision count, with no events. */
export async function operatorSandboxListingReadBudget(opts: { revisions: number }) {
  const { MemoryBuildStore } = await import('../store/memory')
  const { historicalEffectiveConfig } = await import('../config/effective-artifact.fixture')
  const { sandboxToolsListed } = await import('../operator/query')
  const { DISPATCHER_EFFECTIVE_CONFIG_ARTIFACT } = await import('../store/retention')
  const repo = 'https://github.com/example/sandbox-listing-budget'
  const store = new MemoryBuildStore({ retention: { maxRevisions: opts.revisions + 1 } })
  await store.ensureRepo(repo)
  for (let revision = 1; revision <= opts.revisions; revision++) {
    await store.putRepoArtifact(repo, {
      kind: DISPATCHER_EFFECTIVE_CONFIG_ARTIFACT,
      content: JSON.stringify(historicalEffectiveConfig(revision === opts.revisions)),
    })
  }
  const counter = memoryStoreRequestCounter(store)
  let listed = false
  let rows = 0
  try {
    const metrics = await measureStoreReads(store, async () => {
      listed = await sandboxToolsListed(store, repo)
    })
    rows = metrics.rows + metrics.repoRows
  } finally {
    counter.restore()
  }
  return { callVector: counter.vector(), rows, listed }
}

/** What one measured feed or page read cost: the store calls, log rows and
 * returned bytes `measureStoreReads` saw, plus the feed-index or creation-order
 * entries the memory store visited to answer. */
export interface BuildFeedReadCost {
  calls: Record<string, number>
  rows: number
  repoRows: number
  bytes: number
  examined: number
}

/**
 * The changed-builds feed and the paged build listing cost what their answer
 * costs (RFC 0007 §8.4): the same at 100 and 10,000 builds, the same whether a
 * changed build saw 100 writes or 10,000, and never an event row. The memory
 * store's visited-entry counter stands in for the SQL adapters' index range
 * scans. Returns each axis's measured costs by size.
 */
export async function buildFeedReadBudget(): Promise<{
  builds: Record<number, { idle: BuildFeedReadCost; oneChange: BuildFeedReadCost }>
  repeated: Record<number, BuildFeedReadCost>
  paging: Record<number, { first: BuildFeedReadCost; second: BuildFeedReadCost }>
}> {
  const { MemoryBuildStore } = await import('../store/memory')
  type Store = import('../store/memory').MemoryBuildStore
  const repo = 'feed-budget/repo'
  const slug = (i: number) => `feed-${String(i).padStart(5, '0')}`
  const event = { actor: KERNEL, type: 'build.aborted' as const, payload: {} }
  const fresh = async (count: number) => {
    const store = new MemoryBuildStore({ clock: () => new Date('2026-11-23T00:00:00.000Z') })
    for (let i = 0; i < count; i++) await store.createBuild({ slug: slug(i), repo })
    return store
  }
  const measure = async <T>(
    store: Store,
    read: () => Promise<T>,
  ): Promise<{ result: T; cost: BuildFeedReadCost }> => {
    const feedReads = Reflect.get(store, 'feedReads') as { examined: number }
    feedReads.examined = 0
    let result: T | undefined
    const metrics = await measureStoreReads(store, async () => {
      result = await read()
    })
    return {
      result: result as T,
      cost: {
        calls: metrics.calls,
        rows: metrics.rows,
        repoRows: metrics.repoRows,
        bytes: metrics.bytes,
        examined: feedReads.examined,
      },
    }
  }
  const sizes = [100, 10_000] as const
  const builds: Record<number, { idle: BuildFeedReadCost; oneChange: BuildFeedReadCost }> = {}
  const repeated: Record<number, BuildFeedReadCost> = {}
  const paging: Record<number, { first: BuildFeedReadCost; second: BuildFeedReadCost }> = {}

  for (const n of sizes) {
    const store = await fresh(n)
    const head = await store.getRepoChangePosition(repo)
    // Idle: nothing after the head reads no rows and visits at most one entry.
    const idle = await measure(store, () => store.listBuildsChangedSince(repo, head))
    expect(idle.result).toEqual({ position: head, builds: [] })
    // One change: exactly that build, visiting it and the entry that stops the walk.
    const changed = slug(n / 2)
    await store.append(changed, event)
    const oneChange = await measure(store, () => store.listBuildsChangedSince(repo, head))
    expect(oneChange.result.builds).toEqual([
      { slug: changed, position: oneChange.result.position },
    ])
    builds[n] = { idle: idle.cost, oneChange: oneChange.cost }

    // Paging: two newest-first pages through `next`.
    const first = await measure(store, () => store.listBuildsPage(repo))
    expect(first.result.builds.map((build) => build.slug)).toEqual(
      Array.from({ length: 25 }, (_, i) => slug(n - 1 - i)),
    )
    const second = await measure(store, () =>
      store.listBuildsPage(repo, { cursor: first.result.next! }),
    )
    expect(second.result.builds.map((build) => build.slug)).toEqual(
      Array.from({ length: 25 }, (_, i) => slug(n - 26 - i)),
    )
    paging[n] = { first: first.cost, second: second.cost }
  }

  for (const m of sizes) {
    // Repeated changes to one build: one entry per build, never a growing log.
    const store = await fresh(10)
    const since = await store.getRepoChangePosition(repo)
    for (let i = 0; i < m; i++) await store.append(slug(3), event)
    const feed = await measure(store, () => store.listBuildsChangedSince(repo, since))
    expect(feed.result).toEqual({
      position: await store.getRepoChangePosition(repo),
      builds: [{ slug: slug(3), position: await store.getRepoChangePosition(repo) }],
    })
    repeated[m] = feed.cost
  }

  const [small, large] = sizes
  for (const n of sizes) {
    const { idle, oneChange } = builds[n]!
    for (const cost of [idle, oneChange]) {
      expect(cost.calls).toEqual({ listBuildsChangedSince: 1 })
      expect(cost.rows).toBe(0)
      expect(cost.repoRows).toBe(0)
      expect(cost.bytes).toBeLessThanOrEqual(256)
    }
    expect(idle.examined).toBeLessThanOrEqual(1)
    expect(oneChange.examined).toBe(2)
    for (const cost of [paging[n]!.first, paging[n]!.second]) {
      expect(cost.rows).toBe(0)
      expect(cost.repoRows).toBe(0)
      expect(cost.examined).toBeLessThanOrEqual(26)
    }
    expect(repeated[n]!.rows).toBe(0)
    expect(repeated[n]!.examined).toBe(2)
    expect(repeated[n]!.calls).toEqual({ listBuildsChangedSince: 1 })
  }
  const shape = ({ calls, rows, repoRows, examined }: BuildFeedReadCost) => ({
    calls,
    rows,
    repoRows,
    examined,
  })
  expect(shape(builds[large]!.idle)).toEqual(shape(builds[small]!.idle))
  expect(shape(builds[large]!.oneChange)).toEqual(shape(builds[small]!.oneChange))
  expect(shape(repeated[large]!)).toEqual(shape(repeated[small]!))
  expect(paging[large]).toEqual(paging[small]!)
  return { builds, repeated, paging }
}

export interface WakeIndexReadCost {
  calls: Record<string, number>
  rows: number
  repoRows: number
  examined: number
}

const WAKE_SHA = (char: string) => char.repeat(40)
const wakeWrite = (type: string, payload: unknown, actor = DISPATCHER) =>
  ({ actor, type, payload }) as unknown as import('../events/catalog').EventWrite
const wakeCreated = (kind: 'work' | 'node', node?: string) =>
  wakeWrite('build.created', {
    ticket: { source: 'file', id: 'T-1' },
    repo: 'acme/app',
    baseBranch: 'main',
    kind,
    ...(node !== undefined
      ? { target: { ticket: { source: 'file', id: 'T-1' }, build: node } }
      : {}),
  })

/**
 * The wake index's reads (SPEC §7.2) cost the same at 100 and 10,000 builds,
 * nearly all finished with nothing owed, beside one build carrying 1,000
 * quiet events: the wake head, an idle wake feed, the feed after one wake and
 * after one quiet write, `dueBy`, each forge mapping lookup and the full work
 * listing read 0 event and 0 repository rows, and visit only the entries
 * they answer (plus the one that ends a walk). Every finished build shares
 * the open webhook build's branch, ticket and an earlier published SHA, so
 * the webhook lookups and a GitHub delivery of each kind (SPEC §8.10) prove
 * they never visit finished builds.
 * The same bounds cover the duty filters, slot
 * candidates beside builds recorded idle, a node's children (one settled)
 * and a ticket's two builds.
 */
export async function wakeIndexReadBudget(): Promise<
  Record<number, Record<string, WakeIndexReadCost>>
> {
  const { MemoryBuildStore } = await import('../store/memory')
  type Store = import('../store/memory').MemoryBuildStore
  const repo = 'wake-budget/repo'
  const measure = async <T>(store: Store, read: () => Promise<T>) => {
    const feedReads = Reflect.get(store, 'feedReads') as { examined: number }
    feedReads.examined = 0
    let result: T | undefined
    const metrics = await measureStoreReads(store, async () => {
      result = await read()
    })
    const cost: WakeIndexReadCost = {
      calls: metrics.calls,
      rows: metrics.rows,
      repoRows: metrics.repoRows,
      examined: feedReads.examined,
    }
    return { result: result as T, cost }
  }
  const costs: Record<number, Record<string, WakeIndexReadCost>> = {}
  for (const n of [100, 10_000]) {
    const store = new MemoryBuildStore({ clock: () => new Date('2026-11-23T00:00:00.000Z') })
    const shared = { ticket: { source: 'github', id: '42' }, branch: 'ab/shared' }
    const publish = (slug: string, sha: string) =>
      store.append(
        slug,
        wakeWrite(
          'publication.requested',
          {
            operation: 'implement',
            branch: shared.branch,
            sha,
            base: WAKE_SHA('0'),
            round: 1,
            artifact: { kind: 'implement-notes', rev: 0 },
          },
          KERNEL,
        ),
      )
    for (let i = 0; i < n; i++) {
      const slug = `done-${String(i).padStart(5, '0')}`
      await store.createBuild({ slug, repo, ...shared, created: wakeCreated('work') as never })
      await publish(slug, WAKE_SHA('d'))
      // Every finished build is a confirmed landing of its own SHA.
      await store.append(
        slug,
        wakeWrite('pr.merged', { sha: (i + 1).toString(16).padStart(40, '0') }),
      )
      await store.append(slug, wakeWrite('build.completed', { outcome: 'abandoned' }))
    }
    await store.createBuild({
      slug: 'work-hook',
      repo,
      ...shared,
      created: wakeCreated('work') as never,
    })
    await publish('work-hook', WAKE_SHA('d'))
    await publish('work-hook', WAKE_SHA('e'))
    await store.createBuild({ slug: 'work-pr', repo, created: wakeCreated('work') as never })
    await store.append(
      'work-pr',
      wakeWrite('pr.opened', {
        pr: { number: 7, url: 'https://example.invalid/7', headSha: WAKE_SHA('c') },
      }),
    )
    for (let i = 0; i < 1_000; i++)
      await store.append(
        'work-pr',
        wakeWrite('target.distance', {
          branch: 'main',
          sha: WAKE_SHA('a'),
          head: WAKE_SHA('b'),
          count: i,
        }),
      )
    await store.createBuild({ slug: 'work-due', repo, created: wakeCreated('work') as never })
    await store.append(
      'work-due',
      wakeWrite('build.janitor-attempt-failed', {
        firstFailureAt: '2026-11-23T00:00:00.000Z',
        attempt: 1,
        message: 'boom',
        nextAttemptAt: '2026-11-23T01:00:00.000Z',
      }),
    )
    const run: Record<string, WakeIndexReadCost> = {}
    const head = await measure(store, () => store.getRepoWakeHead(repo))
    run.head = head.cost
    const idle = await measure(store, () =>
      store.listBuildsChangedSince(repo, head.result, { wake: true }),
    )
    expect(idle.result.builds).toEqual([])
    run.idle = idle.cost
    await store.append(
      'work-pr',
      wakeWrite('build.priority-set', { priority: 'urgent' }, humanActor('ops')),
    )
    const woken = await measure(store, () =>
      store.listBuildsChangedSince(repo, head.result, { wake: true }),
    )
    expect(woken.result.builds.map((build) => build.slug)).toEqual(['work-pr'])
    run.oneWake = woken.cost
    await store.append(
      'work-pr',
      wakeWrite('target.distance', {
        branch: 'main',
        sha: WAKE_SHA('a'),
        head: WAKE_SHA('b'),
        count: 0,
      }),
    )
    const quiet = await measure(store, () =>
      store.listBuildsChangedSince(repo, woken.result.position, { wake: true }),
    )
    expect(quiet.result.builds).toEqual([])
    run.afterQuiet = quiet.cost
    const lookups = {
      dueBy: { dueBy: '2026-11-24T00:00:00.000Z' },
      prNumber: { prNumber: 7 },
      headSha: { headSha: WAKE_SHA('c') },
      targetBranch: { targetBranch: 'main' },
      branch: { branch: shared.branch },
      ticket: { ticket: shared.ticket },
      publishedEarlier: { publishedSha: WAKE_SHA('d') },
      publishedLatest: { publishedSha: WAKE_SHA('e') },
      all: {},
    } as const
    const answers = {
      dueBy: ['work-due'],
      prNumber: ['work-pr'],
      headSha: ['work-pr'],
      targetBranch: ['work-due', 'work-hook', 'work-pr'],
      branch: ['work-hook'],
      ticket: ['work-hook'],
      publishedEarlier: ['work-hook'],
      publishedLatest: ['work-hook'],
      all: ['work-due', 'work-hook', 'work-pr'],
    }
    for (const [name, query] of Object.entries(lookups)) {
      const listed = await measure(store, () => store.listWorkBuilds(repo, query))
      expect(listed.result.map((build) => build.slug)).toEqual(
        answers[name as keyof typeof answers],
      )
      run[name] = listed.cost
    }
    for (const cost of Object.values(run)) {
      expect(cost.rows).toBe(0)
      expect(cost.repoRows).toBe(0)
      expect(cost.examined).toBeLessThanOrEqual(3)
    }
    // One delivery of each kind: its lookups plus, for a push or synchronize,
    // the published-SHA check, visiting only matching work builds.
    const { signalGitHubDelivery } = await import('../forge-signals/github')
    const deliveries = {
      synchronize: {
        event: 'pull_request',
        payload: {
          action: 'synchronize',
          pull_request: { number: 7, head: { sha: WAKE_SHA('f') } },
        },
        lookups: 2,
        signaled: ['work-pr'],
      },
      review: {
        event: 'pull_request_review',
        payload: { action: 'submitted', pull_request: { number: 7 } },
        lookups: 1,
        signaled: ['work-pr'],
      },
      checkSuite: {
        event: 'check_suite',
        payload: { action: 'completed', check_suite: { head_sha: WAKE_SHA('c') } },
        lookups: 1,
        signaled: ['work-pr'],
      },
      status: {
        event: 'status',
        payload: { sha: WAKE_SHA('c') },
        lookups: 1,
        signaled: ['work-pr'],
      },
      mergeGroup: {
        event: 'merge_group',
        payload: {
          action: 'checks_requested',
          merge_group: { head_sha: WAKE_SHA('9'), base_ref: 'refs/heads/main' },
        },
        lookups: 1,
        signaled: ['work-pr'],
      },
      // The delivery for the open build's earlier publication arrives late.
      delayedOwnPush: {
        event: 'push',
        payload: { ref: 'refs/heads/main', after: WAKE_SHA('d'), deleted: false },
        lookups: 3,
        signaled: ['work-due', 'work-pr'],
      },
      issues: {
        event: 'issues',
        payload: { action: 'labeled', issue: { number: 42 } },
        lookups: 1,
        signaled: ['work-hook'],
      },
      ping: { event: 'ping', payload: { zen: 'z' }, lookups: 0, signaled: [] },
    }
    for (const [name, delivery] of Object.entries(deliveries)) {
      const signaled = await measure(store, () =>
        signalGitHubDelivery(store, repo, {
          event: delivery.event,
          deliveryId: name,
          payload: delivery.payload,
        }),
      )
      expect(signaled.result.signaled).toEqual(delivery.signaled)
      const { listWorkBuilds = 0, ...others } = signaled.cost.calls
      expect(listWorkBuilds).toBe(delivery.lookups)
      // No other store read: only the delivery's writes and their internals.
      expect(Object.keys(others).filter((call) => /^(get|list|read|subscribe)/.test(call))).toEqual(
        [],
      )
      expect(signaled.cost.rows).toBe(0)
      expect(signaled.cost.repoRows).toBe(0)
      // Each lookup visits only its matching work builds: at most all three.
      expect(signaled.cost.examined).toBeLessThanOrEqual(3 * delivery.lookups)
      run[`deliver.${name}`] = signaled.cost
    }
    // Duty, child and ticket builds, and every open build but one recorded
    // idle: each lookup visits only its answer.
    const create = (slug: string, kind: 'work' | 'node' = 'work', node?: string) =>
      store.createBuild({
        slug,
        repo,
        ...(slug.startsWith('gen-') ? { ticket: { source: 'file', id: 'T-9' } } : {}),
        created: wakeCreated(kind, node) as never,
      })
    await create('work-exec')
    await store.append(
      'work-exec',
      wakeWrite('execution.started', { provider: 'local', workspaceRef: '/ws', instance: 'i1' }),
    )
    await create('work-wait')
    await store.append(
      'work-wait',
      wakeWrite(
        'wait.requested',
        { id: 'w1', phase: 'implement', round: 1, tickets: ['T-2'], reason: 'needs T-2' },
        { kind: 'agent', role: 'implementer', session: 's' } as never,
      ),
    )
    await create('work-node', 'node')
    await create('child-done', 'work', 'work-node')
    await store.append('child-done', wakeWrite('build.completed', { outcome: 'abandoned' }))
    await create('child-open', 'work', 'work-node')
    await create('gen-1')
    await create('gen-2')
    for (const build of await store.listWorkBuilds(repo, { slotCandidates: 'r1' }))
      if (build.slug !== 'work-due')
        expect(
          await store.recordSlotIdle(repo, build.slug, {
            position: build.changePosition!,
            rules: 'r1',
          }),
        ).toBe(true)
    const duties = {
      execution: [{ execution: true }, ['work-exec']],
      ticketWait: [{ ticketWait: true }, ['work-wait']],
      node: [{ node: true }, ['work-node']],
      openPr: [{ openPr: true }, ['work-pr']],
      slotCandidates: [{ slotCandidates: 'r1' }, ['work-due']],
    } as const
    for (const [name, [query, answer]] of Object.entries(duties)) {
      const listed = await measure(store, () => store.listWorkBuilds(repo, query))
      expect(listed.result.map((build) => build.slug)).toEqual([...answer])
      expect(listed.cost.examined).toBeLessThanOrEqual(answer.length)
      run[name] = listed.cost
    }
    const related = {
      children: [{ childrenOf: 'work-node' }, ['child-done', 'child-open']],
      ticket: [{ ticketId: 'T-9' }, ['gen-1', 'gen-2']],
    } as const
    for (const [name, [query, answer]] of Object.entries(related)) {
      const listed = await measure(store, () => store.listRelatedBuilds(repo, query))
      expect(listed.result.map((build) => build.slug)).toEqual([...answer])
      expect(listed.cost.examined).toBe(answer.length)
      run[name] = listed.cost
    }
    // Confirmed landing evidence: a recorded node transporting a finished
    // build, an unrecorded one, and each key form. Every lookup visits only
    // its keys' entries, and the revision is one counter.
    for (const [slug, sha, contribution] of [
      ['land-node', WAKE_SHA('2'), ['build:done-00000', 'build:land-x']],
      ['land-unrecorded', WAKE_SHA('3'), undefined],
    ] as const) {
      await create(slug, 'node')
      await store.append(slug, wakeWrite('pr.merged', { sha }))
      if (contribution)
        await store.append(
          slug,
          wakeWrite('node.contribution-recorded', {
            landing: sha,
            head: WAKE_SHA('e'),
            base: WAKE_SHA('f'),
            identities: contribution,
          }),
        )
      await store.append(slug, wakeWrite('build.completed', { outcome: 'merged' }))
    }
    const landingQueries: Record<string, [LandingQuery, string[], number]> = {
      unrecorded: [{ unrecordedNodes: true }, ['land-unrecorded'], 1],
      slugs: [{ slugs: ['done-00007', 'missing'] }, ['done-00007'], 2],
      shas: [{ shas: [WAKE_SHA('2'), WAKE_SHA('9')] }, ['land-node'], 1],
      transports: [{ transports: ['build:done-00000'] }, ['done-00000', 'land-node'], 2],
    }
    for (const [name, [query, answer, visits]] of Object.entries(landingQueries)) {
      const listed = await measure(store, () => store.listLandings(repo, query))
      expect(listed.result.map((landing) => landing.slug)).toEqual(answer)
      expect(listed.cost.examined).toBe(visits)
      run[`landings.${name}`] = listed.cost
    }
    const revision = await measure(store, () => store.getRepoLandingRevision(repo))
    expect(revision.result).toBe(String(n + 1))
    expect(revision.cost.examined).toBe(1)
    run.landingRevision = revision.cost
    const readiness = await measure(store, () => store.getRepoReadiness(repo))
    expect(readiness.result.everNode).toBe(true)
    expect(readiness.cost.examined).toBe(1)
    await store.append('done-00001', wakeWrite('pr.closed', {}))
    const after = await measure(store, () => store.getRepoReadiness(repo))
    expect(BigInt(after.result.head) - BigInt(readiness.result.head)).toBe(1n)
    expect(after.cost.examined).toBe(1)
    run.readiness = after.cost
    const closure = await measure(store, () =>
      reverseClosure(storeLandingSource(store, repo), ['build:done-00000']),
    )
    expect(closure.result.map((l) => l.slug).sort()).toEqual(['done-00000', 'land-node'])
    expect(closure.cost.examined).toBe(2)
    run.reverseClosure = closure.cost
    for (const cost of Object.values(run)) {
      expect(cost.rows).toBe(0)
      expect(cost.repoRows).toBe(0)
    }
    costs[n] = run
  }
  expect(costs[10_000]).toEqual(costs[100]!)
  return costs
}

/**
 * A sleeping local dispatcher's wake check (SPEC §7.2) is one constant
 * `getRepoWakeHead` read per step: at 100 and 10,000 finished builds, beside
 * one build carrying 1,000 quiet events, an idle 10 s sleep makes exactly 9
 * head reads and a woken one stops after 1, and neither reads an event or a
 * repository row.
 */
export async function localWakeReadBudget(): Promise<
  Record<number, Record<string, WakeIndexReadCost>>
> {
  const { MemoryBuildStore } = await import('../store/memory')
  const { sleepUntilWake } = await import('../cli/dispatch-wake')
  const repo = 'wake-budget/local'
  const costs: Record<number, Record<string, WakeIndexReadCost>> = {}
  for (const n of [100, 10_000]) {
    const store = new MemoryBuildStore({ clock: () => new Date('2026-11-23T00:00:00.000Z') })
    for (let i = 0; i < n; i++) {
      const slug = `done-${String(i).padStart(5, '0')}`
      await store.createBuild({ slug, repo, created: wakeCreated('work') as never })
      await store.append(slug, wakeWrite('build.completed', { outcome: 'abandoned' }))
    }
    await store.createBuild({ slug: 'open', repo, created: wakeCreated('work') as never })
    for (let i = 0; i < 1_000; i++)
      await store.append(
        'open',
        wakeWrite('target.distance', {
          branch: 'main',
          sha: WAKE_SHA('a'),
          head: WAKE_SHA('b'),
          count: i,
        }),
      )
    // `wake` writes after the baseline and before the measured sleep, so
    // only the sleep's own reads are counted.
    const sleep = async (wake?: () => Promise<unknown>) => {
      const baseline = await store.getRepoWakeHead(repo)
      await wake?.()
      let clock = 0
      let outcome: string | undefined
      const metrics = await measureStoreReads(store, async () => {
        outcome = await sleepUntilWake({
          ms: 10_000,
          checkMs: 1_000,
          baseline,
          readHead: () => store.getRepoWakeHead(repo),
          delay: async (ms) => {
            clock += ms
          },
          now: () => clock,
          stopped: () => false,
        })
      })
      const cost: WakeIndexReadCost = {
        calls: metrics.calls,
        rows: metrics.rows,
        repoRows: metrics.repoRows,
        examined: 0,
      }
      return { outcome, cost }
    }
    const idle = await sleep()
    expect(idle.outcome).toBe('elapsed')
    expect(idle.cost.calls).toEqual({ getRepoWakeHead: 9 })
    const woken = await sleep(() =>
      store.append(
        'open',
        wakeWrite('build.priority-set', { priority: 'urgent' }, humanActor('ops')),
      ),
    )
    expect(woken.outcome).toBe('woke')
    expect(woken.cost.calls).toEqual({ getRepoWakeHead: 1 })
    for (const cost of [idle.cost, woken.cost]) {
      expect(cost.rows).toBe(0)
      expect(cost.repoRows).toBe(0)
    }
    costs[n] = { idle: idle.cost, woken: woken.cost }
  }
  expect(costs[10_000]).toEqual(costs[100]!)
  return costs
}

/**
 * The wake index's write maintenance is O(1) in a build's history: on one
 * optimization node, one more rejection pair, one more attachment pair and
 * one more activity batch, and an abort after a completed history, touch the
 * same number of index entries and read no event row after 10 and after
 * 1,000 earlier pairs and batches.
 */
export async function wakeIndexWriteBudget(): Promise<Record<number, Record<string, number>>> {
  const { MemoryBuildStore } = await import('../store/memory')
  const { manualClock } = await import('./fixed')
  const repo = 'wake-budget/writes'
  const costs: Record<number, Record<string, number>> = {}
  for (const m of [10, 1_000]) {
    const clock = manualClock('2026-11-23T00:00:00.000Z')
    const store = new MemoryBuildStore({ clock })
    const maintenance = (Reflect.get(store, 'wakeIndex') as { maintenance: { examined: number } })
      .maintenance
    await store.createBuild({ slug: 'node', repo, created: wakeCreated('node') as never })
    await store.append(
      'node',
      wakeWrite('optimization.objective-accepted', {
        objective: {
          purpose: 'p95 latency',
          metric: {
            kind: 'command',
            command: 'bun bench.ts',
            direction: 'minimize',
            samples: 3,
            harness: ['bench/**'],
          },
          target: { epsilon: { relative: 0.03 } },
          budget: { maxHours: 10_000 },
          stop: { mode: 'abort' },
          proposer: { concurrency: 2 },
        },
        revision: 1,
        harnessPin: WAKE_SHA('a'),
        specRev: 0,
      }),
    )
    const ticket = { source: 'file', id: 'T-1' }
    let n = 0
    const rejection = async (i: number) => {
      await store.append(
        'node',
        wakeWrite('attempt.settled', {
          attempt: { proposal: `p${i}`, ticket },
          outcome: 'declined',
        }),
      )
      await store.append(
        'node',
        wakeWrite('attempt.ticket-rejected', { proposal: `p${i}`, ticket, state: 'rejected' }),
      )
    }
    const attachment = async () => {
      const hosted = await store.append(
        'node',
        wakeWrite(
          'pr-attachment.hosted',
          {
            designationSeq: 1,
            asset: {
              provider: 'github-release',
              repository: 'acme/assets',
              releaseId: 1,
              assetId: 2,
              url: 'https://example.invalid/a.png',
            },
          },
          KERNEL,
        ),
      )
      await store.append('node', wakeWrite('pr-attachment.reclaimed', { hostedSeq: hosted.seq }))
    }
    const activity = async () => {
      clock.advance(60_000)
      const now = clock().toISOString()
      const before = new Date(clock().getTime() - 30_000).toISOString()
      n += 2
      await store.append(
        'node',
        wakeWrite('optimization.activity-recorded', {
          facts: [
            { build: 'att', n: n - 1, instance: `a${n}`, kind: 'started', at: before },
            { build: 'att', n, instance: `a${n}`, kind: 'ended', at: now },
          ],
          accounted: { att: n },
          watermark: now,
        }),
      )
    }
    const publication = (i: number) =>
      store.append(
        'node',
        wakeWrite(
          'node.rewritten',
          { id: `tx${i}`, previous: WAKE_SHA('a'), head: i.toString(16).padStart(40, '0') },
          KERNEL,
        ),
      )
    for (let i = 0; i < m; i++) {
      await rejection(i)
      await attachment()
      await activity()
      await publication(i)
    }
    await store.createBuild({ slug: 'done', repo, created: wakeCreated('work') as never })
    for (let i = 0; i < m; i++)
      await store.append(
        'done',
        wakeWrite('build.priority-set', { priority: 'urgent' }, humanActor('ops')),
      )
    await store.append('done', wakeWrite('build.completed', { outcome: 'abandoned' }))
    const run: Record<string, number> = {}
    const measure = async (name: string, write: () => Promise<void>) => {
      maintenance.examined = 0
      const metrics = await measureStoreReads(store, write)
      expect(metrics.rows).toBe(0)
      run[name] = maintenance.examined
    }
    await measure('rejection', () => rejection(m))
    await measure('attachment', attachment)
    await measure('activity', activity)
    await measure('publication', async () => {
      await publication(m)
    })
    await measure('abort', async () => {
      await store.append('done', wakeWrite('build.aborted', {}, KERNEL))
    })
    // The v2 facts and an idle verdict: a wait, a live PR, a parent move.
    await measure('wait', async () => {
      await store.append(
        'node',
        wakeWrite('wait.entered', {
          id: `w${m}`,
          escalation: `e${m}`,
          tickets: [ticket],
          reason: 'needs T-2',
          question: 'end the wait?',
        }),
      )
    })
    await measure('pr', async () => {
      await store.append(
        'node',
        wakeWrite('pr.opened', {
          pr: { number: 7, url: 'https://example.invalid/7', headSha: WAKE_SHA('c') },
        }),
      )
    })
    // A node's merge marks it unrecorded; its contribution confirms it.
    await measure('readinessFact', async () => {
      await store.append('node', wakeWrite('pr.closed', {}))
    })
    await measure('landingMerge', async () => {
      await store.append('node', wakeWrite('pr.merged', { sha: WAKE_SHA('b') }))
    })
    await measure('landingContribution', async () => {
      await store.append(
        'node',
        wakeWrite('node.contribution-recorded', {
          landing: WAKE_SHA('b'),
          head: WAKE_SHA('c'),
          base: WAKE_SHA('d'),
          identities: ['build:a', 'build:b'],
        }),
      )
    })
    await measure('reparent', async () => {
      await store.append(
        'node',
        wakeWrite('node.parent-requested', {
          id: 'pc',
          old: { target: null, branch: 'main' },
          next: { target: { ticket, build: 'parent' }, branch: 'ab/parent' },
          revision: 'r1',
        }),
      )
    })
    const { position } = (await store.listBuildsChangedSince(repo, '0')).builds.find(
      (build) => build.slug === 'node',
    )!
    await measure('slotIdle', async () => {
      expect(await store.recordSlotIdle(repo, 'node', { position, rules: 'r1' })).toBe(true)
    })
    await measure('slotErased', async () => {
      await store.append(
        'node',
        wakeWrite('build.priority-set', { priority: 'urgent' }, humanActor('ops')),
      )
    })
    costs[m] = run
  }
  expect(costs[1_000]).toEqual(costs[10]!)
  return costs
}

const MERGED_LISTING_WALKS = new Set(['mergedAll', 'mergedSince', 'mergedWindow', 'mergedEmpty'])

/**
 * A filtered build page costs what its page costs: at most `limit + 1` listing
 * entries and no event row, the same at 100 and 100,000 builds, however many
 * builds match. Covers a rare filter matching only the oldest builds, a rare
 * activity window, a large active set, a rare kind inside it, an empty
 * intersection and later pages. The merged listing (`listMergedBuildsPage`)
 * is held to the same bound, unbounded, from a recent `since`, inside a
 * `since`/`until` window deep in history and over an empty window. Returns
 * each request's page costs by size.
 */
export async function filteredBuildPageReadBudget(): Promise<
  Record<number, Record<string, BuildFeedReadCost[]>>
> {
  const { MemoryBuildStore } = await import('../store/memory')
  type Store = import('../store/memory').MemoryBuildStore
  type Options = import('../store/build-feed').BuildPageOptions
  const repo = 'filtered-budget/repo'
  const slug = (i: number) => `lf-${String(i).padStart(6, '0')}`
  const t0 = '2026-11-24T00:00:00.000Z'
  const t1 = '2026-11-24T01:00:00.000Z'
  const t2 = '2026-11-24T02:00:00.000Z'
  const nodes = 30
  const range = (from: number, to: number) =>
    Array.from({ length: from - to + 1 }, (_, i) => slug(from - i))
  const measure = async (store: Store, opts: Options) => {
    const feedReads = Reflect.get(store, 'feedReads') as { examined: number }
    feedReads.examined = 0
    let page: import('../store/build-feed').BuildPage | undefined
    const metrics = await measureStoreReads(store, async () => {
      page = await store.listBuildsPage(repo, opts)
    })
    const cost: BuildFeedReadCost = {
      calls: metrics.calls,
      rows: metrics.rows,
      repoRows: metrics.repoRows,
      bytes: metrics.bytes,
      examined: feedReads.examined,
    }
    return { page: page!, cost }
  }
  /** Pages of one request, checked against their expected slugs; the last
   * expected page is the final one unless `more` says the walk stops early. */
  const walk = async (store: Store, opts: Options, expected: string[][], more = false) => {
    const costs: BuildFeedReadCost[] = []
    let cursor: string | undefined
    for (const [index, slugs] of expected.entries()) {
      const { page, cost } = await measure(store, {
        ...opts,
        ...(cursor === undefined ? {} : { cursor }),
      })
      expect(page.builds.map((build) => build.slug)).toEqual(slugs)
      expect(page.next === null).toBe(!more && index === expected.length - 1)
      cursor = page.next ?? undefined
      costs.push(cost)
    }
    return costs
  }

  /** The same walk over `listMergedBuildsPage`. */
  const walkMerged = async (
    store: Store,
    opts: import('../store/build-feed').MergedBuildPageOptions,
    expected: string[][],
  ) => {
    const costs: BuildFeedReadCost[] = []
    let cursor: string | undefined
    for (const [index, slugs] of expected.entries()) {
      const feedReads = Reflect.get(store, 'feedReads') as { examined: number }
      feedReads.examined = 0
      let page: import('../store/build-feed').MergedBuildPage | undefined
      const metrics = await measureStoreReads(store, async () => {
        page = await store.listMergedBuildsPage(repo, {
          ...opts,
          ...(cursor === undefined ? {} : { cursor }),
        })
      })
      expect(page!.builds.map((build) => build.record.slug)).toEqual(slugs)
      expect(page!.next === null).toBe(index === expected.length - 1)
      cursor = page!.next ?? undefined
      costs.push({
        calls: metrics.calls,
        rows: metrics.rows,
        repoRows: metrics.repoRows,
        bytes: metrics.bytes,
        examined: feedReads.examined,
      })
    }
    return costs
  }

  const sizes = [100, 100_000] as const
  const costs: Record<number, Record<string, BuildFeedReadCost[]>> = {}
  for (const n of sizes) {
    let now = t0
    const store = new MemoryBuildStore({ clock: () => new Date(now) })
    // The oldest builds are merged nodes; every later build is a plain leaf.
    for (let i = 0; i < n; i++)
      await store.createBuild({
        slug: slug(i),
        repo,
        ...(i < nodes
          ? {
              created: {
                actor: DISPATCHER,
                type: 'build.created' as const,
                payload: {
                  ticket: { source: 'file' as const, id: slug(i) },
                  repo,
                  baseBranch: 'main',
                  kind: 'node' as const,
                },
              },
            }
          : {}),
      })
    for (let i = 0; i < nodes; i++)
      await store.append(slug(i), {
        actor: DISPATCHER,
        type: 'build.completed',
        payload: { outcome: 'merged' },
      })
    // Three old builds are active again at t1.
    now = t1
    for (const i of [1, 2, 3])
      await store.append(slug(i), { actor: KERNEL, type: 'build.aborted', payload: {} })
    const recent = [slug(3), slug(2), slug(1)]
    const oldNodes = [range(29, 5), range(4, 0)]
    costs[n] = {
      node: await walk(store, { kind: 'node' }, oldNodes),
      merged: await walk(store, { outcome: 'merged' }, oldNodes),
      mergedNode: await walk(store, { kind: 'node', outcome: 'merged' }, oldNodes),
      mergedLeaf: await walk(store, { kind: 'leaf', outcome: 'merged' }, [[]]),
      recent: await walk(store, { activeSince: t1 }, [recent]),
      active: await walk(
        store,
        { activeSince: t0 },
        [[...recent, ...range(n - 1, n - 22)], range(n - 23, n - 47)],
        true,
      ),
      activeNode: await walk(store, { activeSince: t0, kind: 'node' }, [
        [...recent, ...range(29, 8)],
        [...range(7, 4), slug(0)],
      ]),
      recentLeaf: await walk(store, { activeSince: t1, kind: 'leaf' }, [[]]),
    }
    // The merged listing: thirty leaves merge a minute apart after the nodes,
    // so merge order differs from creation and update order.
    const mergedAt = (i: number) => new Date(Date.parse(t2) + i * 60_000).toISOString()
    for (let i = nodes; i < 2 * nodes; i++) {
      now = mergedAt(i)
      await store.append(slug(i), {
        actor: DISPATCHER,
        type: 'build.completed',
        payload: { outcome: 'merged' },
      })
    }
    Object.assign(costs[n]!, {
      mergedAll: await walkMerged(store, {}, [
        range(59, 35),
        [...range(34, 30), ...range(29, 10)],
        range(9, 0),
      ]),
      mergedSince: await walkMerged(store, { since: mergedAt(50) }, [range(59, 50)]),
      mergedWindow: await walkMerged(store, { since: t0, until: mergedAt(40) }, [
        [...range(39, 30), ...range(29, 15)],
        range(14, 0),
      ]),
      mergedEmpty: await walkMerged(store, { since: mergedAt(45), until: mergedAt(45) }, [[]]),
    })
  }
  for (const n of sizes)
    for (const [name, pages] of Object.entries(costs[n]!))
      for (const cost of pages) {
        // `snapshot` is the memory store copying each returned record.
        const { snapshot: copies = 0, ...reads } = cost.calls
        expect(reads).toEqual(
          MERGED_LISTING_WALKS.has(name) ? { listMergedBuildsPage: 1 } : { listBuildsPage: 1 },
        )
        expect(copies).toBeLessThanOrEqual(25)
        expect(cost.rows).toBe(0)
        expect(cost.repoRows).toBe(0)
        expect(cost.examined).toBeLessThanOrEqual(
          name === 'recent'
            ? 4
            : name === 'mergedLeaf' || name === 'recentLeaf' || name === 'mergedEmpty'
              ? 1
              : 26,
        )
      }
  const shape = (pages: BuildFeedReadCost[]) =>
    pages.map(({ calls, rows, repoRows, examined }) => ({ calls, rows, repoRows, examined }))
  for (const name of Object.keys(costs[sizes[0]]!))
    expect(shape(costs[sizes[1]]![name]!)).toEqual(shape(costs[sizes[0]]![name]!))
  return costs
}

/** What one measured rollup read cost (SPEC §7.7). */
export interface RollupReadCost {
  calls: Record<string, number>
  rows: number
  repoRows: number
  /** Feed entries the memory store visited to answer `listBuildsChangedSince`. */
  examined: number
  /** `listBuildsChangedSince` positions the read asked from. */
  feedFrom: string[]
}

/** One measured rollup read on a memory store: its answer and cost. Every
 * event read it makes is appended to `reads`. */
async function measureRollupRead(
  store: import('../store/memory').MemoryBuildStore,
  scope: { kind: 'rollup'; repo: string },
  request: ReducerValueRequestLike,
  reads: { slug: string; seq: number }[],
): Promise<{ value: unknown; cost: RollupReadCost }> {
  const feedReads = Reflect.get(store, 'feedReads') as { examined: number }
  feedReads.examined = 0
  const feedFrom: string[] = []
  const feed = store.listBuildsChangedSince.bind(store)
  Reflect.set(store, 'listBuildsChangedSince', (target: string, since: string) => {
    feedFrom.push(since)
    return feed(target, since)
  })
  let value: unknown
  try {
    const metrics = await measureStoreReads(store, async () => {
      value = (await store.getReducerValue(scope, request)).value
    })
    reads.push(...metrics.read)
    return {
      value,
      cost: {
        calls: metrics.calls,
        rows: metrics.rows,
        repoRows: metrics.repoRows,
        examined: feedReads.examined,
        feedFrom,
      },
    }
  } finally {
    Reflect.deleteProperty(store, 'listBuildsChangedSince')
  }
}

/**
 * The `stepDurations` rollup costs what changed (RFC 0007 §9, SPEC §7.7): at
 * 100 and at 10,000 builds, an idle read reads zero event rows and makes no
 * feed query, including across a retention boundary; a read after changes
 * reads exactly the changed builds' new events through one feed query, the
 * same at both sizes; and each build's log is reduced once per rollup key,
 * ever: a second key and a fresh process's serialization reuse the saved
 * build values. Returns each size's measured costs.
 */
export async function rollupReadBudget(): Promise<
  Record<
    number,
    {
      first: RollupReadCost
      idle: RollupReadCost
      oneChange: RollupReadCost
      fiveChanges: RollupReadCost
      secondKey: RollupReadCost
      fresh: RollupReadCost
      retention: RollupReadCost
    }
  >
> {
  const { MemoryBuildStore } = await import('../store/memory')
  const { KeyedMutex } = await import('../store/rollups')
  const { agentActor } = await import('../events/envelope')
  const { manualClock } = await import('./fixed')
  type Store = import('../store/memory').MemoryBuildStore
  const repo = 'rollup-budget/repo'
  const scope = { kind: 'rollup', repo } as const
  const slug = (i: number) => `rollup-${String(i).padStart(5, '0')}`
  const planPair = async (store: Store, target: string, round: number, advance: () => void) => {
    await store.append(target, { actor: KERNEL, type: 'plan.started', payload: { round } })
    advance()
    await store.append(target, {
      actor: agentActor('plan', 'session'),
      type: 'plan.completed',
      payload: { round, artifact: { kind: 'plan', rev: 0 } },
    })
  }
  const results: Awaited<ReturnType<typeof rollupReadBudget>> = {}
  for (const n of [100, 10_000]) {
    const clock = manualClock('2026-11-23T00:00:00.000Z')
    const store = new MemoryBuildStore({ clock })
    const tick = () => clock.advance(60_000)
    for (let i = 0; i < n; i++) {
      await store.createBuild({ slug: slug(i), repo })
      await planPair(store, slug(i), 1, () => {})
      await store.append(slug(i), {
        actor: DISPATCHER,
        type: 'build.completed',
        payload: { outcome: 'merged' },
      })
    }
    const reads: { slug: string; seq: number }[] = []
    const measure = (request: ReducerValueRequestLike) =>
      measureRollupRead(store, scope, request, reads)
    const request = { reducer: 'stepDurations', read: { window: 'all' } }
    const first = await measure(request)
    const count = (value: unknown) =>
      (value as { steps: { step: string; count: number }[] }).steps.find(
        (step) => step.step === 'plan',
      )?.count ?? 0
    expect(count(first.value)).toBe(n)
    const idle = await measure(request)
    expect(idle.value).toEqual(first.value)

    tick()
    await planPair(store, slug(n / 2), 2, tick)
    const oneChange = await measure(request)
    expect(count(oneChange.value)).toBe(n + 1)

    for (let i = 0; i < 5; i++) await planPair(store, slug(i * 7), 2, tick)
    const fiveChanges = await measure(request)
    expect(count(fiveChanges.value)).toBe(n + 6)

    const secondKey = await measure({ ...request, args: { outcome: 'all' } })
    expect(count(secondKey.value)).toBe(n + 6)

    // A fresh process carries no in-memory state: only the saved rows.
    Reflect.set(store, 'rollupLocks', new KeyedMutex())
    const fresh = await measure(request)
    expect(fresh.value).toEqual(fiveChanges.value)

    // Idle across the retention boundary of the oldest day.
    clock.advance(402 * 86_400_000)
    const retention = await measure(request)
    expect(count(retention.value)).toBe(0)

    // Each build's log is reduced once, ever, across every read above.
    const firstRows = new Map<string, number>()
    for (const read of reads)
      if (read.seq === 1) firstRows.set(read.slug, (firstRows.get(read.slug) ?? 0) + 1)
    expect(firstRows.size).toBe(n)
    expect([...firstRows.values()].every((times) => times === 1)).toBe(true)

    for (const cost of [idle.cost, fresh.cost, retention.cost]) {
      expect(cost.rows).toBe(0)
      expect(cost.repoRows).toBe(0)
      expect(cost.feedFrom).toEqual([])
      expect(cost.calls.listBuildsChangedSince ?? 0).toBe(0)
    }
    expect(first.cost.feedFrom).toEqual(['0'])
    expect(oneChange.cost.rows).toBe(2)
    expect(oneChange.cost.feedFrom).toHaveLength(1)
    expect(fiveChanges.cost.rows).toBe(5 * oneChange.cost.rows)
    expect(fiveChanges.cost.feedFrom).toHaveLength(1)
    // The second key's first computation reuses every saved build value.
    expect(secondKey.cost.rows).toBe(0)
    expect(secondKey.cost.feedFrom).toEqual(['0'])
    results[n] = {
      first: first.cost,
      idle: idle.cost,
      oneChange: oneChange.cost,
      fiveChanges: fiveChanges.cost,
      secondKey: secondKey.cost,
      fresh: fresh.cost,
      retention: retention.cost,
    }
  }
  const flat = ({ calls, rows, repoRows, examined }: RollupReadCost) => ({
    calls,
    rows,
    repoRows,
    examined,
  })
  for (const axis of ['idle', 'oneChange', 'fiveChanges', 'fresh', 'retention'] as const)
    expect(flat(results[10_000]![axis])).toEqual(flat(results[100]![axis]))
  return results
}

type ReducerValueRequestLike = import('../store/reducer-values').ReducerValueRequest

/**
 * The `buildRoster` rollup (SPEC §7.7) costs O(live builds + 50) from a fresh
 * process, not O(all builds): at 100 and at 100,000 builds (5 live, the rest
 * finished, the newest 50 completions identical at both sizes), an idle read
 * and a fresh process's read make no feed query and read zero event rows; one
 * completion and one new build read only their new rows through one feed
 * query; each build's log is reduced once, ever; and the saved accumulator
 * holds exactly 50 finished and 5 live entries, byte for byte the same size at
 * both sizes. Returns each size's measured costs.
 */
export async function buildRosterReadBudget(): Promise<
  Record<
    number,
    {
      first: RollupReadCost
      idle: RollupReadCost
      fresh: RollupReadCost
      oneCompletion: RollupReadCost
      newBuild: RollupReadCost
      accBytes: number
    }
  >
> {
  const { MemoryBuildStore } = await import('../store/memory')
  const { KeyedMutex, resolveRollupValue } = await import('../store/rollups')
  const { manualClock } = await import('./fixed')
  type Roster = import('../kernel/build-roster').BuildRosterValue
  type RosterAcc = import('../kernel/build-roster').BuildRosterAcc
  type Store = import('../store/memory').MemoryBuildStore
  const repo = 'roster-budget/repo'
  const scope = { kind: 'rollup', repo } as const
  const request = { reducer: 'buildRoster' }
  const end = Date.parse('2026-11-24T00:00:00.000Z')
  const minute = 60_000
  // Finished rank 0 is the newest completion, at `end`.
  const done = (rank: number) => `done-${String(rank).padStart(6, '0')}`
  const live = (i: number) => `live-${i}`
  // Seq 1 of every build, as `createBuild` writes it in production.
  const create = (store: Store, slug: string) =>
    store.createBuild({
      slug,
      repo,
      created: {
        actor: DISPATCHER,
        type: 'build.created',
        payload: { ticket: { source: 'file', id: slug, title: slug }, repo, baseBranch: 'main' },
      },
    })
  const results: Awaited<ReturnType<typeof buildRosterReadBudget>> = {}
  for (const n of [100, 100_000]) {
    const clock = manualClock(new Date(end).toISOString())
    const store = new MemoryBuildStore({ clock })
    const finished = n - 5
    for (let rank = finished - 1; rank >= 0; rank--) {
      clock.set(new Date(end - rank * minute).toISOString())
      await create(store, done(rank))
      // Every fourth build aborts; the rest merge.
      await (rank % 4 === 3
        ? store.append(done(rank), { actor: KERNEL, type: 'build.aborted', payload: {} })
        : store.append(done(rank), {
            actor: DISPATCHER,
            type: 'build.completed',
            payload: { outcome: 'merged' },
          }))
    }
    for (let i = 0; i < 5; i++) {
      clock.advance(minute)
      await create(store, live(i))
    }
    const reads: { slug: string; seq: number }[] = []
    const measure = async () => {
      const { value, cost } = await measureRollupRead(store, scope, request, reads)
      return { value: value as Roster, cost }
    }
    const first = await measure()
    expect(first.value.live.map((entry) => entry.slug)).toEqual([0, 1, 2, 3, 4].map(live))
    expect(first.value.finished.map((entry) => entry.slug)).toEqual(
      Array.from({ length: 10 }, (_, rank) => done(rank)),
    )
    const idle = await measure()
    expect(idle.value).toEqual(first.value)

    // A fresh process carries no in-memory state: only the saved rows.
    Reflect.set(store, 'rollupLocks', new KeyedMutex())
    const fresh = await measure()
    expect(fresh.value).toEqual(first.value)

    clock.advance(minute)
    await store.append(live(2), {
      actor: DISPATCHER,
      type: 'build.completed',
      payload: { outcome: 'merged' },
    })
    const oneCompletion = await measure()
    expect(oneCompletion.value.finished[0]).toEqual({
      slug: live(2),
      kind: 'work',
      outcome: 'merged',
      completedAt: clock().toISOString(),
    })
    expect(oneCompletion.value.live).toHaveLength(4)

    clock.advance(minute)
    await create(store, live(5))
    const newBuild = await measure()
    expect(newBuild.value.live.map((entry) => entry.slug)).toEqual([0, 1, 3, 4, 5].map(live))
    expect(newBuild.value.finished).toHaveLength(10)

    // Each build's log is reduced once, ever, across every read above.
    const firstRows = new Map<string, number>()
    for (const read of reads)
      if (read.seq === 1) firstRows.set(read.slug, (firstRows.get(read.slug) ?? 0) + 1)
    expect(firstRows.size).toBe(n + 1)
    expect([...firstRows.values()].every((times) => times === 1)).toBe(true)

    expect(first.cost.feedFrom).toEqual(['0'])
    for (const cost of [idle.cost, fresh.cost]) {
      expect(cost.rows).toBe(0)
      expect(cost.repoRows).toBe(0)
      expect(cost.feedFrom).toEqual([])
      expect(cost.calls.listBuildsChangedSince ?? 0).toBe(0)
    }
    expect(oneCompletion.cost.rows).toBe(1)
    expect(oneCompletion.cost.feedFrom).toHaveLength(1)
    expect(newBuild.cost.rows).toBe(1)
    expect(newBuild.cost.feedFrom).toHaveLength(1)

    // The saved value is bounded by the live builds and the history cap.
    const { key } = resolveRollupValue(repo, request)
    const snapshots: Map<string, { state: { acc: RosterAcc } }> = Reflect.get(store, 'snapshots')
    const row = snapshots.get(`rollup:${repo}\u0000${key}`)!
    expect(row.state.acc.finished).toHaveLength(50)
    expect(Object.keys(row.state.acc.live)).toHaveLength(5)
    results[n] = {
      first: first.cost,
      idle: idle.cost,
      fresh: fresh.cost,
      oneCompletion: oneCompletion.cost,
      newBuild: newBuild.cost,
      accBytes: JSON.stringify(row.state.acc).length,
    }
  }
  const flat = ({ calls, rows, repoRows, examined }: RollupReadCost) => ({
    calls,
    rows,
    repoRows,
    examined,
  })
  const [small, large] = [results[100]!, results[100_000]!]
  for (const axis of ['idle', 'fresh', 'oneCompletion', 'newBuild'] as const)
    expect(flat(large[axis])).toEqual(flat(small[axis]))
  expect(large.accBytes).toBe(small.accBytes)
  return results
}

/** Fresh remote clients get the server's canonical rollup in one request each
 * and never make the backing store read event rows after its first
 * computation. Callers instrument the backing store's event rows and count
 * the client's requests by path. */
export async function rollupRemoteReadBudget(opts: {
  backing: BuildStore
  fresh: () => BuildStore
  repo: string
  reset: () => void
  eventRows: () => number
  requests: () => string[]
  /** The rollup read; defaults to every build's step durations. */
  request?: ReducerValueRequestLike
}): Promise<void> {
  const scope = { kind: 'rollup', repo: opts.repo } as const
  const request = opts.request ?? {
    reducer: 'stepDurations',
    args: { outcome: 'all' },
    read: { window: 'all' },
  }
  const { catalogIdentity: _, ...expected } = await opts.backing.getReducerValue(scope, request)
  opts.reset()
  const before = opts.requests().length
  for (let i = 0; i < 3; i++) {
    const client = opts.fresh()
    const { catalogIdentity: __, ...answer } = await client.getReducerValue(scope, request)
    expect(answer).toEqual(expected)
    await client.close()
  }
  const made = opts.requests().slice(before)
  expect(made).toEqual(Array(3).fill(`/repos/${encodeURIComponent(opts.repo)}/rollup-values`))
  expect(opts.eventRows()).toBe(0)
}

/** One measured analytics request: the store calls the source made, by
 * method, its build-scope reads by slug, its listing options, and the event
 * rows the store read to answer. */
export interface WebAnalyticsReadCost {
  calls: Record<string, number>
  timelines: string[]
  listings: import('../store/build-feed').BuildPageOptions[]
  rows: number
  repoRows: number
  read: { slug: string; seq: number }[]
}

/**
 * The web analytics source costs what changed (SPEC §14, RFC 0007 §9.3): at
 * 100 and at 10,000 builds, with the rollup and timelines already saved, a
 * request reads one rollup value, one filtered listing page and at most 25
 * saved timelines; a repeat reads only the change position; settled
 * timelines are served from memory; a UTC day rolling over re-reads the
 * rollup and the listing but no timeline; a live change re-reads exactly the
 * changed build; a repository-only change reads one feed query; and no
 * request reads an event row it did not need or any history. Returns each
 * size's measured costs.
 */
export async function webAnalyticsReadBudget(): Promise<
  Record<number, Record<string, WebAnalyticsReadCost>>
> {
  const { MemoryBuildStore } = await import('../store/memory')
  const { WebAnalyticsSource, GANTT_PAGE_SIZE } = await import('../web/analytics-source')
  const { agentActor } = await import('../events/envelope')
  const { manualClock } = await import('./fixed')
  type Store = import('../store/memory').MemoryBuildStore
  type Query = import('../web/protocol').WebAnalyticsQuery
  const repo = 'web-analytics-budget/repo'
  const defaults: Query = { window: '7d', outcome: 'merged', kind: 'leaf' }
  const everything: Query = { window: '7d', outcome: 'all', kind: 'all' }
  const MIN = 60_000

  const seedBuild = async (
    store: Store,
    clock: ReturnType<typeof manualClock>,
    slug: string,
    opts: { kind?: 'node'; outcome?: 'merged' | 'closed-unmerged' },
  ) => {
    await store.createBuild({
      slug,
      repo,
      ticket: { source: 'file', id: slug, title: `Build ${slug}` },
      created: {
        actor: DISPATCHER,
        type: 'build.created',
        payload: {
          ticket: { source: 'file', id: slug },
          repo,
          baseBranch: 'main',
          ...(opts.kind !== undefined ? { kind: opts.kind } : {}),
        },
      },
    })
    await store.append(slug, { actor: KERNEL, type: 'plan.started', payload: { round: 1 } })
    clock.advance(MIN)
    if (opts.outcome === undefined) return
    await store.append(slug, {
      actor: agentActor('plan', 'session'),
      type: 'plan.completed',
      payload: { round: 1, artifact: { kind: 'plan', rev: 0 } },
    })
    await store.append(slug, {
      actor: DISPATCHER,
      type: 'build.completed',
      payload: { outcome: opts.outcome },
    })
    clock.advance(MIN)
  }

  const results: Record<number, Record<string, WebAnalyticsReadCost>> = {}
  for (const n of [100, 10_000]) {
    const clock = manualClock('2026-10-01T00:00:00.000Z')
    const store = new MemoryBuildStore({ clock })
    await store.ensureRepo(repo)
    // Most builds are old, half of them unmerged: the default filters are rare.
    const old = n - 47
    for (let i = 0; i < old; i++)
      await seedBuild(store, clock, `old-${String(i).padStart(5, '0')}`, {
        outcome: i % 2 === 0 ? 'merged' : 'closed-unmerged',
      })
    // Four merged leaves whose plan closed on the window's first day.
    clock.set('2026-11-13T12:00:00.000Z')
    const edge = Array.from({ length: 4 }, (_, i) => `edge-${i}`)
    for (const slug of edge) await seedBuild(store, clock, slug, { outcome: 'merged' })
    // Thirty recent merged leaves, interleaved with merged nodes and closed leaves.
    clock.set('2026-11-20T10:00:00.000Z')
    const recent: string[] = []
    for (let i = 0; i < 30; i++) {
      const slug = `recent-${String(i).padStart(2, '0')}`
      recent.push(slug)
      await seedBuild(store, clock, slug, { outcome: 'merged' })
      if (i % 6 === 0) {
        await seedBuild(store, clock, `node-${i}`, { kind: 'node', outcome: 'merged' })
        await seedBuild(store, clock, `closed-${i}`, { outcome: 'closed-unmerged' })
      }
    }
    // Three live builds, created last.
    const live = ['live-0', 'live-1', 'live-2']
    for (const slug of live) await seedBuild(store, clock, slug, {})
    clock.set('2026-11-20T23:30:00.000Z')
    // The canonical values exist before any request: every key the budget
    // asks for, and through them every build's saved timeline.
    for (const args of [
      { outcome: 'merged', kind: 'leaf' },
      { outcome: 'merged', kind: 'node' },
      { outcome: 'all', kind: 'all' },
    ])
      await store.getReducerValue({ kind: 'rollup', repo }, { reducer: 'stepDurations', args })

    const calls: { name: string; args: unknown[] }[] = []
    const reader = new Proxy(store, {
      get(target, key, receiver) {
        const value = Reflect.get(target, key, receiver)
        if (typeof value !== 'function') return value
        return (...args: unknown[]) => {
          calls.push({ name: String(key), args })
          return Reflect.apply(value, target, args)
        }
      },
    })
    const source = new WebAnalyticsSource(reader, repo, { clock: () => clock().getTime() })
    const measure = async <T>(run: () => Promise<T>): Promise<[T, WebAnalyticsReadCost]> => {
      calls.length = 0
      let answer!: T
      const metrics = await measureStoreReads(store, async () => {
        answer = await run()
      })
      const cost: WebAnalyticsReadCost = {
        calls: {},
        timelines: [],
        listings: [],
        rows: metrics.rows,
        repoRows: metrics.repoRows,
        read: metrics.read,
      }
      for (const call of calls) {
        cost.calls[call.name] = (cost.calls[call.name] ?? 0) + 1
        const scope = call.args[0] as { kind?: string; slug?: string }
        if (call.name === 'getReducerValue' && scope.kind === 'build')
          cost.timelines.push(scope.slug!)
        if (call.name === 'listBuildsPage')
          cost.listings.push(call.args[1] as import('../store/build-feed').BuildPageOptions)
      }
      return [answer, cost]
    }
    const slugs = (answer: import('../web/protocol').WebAnalytics) =>
      answer.gantt.rows.map((row) => row.slug)
    const count = (answer: import('../web/protocol').WebAnalytics) =>
      answer.durations.find((step) => step.step === 'plan')?.count ?? 0
    const costs: Record<string, WebAnalyticsReadCost> = {}

    // (a) A fresh source's first request.
    const [first, firstCost] = await measure(() => source.analytics(defaults))
    expect(firstCost.calls).toEqual({
      getRepoChangePosition: 1,
      getReducerValue: 1 + GANTT_PAGE_SIZE,
      listBuildsPage: 1,
    })
    expect(firstCost.listings).toEqual([
      {
        limit: 25,
        activeSince: '2026-11-13T00:00:00.000Z',
        outcome: 'merged',
        kind: 'leaf',
      },
    ])
    expect(slugs(first)).toEqual([...recent].reverse().slice(0, 25))
    expect(first.windowStart).toBe('2026-11-13T00:00:00.000Z')
    expect(count(first)).toBe(recent.length + edge.length)
    costs.first = firstCost

    // (a′) Other filters: one listing each, a full page when 25 match.
    const [nodes, nodeCost] = await measure(() => source.analytics({ ...defaults, kind: 'node' }))
    expect(nodeCost.calls.listBuildsPage).toBe(1)
    expect(nodes.gantt.rows.every((row) => row.kind === 'node')).toBe(true)
    expect(nodes.gantt.rows).toHaveLength(5)
    expect(nodeCost.listings[0]).toEqual({
      limit: 25,
      activeSince: '2026-11-13T00:00:00.000Z',
      outcome: 'merged',
      kind: 'node',
    })
    const [all, allCost] = await measure(() => source.analytics(everything))
    expect(allCost.calls.listBuildsPage).toBe(1)
    expect(allCost.timelines.length).toBeLessThanOrEqual(GANTT_PAGE_SIZE)
    expect(all.gantt.rows).toHaveLength(GANTT_PAGE_SIZE)
    expect(slugs(all).slice(0, 3)).toEqual([...live].reverse())
    expect(allCost.listings[0]).toEqual({ limit: 25, activeSince: '2026-11-13T00:00:00.000Z' })
    costs.node = nodeCost
    costs.all = allCost

    // (b) The same request again: only the change position.
    const [, repeat] = await measure(() => source.analytics(defaults))
    expect(repeat.calls).toEqual({ getRepoChangePosition: 1 })
    costs.repeat = repeat

    // (c) Page 2 reads its own timelines once; a repeat reads none.
    const [page2, page2Cost] = await measure(() =>
      source.analytics({ ...defaults, page: first.gantt.next! }),
    )
    expect(slugs(page2)).toEqual([...[...recent].reverse().slice(25), ...[...edge].reverse()])
    expect(page2Cost.timelines.sort()).toEqual(slugs(page2).sort())
    const [, page2Again] = await measure(() =>
      source.analytics({ ...defaults, page: first.gantt.next! }),
    )
    expect(page2Again.timelines).toEqual([])
    costs.page2 = page2Cost
    costs.page2Again = page2Again

    // (d) Another window: one rollup and one listing, no timeline read.
    const [, wider] = await measure(() => source.analytics({ ...defaults, window: '30d' }))
    expect(wider.calls).toEqual({
      getRepoChangePosition: 1,
      getReducerValue: 1,
      listBuildsPage: 1,
    })
    costs.wider = wider

    // (d′) A UTC midnight with no write moves the window.
    clock.set('2026-11-21T00:30:00.000Z')
    const [nextDay, nextDayCost] = await measure(() => source.analytics(defaults))
    expect(nextDayCost.calls).toEqual({
      getRepoChangePosition: 1,
      getReducerValue: 1,
      listBuildsPage: 1,
    })
    expect(nextDay.windowStart).toBe('2026-11-14T00:00:00.000Z')
    expect(count(nextDay)).toBe(recent.length)
    const [, sameDay] = await measure(() => source.analytics(defaults))
    expect(sameDay.calls).toEqual({ getRepoChangePosition: 1 })
    costs.nextDay = nextDayCost
    costs.sameDay = sameDay

    // (e) A live build gains an event: one feed query, that build re-read.
    await source.analytics(everything)
    clock.advance(MIN)
    await store.append(live[2]!, {
      actor: agentActor('plan', 'session'),
      type: 'plan.completed',
      payload: { round: 1, artifact: { kind: 'plan', rev: 0 } },
    })
    const [changed, changedCost] = await measure(() => source.analytics(everything))
    expect(changedCost.calls.listBuildsChangedSince).toBe(1)
    expect(changedCost.timelines).toEqual([live[2]!])
    expect(changedCost.read.every((row) => row.slug === live[2])).toBe(true)
    expect(changed.gantt.rows[0]!.segments.find((s) => s.category === 'plan')?.state).toBe('closed')
    costs.changed = changedCost

    // (f) A repository event alone: one feed query, nothing re-read.
    await store.appendRepo(repo, {
      actor: humanActor('budget'),
      type: 'dispatcher.pause-set',
      payload: { enabled: false },
    })
    const [, repository] = await measure(() => source.analytics(everything))
    expect(repository.calls).toEqual({ getRepoChangePosition: 1, listBuildsChangedSince: 1 })
    costs.repository = repository

    // (g) A cached build's timeline: only the change position.
    const [row, cached] = await measure(() => source.timeline(recent[0]!))
    expect(row?.slug).toBe(recent[0])
    expect(cached.calls).toEqual({ getRepoChangePosition: 1 })
    costs.timeline = cached

    for (const [name, cost] of Object.entries(costs)) {
      if (name !== 'changed') expect(cost.rows).toBe(0)
      expect(cost.repoRows).toBe(0)
      for (const call of Object.keys(cost.calls))
        expect([
          'getRepoChangePosition',
          'listBuildsChangedSince',
          'listBuildsPage',
          'getReducerValue',
          'getBuild',
        ]).toContain(call)
    }
    results[n] = costs
  }
  const flat = ({ calls, timelines, rows, repoRows }: WebAnalyticsReadCost) => ({
    calls,
    timelines,
    rows,
    repoRows,
  })
  for (const name of Object.keys(results[100]!))
    expect(flat(results[10_000]![name]!)).toEqual(flat(results[100]![name]!))
  return results
}

/** A leaf whose rejected base an operator's accept-target waived
 * (`target.rewrite-recovered` with `accepted`): repeated idle observations of
 * the unchanged accepted target, by the dispatcher and by a runner enforcing
 * its used baseline, append nothing and read zero event rows at 100 and
 * 100,000 events. The waiver comes from the reduced value already read. */
export async function waivedTargetObservationReadBudget(): Promise<void> {
  const { MemoryBuildStore } = await import('../store/memory')
  const { steppingClock } = await import('./fixed')
  const store = new MemoryBuildStore({ clock: steppingClock() })
  const waivedSlug = 'waived-target'
  const old = 'a'.repeat(40)
  const rewritten = 'b'.repeat(40)
  const forge = new FakeForge()
  forge.seedCommit(old)
  forge.seedCommit(rewritten)
  await store.createBuild({ slug: waivedSlug, repo })
  await store.append(waivedSlug, {
    actor: KERNEL,
    type: 'workspace.provisioned',
    payload: { provider: 'fake', ref: '/ws', branch: 'ab/w', base: { source: 'remote', sha: old } },
  })
  await store.append(waivedSlug, {
    actor: KERNEL,
    type: 'target.rewritten',
    payload: { branch: 'main', previousSha: old, sha: rewritten },
  })
  await store.append(waivedSlug, {
    actor: KERNEL,
    type: 'target.rewrite-recovered',
    payload: {
      branch: 'main',
      previousSha: old,
      sha: rewritten,
      base: old,
      recovery: 'accepted',
      escalation: 'esc-1',
    },
  })
  for (const length of [100, 100_000]) {
    await seedBuildFiller(store, waivedSlug, length)
    const metrics = { historicalRows: 0, tailRows: 0 }
    const boundary = buildEventRows(store, waivedSlug).at(-1)!.seq
    // Warm the reduced value over the new tail once.
    await readBuildFacts(store, waivedSlug)
    const undo = instrumentBuildRows(store, waivedSlug, () => boundary, metrics)
    try {
      for (const enforceUsedBaseline of [false, true, false, true]) {
        const requests = await countStoreRequests(store, async () => {
          expect(
            await observeTarget({
              store,
              forge,
              slug: waivedSlug,
              branch: 'main',
              sha: rewritten,
              enforceUsedBaseline,
              actor: KERNEL,
            }),
          ).toBe('unchanged')
        })
        expect(requests.appendIfCurrent ?? 0).toBe(0)
      }
    } finally {
      undo()
    }
    expect(metrics).toEqual({ historicalRows: 0, tailRows: 0 })
  }
}

/** #1443: a completed merged build whose workspace release is still pending
 * (`releasePending`) is revisited by the janitor on every pass until its
 * cleanup lands. Each such visit reads only that build's saved values: no
 * event row at or below the pass's boundary, and the same reduced reads at
 * 100 and 100,000 events. The digest that clears it advances over the new
 * rows alone, and once released nothing is read for it again. Fresh
 * dispatchers per pass: no per-process cache. */
export async function mergedReleaseReadBudget(): Promise<void> {
  const { MemoryBuildStore } = await import('../store/memory')
  const { WorkspaceRecoveryDeferred } = await import('../ports/workspace/recovery-step')
  const { isWorkDigest } = await import('../processes/repo-view')
  const repo = '/repos/merged-release'
  const slug = 'merged-release'
  const base = 'a'.repeat(40)
  const perPass: Record<number, number[]> = {}
  for (const length of [100, 100_000]) {
    const clock = (() => {
      let now = Date.parse('2026-12-01T00:00:00Z')
      return Object.assign(() => new Date(now), { advance: (ms: number) => (now += ms) })
    })()
    const store = new MemoryBuildStore({ clock })
    await store.ensureRepo(repo)
    const forge = new FakeForge()
    forge.seedBranch('main', base)
    let deferred = true
    const dispatcher = () =>
      new Dispatcher({
        store,
        tickets: new FakeTicketSource([]),
        workspaces: {
          name: 'remote-test',
          preservation: async () => {
            throw new Error('a merged build is never preserved')
          },
          recovery: {
            fence: async () => {
              throw new Error('a merged build is never fenced')
            },
            reap: async () => {
              if (deferred) throw new WorkspaceRecoveryDeferred('cleanup', { remainingMs: 0 })
              return { outcome: 'confirmed', snapshots: { outcome: 'confirmed', deleted: 0 } }
            },
          },
          async provision() {
            throw new Error('not used')
          },
          async release() {},
        },
        forge,
        config: parseConfig('[tickets]\nsource = "file"\nreadyState = "Ready"'),
        repo,
        exec: async () => ({ stdout: `${base}\trefs/heads/main\n`, stderr: '', exitCode: 0 }),
        launchRunner: async () => 'scheduled',
        ids: sequentialIds(),
        clock,
      })
    const pass = async () => {
      clock.advance(60_000)
      await dispatcher().tick({ acceptNewWork: false })
    }
    await store.createBuild({ slug, repo, branch: `ab/${slug}` })
    const append = (type: string, payload: unknown, actor = DISPATCHER) =>
      store.append(slug, { actor, type, payload } as never)
    await append('build.created', {
      ticket: { source: 'fake', id: 'T-1', title: slug },
      repo,
      baseBranch: 'main',
    })
    await append('workspace.provisioned', {
      provider: 'remote-test',
      ref: `${slug}-g0`,
      path: '/remote/workspace',
      branch: `ab/${slug}`,
      base: { source: 'existing', sha: base },
    })
    await append('spec.imported', {
      artifact: { kind: 'spec', rev: 0 },
      ticket: { source: 'fake', id: 'T-1', title: slug },
    })
    await append('finalize.completed', { pr: { number: 3, url: 'u', headSha: 'h' } }, KERNEL)
    await seedBuildFiller(store, slug, length, INERT_BUILD_FILLER)
    forge.setPrState(3, { state: 'merged', sha: 'b'.repeat(40), headSha: 'h' })
    await pass() // completes; the cleanup defers
    let digest = (await readBuildDigests(store, repo)).get(slug)!
    expect(digest.terminal).toBe('done')
    expect(digest.releasePending).toBe(true)
    expect(isWorkDigest(digest)).toBe(true)

    const metrics = { historicalRows: 0, tailRows: 0 }
    let reducerReads = 0
    const getReducerValue = store.getReducerValue.bind(store)
    store.getReducerValue = async (...args) => {
      reducerReads++
      return getReducerValue(...args)
    }
    let boundary = buildEventRows(store, slug).at(-1)!.seq
    await pass() // warm durable projections
    const restore = instrumentBuildRows(store, slug, () => boundary, metrics)
    perPass[length] = []
    for (let visit = 0; visit < 3; visit++) {
      boundary = buildEventRows(store, slug).at(-1)!.seq
      metrics.historicalRows = metrics.tailRows = reducerReads = 0
      await pass()
      perPass[length]!.push(reducerReads)
      expect(metrics.historicalRows).toBe(0)
    }
    expect(new Set(perPass[length]).size).toBe(1)

    // The release lands: the digest advances over the new rows alone and
    // drops the build from the work set.
    deferred = false
    boundary = buildEventRows(store, slug).at(-1)!.seq
    await pass()
    metrics.historicalRows = metrics.tailRows = 0
    digest = (await readBuildDigests(store, repo)).get(slug)!
    expect(digest.releasePending).toBeUndefined()
    expect(isWorkDigest(digest)).toBe(false)
    expect(metrics.historicalRows).toBe(0)

    // Released and settled: later passes read nothing of it.
    boundary = Number.POSITIVE_INFINITY
    await pass()
    metrics.historicalRows = metrics.tailRows = 0
    for (let idle = 0; idle < 2; idle++) await pass()
    expect(metrics).toEqual({ historicalRows: 0, tailRows: 0 })
    restore()
    Reflect.deleteProperty(store, 'getReducerValue')
  }
  expect(perPass[100]).toEqual(perPass[100_000])
}

/** GitHub #1509: while webhook delivery is verified, a pass inside the forge
 * safety-poll interval visits no build that waits on the forge, and reads no
 * build or repository row; a safety poll that finds a change makes one tail
 * read from the build's previous visit, whose size does not grow with the
 * build's history or the repository's delivery history. */
export async function webhookSafetyPollReadBudget(): Promise<void> {
  const { MemoryBuildStore } = await import('../store/memory')
  const repo = '/repos/webhook-health'
  const base = 'a'.repeat(40)
  const moved = 'd'.repeat(40)
  const config = parseConfig('[tickets]\nsource = "file"\nreadyState = "Ready"\n')
  const poll = config.policy.forgeSafetyPollSeconds * 1000
  async function world(length: number, deliveries: number) {
    let now = Date.parse('2026-12-01T00:00:00.000Z')
    const clock = () => new Date(now)
    const store = new MemoryBuildStore({ clock })
    await store.ensureRepo(repo)
    const slug = 'leaf'
    const ticket = { source: 'fake', id: 'T-leaf', title: slug }
    await store.createBuild({ slug, repo, branch: `ab/${slug}` })
    const writes = [
      [DISPATCHER, 'build.created', { ticket, repo, baseBranch: 'main' }],
      [
        DISPATCHER,
        'workspace.provisioned',
        {
          provider: 'fake',
          ref: `${slug}-g0`,
          path: '/ws/leaf',
          branch: `ab/${slug}`,
          base: { source: 'existing', sha: base },
        },
      ],
      [DISPATCHER, 'spec.imported', { artifact: { kind: 'spec', rev: 0 }, ticket }],
      [DISPATCHER, 'target.moved', { branch: 'main', sha: base }],
      [DISPATCHER, 'slot.admitted', {}],
      [KERNEL, 'runner.attached', { instance: `${slug}-1`, host: 'local' }],
      [
        DISPATCHER,
        'execution.started',
        { provider: 'fake', workspaceRef: `${slug}-g0`, instance: `${slug}-1` },
      ],
      [
        KERNEL,
        'finalize.completed',
        { pr: { number: 1, url: 'https://fake.forge/pr/1', headSha: 'b'.repeat(40) } },
      ],
      [
        DISPATCHER,
        'execution.ended',
        { instance: `${slug}-1`, workspaceRef: `${slug}-g0`, outcome: 'completed', exitCode: 0 },
      ],
    ] as const
    for (const [actor, type, payload] of writes)
      await store.append(slug, { actor, type, payload } as never)
    await seedBuildFiller(store, slug, length, INERT_BUILD_FILLER)
    await seedRepoFiller(store, repo, deliveries, {
      actor: { kind: 'ingester', source: 'github-webhook' },
      type: 'forge.webhook-received',
      payload: { forge: 'github', event: 'push', deliveryId: 'd-1' },
    })
    const forge = new FakeForge()
    forge.seedBranch('main', base)
    forge.seedCommit(base)
    forge.seedCommit(moved, [base])
    forge.setPrState(1, { state: 'open', mergeable: true })
    const tick = async () => {
      const dispatcher = new Dispatcher({
        store,
        tickets: new FakeTicketSource([]),
        workspaces: new FakeWorkspaceProvider({
          root: '/ws',
          mode: 'logical',
          base: { source: 'remote', sha: base },
        }),
        forge,
        config,
        repo,
        exec: async () => ({ stdout: `${base}\trefs/heads/main\n`, stderr: '', exitCode: 0 }),
        launchRunner: async () => 'scheduled' as const,
        ids: sequentialIds(),
        clock,
      })
      let facts = 0
      const tails: { since: number | undefined; rows: number }[] = []
      const readValue = store.getReducerValue.bind(store)
      const readEvents = store.getEvents.bind(store)
      store.getReducerValue = async (...args: Parameters<typeof readValue>) => {
        const [scope, request] = args
        if (scope.kind === 'build' && request.reducer === 'buildReadFacts') facts++
        return readValue(...args)
      }
      store.getEvents = async (...args: Parameters<typeof readEvents>) => {
        const events = await readEvents(...args)
        tails.push({ since: args[1], rows: events.length })
        return events
      }
      const prReads = forge.getPrStateCalls.length
      const before = (await store.getRepoEvents(repo)).length
      try {
        let janitor: import('../events/repository').JanitorPassRecord | undefined
        const metrics = await measureStoreReads(store, async () => {
          await dispatcher.tick({ acceptNewWork: false })
          janitor = dispatcher.janitorPassSummary()
        })
        const wrote = (await store.getRepoEvents(repo)).slice(before).map((event) => event.type)
        return {
          visits: janitor?.visits ?? 0,
          facts,
          tails,
          getEvents: metrics.calls.getEvents ?? 0,
          rows: metrics.rows,
          repoRows: metrics.repoRows,
          prReads: forge.getPrStateCalls.length - prReads,
          wrote,
        }
      } finally {
        store.getReducerValue = readValue
        store.getEvents = readEvents
        now += 1_000
      }
    }
    const advance = (ms: number) => {
      now += ms
    }
    return { tick, advance, forge }
  }

  const measured: Record<string, unknown> = {}
  for (const [length, deliveries] of [
    [100, 10],
    [100_000, 10_000],
  ] as const) {
    const w = await world(length, deliveries)
    let settled = false
    for (let i = 0; i < 6 && !settled; i++) {
      const pass = await w.tick()
      settled = pass.visits === 0 && pass.wrote.length === 0
    }
    expect(settled).toBe(true)
    // Inside the interval: no visit, no build or repository row, no forge
    // read. Other stages' reduced reads of the running leaf are unchanged.
    const idle = await w.tick()
    expect(idle).toMatchObject({
      visits: 0,
      tails: [],
      getEvents: 0,
      rows: 0,
      repoRows: 0,
      prReads: 0,
      wrote: [],
    })
    // A quiet safety poll reads no event rows.
    w.advance(poll)
    const quiet = await w.tick()
    expect(quiet.visits).toBe(1)
    expect(quiet.getEvents).toBe(0)
    // A safety poll that finds an unsignaled target move reads one tail.
    w.advance(poll)
    w.forge.seedBranch('main', moved)
    const detect = await w.tick()
    expect(detect.wrote).toContain('forge.webhook-unannounced')
    // From the previous visit's start, never the build's history.
    expect(detect.tails).toHaveLength(1)
    expect(detect.tails[0]!.since).toBeGreaterThan(length)
    measured[length] = {
      idle,
      quiet,
      detect: { ...detect, tails: detect.tails.map((t) => t.rows) },
    }
  }
  expect(measured[100]).toEqual(measured[100_000])
}

/**
 * The dispatcher's node child, target-node and optimization-attempt lookups
 * (#1512) cost the same at 100 and 10,000 finished builds, half of them
 * children of another node: each is one indexed store query plus reads of the
 * builds it names, never `listBuilds`, `getRepoBuildDigests` or another
 * repository listing, and reads zero event and repository rows. The view
 * is measured cold (never `refresh`ed, so nothing is served from a listing)
 * and warm (after `refresh`), where no lookup visits an element of the
 * epoch's cached roster.
 * Target resolution finds a node created under a pre-migration ticket id;
 * nested contribution discovery makes one keyed candidate lookup per child,
 * never a candidate scan, and keeps candidate order. Returns each lookup's
 * store calls per size.
 */
export async function nodeLookupReadBudget(): Promise<
  Record<number, Record<string, Record<string, number>>>
> {
  const { MemoryBuildStore } = await import('../store/memory')
  const { commandObjective } = await import('../kernel/generators/optimization-log')
  const { manualClock } = await import('./fixed')
  const { newerFact, seedNewerMemoryFact } = await import('./newer-writer')
  const { deferMixedVersion } = await import('../kernel/mixed-version')
  const repo = '/node-lookup-budget'
  const sha = 'a'.repeat(40)
  const forbidden = [
    'listBuilds',
    'getRepoBuildDigests',
    'listBuildsForRepo',
    'listBuildsPage',
    'listOpenBuilds',
  ]
  const costs: Record<number, Record<string, Record<string, number>>> = {}
  const decisions = new Set<string>()
  for (const n of [100, 10_000]) {
    const clock = manualClock()
    const store = new MemoryBuildStore({ clock })
    await store.ensureRepo(repo)
    const create = async (
      slug: string,
      ticket: TicketRef,
      kind: 'work' | 'node',
      node?: string,
    ) => {
      await store.createBuild({
        slug,
        repo,
        ticket,
        branch: `${kind === 'node' ? 'ab-node' : 'ab'}/${slug}`,
        created: {
          actor: DISPATCHER,
          type: 'build.created',
          payload: {
            ticket,
            repo,
            baseBranch: 'main',
            kind,
            ...(node !== undefined ? { target: { ticket, build: node } } : {}),
          },
        } as never,
      })
      if (kind === 'node')
        await store.append(slug, {
          actor: DISPATCHER,
          type: 'node.opened',
          payload: { sha },
        })
    }
    const complete = (slug: string) =>
      store.append(slug, {
        actor: DISPATCHER,
        type: 'build.completed',
        payload: { outcome: 'abandoned' },
      } as never)
    const ref = (id: string, source = 'fake'): TicketRef => ({ source, id, title: id })
    await create('unrelated-node', ref('UN'), 'node')
    await complete('unrelated-node')
    const unrelated: string[] = []
    for (let i = 0; i < n; i++) {
      const slug = `done-${String(i).padStart(5, '0')}`
      unrelated.push(slug)
      await create(slug, ref(`D-${i}`), 'work', i % 2 === 0 ? 'unrelated-node' : undefined)
      await store.append(slug, {
        actor: DISPATCHER,
        type: 'pr.merged',
        payload: { sha: `unrelated-${i}` },
      })
      await complete(slug)
    }
    // The node was claimed under a ticket id a later migration remapped.
    await create('node', ref('OLD-N', 'old'), 'node')
    await store.appendRepo(repo, {
      actor: humanActor('operator'),
      type: 'tickets.migration-recorded',
      payload: { identity: 'old-to-fake', from: 'old', to: 'fake', mapping: { 'OLD-N': 'N' } },
    })
    await create('child-open', ref('C-OPEN'), 'work', 'node')
    await create('child-done', ref('C-DONE'), 'work', 'node')
    await complete('child-done')
    for (const slug of ['child-node', 'child-node-a']) {
      await create(slug, ref(slug), 'node', 'node')
      await complete(slug)
    }
    await create('opt', ref('OPT'), 'node')
    await store.append('opt', {
      actor: DISPATCHER,
      type: 'optimization.objective-accepted',
      payload: {
        objective: commandObjective({ budget: { maxAttempts: 20 } }),
        revision: 1,
        harnessPin: sha,
        specRev: 0,
      },
    })
    await store.append('opt', {
      actor: KERNEL,
      type: 'optimization.baseline-measured',
      payload: { revision: 1, head: sha, harnessPin: sha, samples: 5, median: 50, spread: 1 },
    })
    await create('attempt', ref('ATTEMPT'), 'work', 'opt')
    await create('blocker', ref('OLD-B', 'old'), 'work')
    await store.appendRepo(repo, {
      actor: humanActor('operator'),
      type: 'tickets.migration-recorded',
      payload: {
        identity: 'blocker-migration',
        from: 'old',
        to: 'fake',
        mapping: { 'OLD-B': 'B' },
      },
    })
    await store.append('blocker', {
      actor: DISPATCHER,
      type: 'pr.merged',
      payload: { sha: 'b'.repeat(40) },
    })
    await complete('blocker')
    for (const [slug, transported, landing] of [
      ['transport-inner', 'build:blocker', 'c'.repeat(40)],
      ['transport-outer', 'build:transport-inner', 'd'.repeat(40)],
    ]) {
      await create(slug!, ref(slug!), 'node')
      await store.append(slug!, {
        actor: DISPATCHER,
        type: 'pr.merged',
        payload: { sha: landing! },
      })
      await store.append(slug!, {
        actor: DISPATCHER,
        type: 'node.contribution-recorded',
        payload: {
          landing: landing!,
          head: sha,
          base: sha,
          identities: [transported!],
        },
      })
      await complete(slug!)
    }
    for (const slug of ['tied-a', 'tied-b']) {
      await create(slug, ref('TIED'), 'work')
      await complete(slug)
    }
    clock.advance(1)
    await create('blocker-newer', ref('B'), 'work')
    seedNewerMemoryFact(store, newerFact(2, 'decisive', 'blocker-newer'))
    // A known deferral is durable setup. The consumer must fall back to the
    // older migrated generation, even in a new dispatcher.
    await deferMixedVersion(store, 'blocker-newer')
    const dependency = (id: string, blockedBy: string[] = []): Ticket => ({
      ref: ref(id),
      revision: 'fixture',
      title: id,
      body: '',
      state: 'Ready',
      resolved: false,
      labels: [],
      blockedBy,
    })
    const source = new FakeTicketSource([
      dependency('B'),
      dependency('TIED'),
      dependency('transitive', ['C-DONE']),
      dependency('C-DONE', ['never-visit']),
    ])
    const forge = new FakeForge({})
    forge.remoteBranches.set('ab-node/node', sha)
    // A durable probe proves the blocker only through two historical transports.
    const probe: PresenceProbe = {
      version: 1,
      questions: ['build:blocker'],
      commits: ['b'.repeat(40), 'c'.repeat(40), 'd'.repeat(40)],
      reachable: ['d'.repeat(40)],
      builds: ['build:blocker', 'build:transport-inner', 'build:transport-outer'],
      trailers: [],
    }
    await store.appendRepo(repo, {
      actor: DISPATCHER,
      type: 'change-presence.observed',
      payload: {
        branch: 'ab-node/node',
        destination: 'node',
        head: sha,
        evidence: probeEvidence(probe, ['build:blocker']),
        identities: ['build:blocker'],
        probe,
      },
    })
    const dispatcher = new Dispatcher({
      store,
      tickets: source,
      workspaces: new FakeWorkspaceProvider({
        root: '/ws',
        mode: 'logical',
        base: { source: 'remote', sha },
      }),
      forge,
      config: parseConfig('[tickets]\nsource = "file"\nreadyState = "Ready"\n'),
      repo,
      exec: async () => ({ stdout: '', stderr: '', exitCode: 0 }),
      launchRunner: async () => 'scheduled',
      ids: sequentialIds(),
      clock,
    })
    type Lookups = {
      store: RepoViewStore
      scanCheckpoint(
        mode: 'admission' | 'observation',
        opts?: { force: boolean },
      ): Promise<{ readinessFingerprint: string; due: boolean }>
      dispatch(
        report: ReturnType<typeof emptyTickReport>,
        launched: Set<string>,
        user: undefined,
        paused: boolean,
        opts: object,
        seed: undefined,
        targeted: {
          tickets: Ticket[]
          activeIds: Set<string>
          requests: Map<string, unknown>
          outcomes: Map<string, unknown>
          measured: []
          budgets: Record<string, number>
        },
      ): Promise<void>
      nodeChildren?: unknown
      nodePollingChildren(slug: string): Promise<unknown[]>
      childrenOf(slug: string): Promise<{ slug: string }[]>
      relatedEntries(query: { childrenOf: string }): Promise<{ record: { slug: string } }[]>
      optimizationCreationHolds(): Promise<unknown>
      attemptClaimTiers(tickets: Ticket[]): Promise<unknown>
      resolveNodeTarget(
        ticket: Ticket,
        scan: { listed: Set<string>; foreign: Map<string, Promise<string>>; generation: number },
      ): Promise<unknown>
      suspendChildLandings(
        node: string,
        operation: string,
        forge: FakeForge,
        checkout: string,
      ): Promise<void>
      nestedContributionChildren(
        node: string,
        lookup: (slug: string) => { entry: string; order: number } | undefined,
      ): Promise<string[]>
    }
    // Materialize canonical reducer values once, as a store does before
    // serving reduced reads. The fresh consumer below has no named/roster cache.
    for (const slug of [
      'node',
      'child-done',
      'blocker',
      'blocker-newer',
      'opt',
      'tied-a',
      'tied-b',
    ]) {
      await readBuildFacts(store, slug)
      await readPersistedBuildDigest(store, slug)
    }
    await readForgeHealth(store, repo)
    await readRepositoryFacts(store, repo)
    const d = dispatcher as unknown as Lookups
    await d.store.refreshJournal()
    const ticket = (target: string): Ticket => ({
      revision: 'fixture',
      ref: ref('NEW'),
      title: 'NEW',
      body: '',
      state: 'Ready',
      resolved: false,
      labels: [],
      target,
    })
    const scan = () => ({ listed: new Set<string>(), foreign: new Map(), generation: 1 })
    // Candidates: every unrelated build, then the node's two merged child
    // nodes in reverse slug order.
    const candidates = new Map<string, { entry: string; order: number }>(
      [...unrelated, 'child-node-a', 'child-node'].map((slug, order) => [
        slug,
        { entry: slug, order },
      ]),
    )
    let looked = 0
    const lookup = (slug: string) => {
      looked++
      return candidates.get(slug)
    }
    const lookups: Record<string, () => Promise<unknown>> = {
      checkpointObservation: async () => {
        const result = await d.scanCheckpoint('observation')
        expect(result.readinessFingerprint).toMatch(/^readiness-head:v1:[0-9]+$/)
      },
      checkpointAdmission: () => d.scanCheckpoint('admission'),
      checkpointForced: async () =>
        expect((await d.scanCheckpoint('admission', { force: true })).due).toBe(true),
      targetedPreflight: async () => {
        const report = emptyTickReport()
        const dependent = { ...ticket('N'), blockedBy: ['B', 'TIED', 'transitive', 'missing'] }
        const outcomes = new Map()
        await d.dispatch(report, new Set(), undefined, false, {}, undefined, {
          tickets: [dependent],
          activeIds: new Set(),
          requests: new Map(),
          outcomes,
          measured: [],
          budgets: { manual: 1, urgent: 1, high: 1, normal: 1, low: 1 },
        })
        expect(report.dependencyCheckFailed).toBe(0)
        expect(report.dependencyBlocked).toBe(1)
        expect(report.dependencyDiagnostics.join(' ')).toContain('missing')
        expect(report.dependencyDiagnostics.join(' ')).toContain('ambiguous build generations')
        expect(report.dependencyDiagnostics.join(' ')).not.toContain('blocker B')
        expect(source.dependencyQueries.flat()).not.toContain('never-visit')
        expect(source.claims).toEqual([])
        decisions.add(JSON.stringify([report.dependencyDiagnostics, [...outcomes]]))
      },
      nodePollingChildren: () => d.nodePollingChildren('node'),
      childrenOf: async () => {
        d.nodeChildren = undefined
        expect((await d.childrenOf('node')).map((r) => r.slug)).toEqual(['child-open'])
      },
      optimizationAttempts: async () =>
        expect((await d.relatedEntries({ childrenOf: 'opt' })).map((e) => e.record.slug)).toEqual([
          'attempt',
        ]),
      optimizationCreationHolds: () => d.optimizationCreationHolds(),
      attemptClaimTiers: () => d.attemptClaimTiers([ticket('OPT')]),
      resolveMigratedTarget: async () =>
        expect(await d.resolveNodeTarget(ticket('N'), scan())).toMatchObject({
          target: { build: 'node', ticket: { source: 'fake', id: 'N' } },
          branch: 'ab-node/node',
        }),
      resolveUnclaimedTarget: async () =>
        expect(await d.resolveNodeTarget(ticket('GONE'), scan())).toBe(
          'target node GONE is not yet claimed',
        ),
      suspendChildLandings: () => d.suspendChildLandings('node', 'probe', forge, '/ws'),
      nestedContributionChildren: async () => {
        looked = 0
        expect(await d.nestedContributionChildren('node', lookup)).toEqual([
          'child-node-a',
          'child-node',
        ])
        // One keyed lookup per child of the node, never one per candidate.
        expect(looked).toBe(4)
      },
    }
    costs[n] = {}
    // Cold (no listing), then warm: after `refresh`, the epoch's listing
    // serves named builds, and no lookup visits a roster element.
    let visits = 0
    for (const view of ['cold', 'warm'] as const) {
      if (view === 'warm') {
        await d.store.refresh()
        const roster = Reflect.get(d.store, 'records') as unknown[]
        Reflect.set(
          d.store,
          'records',
          new Proxy(roster, {
            get(target, key, receiver) {
              if (typeof key === 'string' && /^\d+$/.test(key)) visits++
              return Reflect.get(target, key, receiver)
            },
          }),
        )
      }
      for (const [name, run] of Object.entries(lookups)) {
        if (!name.startsWith('checkpoint') && name !== 'targetedPreflight') await run()
        visits = 0
        const feedReads = Reflect.get(store, 'feedReads') as { examined: number }
        const examined = feedReads.examined
        const metrics = await measureStoreReads(store, async () => {
          await run()
        })
        const label = `${name}:${view}`
        expect([label, visits]).toEqual([label, 0])
        for (const call of forbidden)
          expect([label, metrics.calls[call]]).toEqual([label, undefined])
        expect([label, metrics.rows, metrics.repoRows]).toEqual([label, 0, 0])
        for (const slug of Object.keys(metrics.slugs))
          expect([label, slug.startsWith('done-') || slug === 'unrelated-node']).toEqual([
            label,
            false,
          ])
        costs[n][label] = { ...metrics.calls, indexEntries: feedReads.examined - examined }
        if (name.startsWith('checkpoint') || name === 'targetedPreflight') {
          const repeatStart = feedReads.examined
          const repeat = await measureStoreReads(store, async () => {
            await run()
          })
          for (const call of forbidden) expect(repeat.calls[call]).toBeUndefined()
          expect([repeat.rows, repeat.repoRows, visits]).toEqual([0, 0, 0])
          costs[n][`${label}:repeat`] = {
            ...repeat.calls,
            indexEntries: feedReads.examined - repeatStart,
          }
        }
      }
    }
  }
  expect(decisions.size).toBe(1)
  expect(costs[10_000]).toEqual(costs[100]!)
  return costs
}

/**
 * Capacity, slot admission, open-PR backpressure, node admission, attempt
 * tiers and the carried admissions read slot candidates, never the fleet
 * (#1511, SPEC §12). A world holds one slot holder, one waiter, two idle
 * open-PR leaves, one idle integration node, one optimization node and K
 * idle leaves (blocked, paused, merged and aborted in cleanup). After a
 * warm-up that records idle verdicts, each in-scope method makes the same
 * store requests and examines the same index entries at K = 10 and K = 200,
 * with no roster listing (`listBuilds`, `listOpenBuilds`,
 * `getRepoBuildDigests`) through the view or the store and no event row.
 * Facts are read only for the holder, the waiter, the open-PR leaves and the
 * optimization node. One quiet event on an idle leaf costs one facts read
 * and one re-recorded verdict, then nothing. Node admission reads (`node: true`)
 * grow by one record and one digest per added open node, and every other
 * path stays unchanged.
 */
export async function slotCandidateReadBudget(): Promise<void> {
  const { MemoryBuildStore } = await import('../store/memory')
  const { commandObjective } = await import('../kernel/generators/optimization-log')
  const repo = '/repos/slot-candidates'
  const sha = 'a'.repeat(40)
  const config = parseConfig(
    'capacity = 1\n[tickets]\nsource = "file"\nreadyState = "Ready"\n[policy]\nmaxOpenPrs = 5\n',
  )
  const agent = { kind: 'agent', role: 'implementer', session: 's-1' } as const
  type Write = { actor: unknown; type: string; payload: unknown }
  const IDLE_KINDS = ['blocked', 'paused', 'merged', 'aborted'] as const
  const raised = (id: string): Write => ({
    actor: agent,
    type: 'escalation.raised',
    payload: { id, phase: 'implement', round: 1, source: 'agent', question: 'which API?' },
  })
  const firstRun: Write[] = [
    {
      actor: DISPATCHER,
      type: 'execution.started',
      payload: { provider: 'local', workspaceRef: 'ws', instance: 'i0' },
    },
    {
      actor: DISPATCHER,
      type: 'execution.ended',
      payload: { instance: 'i0', workspaceRef: 'ws', outcome: 'completed' },
    },
  ]
  const pr = (n: number): Write => ({
    actor: KERNEL,
    type: 'finalize.completed',
    payload: { pr: { number: n, url: `https://github.com/budget/pr/${n}`, headSha: sha } },
  })

  async function world(idleLeaves: number, idleNodes: number) {
    let now = Date.parse('2026-12-03T00:00:00.000Z')
    const clock = () => new Date(now)
    const store = new MemoryBuildStore({ clock })
    await store.ensureRepo(repo)
    const build = async (slug: string, writes: Write[], node = false) => {
      const ticket = { source: 'fake', id: `T-${slug}` }
      await store.createBuild({
        slug,
        repo,
        ticket,
        branch: node ? `ab-node/${slug}` : slug,
        created: {
          actor: DISPATCHER,
          type: 'build.created',
          payload: { ticket, repo, baseBranch: 'main', ...(node ? { kind: 'node' as const } : {}) },
        },
      })
      for (const write of writes) await store.append(slug, write as never)
    }
    // The slot holder: admitted, running under a live runner lease.
    await build('holder', [
      { actor: DISPATCHER, type: 'slot.admitted', payload: {} },
      { actor: KERNEL, type: 'runner.attached', payload: { instance: 'r-1', host: 'remote' } },
      { actor: KERNEL, type: 'plan.started', payload: { round: 1 } },
    ])
    await store.claimLease('holder', 'r-1', 86_400_000)
    // The waiter: its question was answered, so it asks to resume.
    await build('waiter', [
      ...firstRun,
      raised('esc-w'),
      {
        actor: humanActor('op'),
        type: 'escalation.answered',
        payload: { id: 'esc-w', answer: 'the new one', resolution: 'guidance' },
      },
    ])
    // Two leaves parked for their merge decision with open root PRs.
    for (const n of [1, 2])
      await build(`pr-${n}`, [{ actor: KERNEL, type: 'build.paused', payload: {} }, pr(n)])
    // An open integration node with no runner need, and an optimization node.
    await build('integration', [{ actor: DISPATCHER, type: 'node.opened', payload: { sha } }], true)
    await build(
      'optimization',
      [
        { actor: DISPATCHER, type: 'node.opened', payload: { sha } },
        {
          actor: DISPATCHER,
          type: 'optimization.objective-accepted',
          payload: {
            objective: commandObjective({ budget: { maxAttempts: 20_000 } }),
            revision: 1,
            harnessPin: sha,
            specRev: 0,
          },
        },
        {
          actor: KERNEL,
          type: 'optimization.baseline-measured',
          payload: { revision: 1, head: sha, harnessPin: sha, samples: 5, median: 50, spread: 1 },
        },
        { actor: KERNEL, type: 'build.paused', payload: {} },
      ],
      true,
    )
    for (let i = 0; i < idleNodes; i++)
      await build(
        `node-idle-${i}`,
        [{ actor: DISPATCHER, type: 'node.opened', payload: { sha } }, raised(`esc-n${i}`)],
        true,
      )
    for (let i = 0; i < idleLeaves; i++) {
      const kind = IDLE_KINDS[i % IDLE_KINDS.length]!
      await build(
        `idle-${i}`,
        kind === 'blocked'
          ? [...firstRun, raised(`esc-${i}`)]
          : kind === 'paused'
            ? [{ actor: KERNEL, type: 'build.paused', payload: {} }]
            : kind === 'merged'
              ? [
                  { actor: KERNEL, type: 'build.paused', payload: {} },
                  pr(100 + i),
                  { actor: DISPATCHER, type: 'pr.merged', payload: { sha } },
                ]
              : [
                  { actor: humanActor('op'), type: 'build.abort-requested', payload: {} },
                  { actor: DISPATCHER, type: 'build.aborted', payload: {} },
                ],
      )
    }
    const dispatcher = () =>
      new Dispatcher({
        store,
        tickets: new FakeTicketSource([]),
        workspaces: new FakeWorkspaceProvider({
          root: '/slot-candidate-budget',
          mode: 'logical',
          base: { source: 'remote', sha },
        }),
        forge: (() => {
          const forge = new FakeForge()
          forge.seedBranch('main', sha)
          return forge
        })(),
        config,
        repo,
        exec: async () => ({ stdout: `${sha}\trefs/heads/main\n`, stderr: '', exitCode: 0 }),
        launchRunner: async () => {
          throw new Error('no launches in the slot-candidate budget')
        },
        ids: sequentialIds(),
        clock,
      })
    return { store, dispatcher, advance: (ms: number) => (now += ms) }
  }

  type Entry = { record: { slug: string } }
  type Methods = {
    store: RepoViewStore
    capacityBuilds(launched?: Set<string>, served?: boolean): Promise<Entry[]>
    withOpenPrBuilds(builds: Entry[], launched: Set<string>, served: boolean): Promise<Entry[]>
    admitWaitingNodes(report: unknown, launched: Set<string>, opts: object): Promise<void>
    attemptClaimTiers(tickets: readonly Ticket[]): Promise<Map<string, unknown>>
    serviceDeferredBuilds(
      report: unknown,
      launched: Set<string>,
      paused: boolean,
      gate: () => boolean,
    ): Promise<void>
    serviceCarriedAdmissions(
      report: unknown,
      launched: Set<string>,
      paused: boolean,
      opts: object,
    ): Promise<void>
  }
  const attempt = {
    revision: 'fixture',
    ref: { source: 'fake', id: 'T-attempt', title: 'attempt' },
    title: 'attempt',
    body: '',
    state: 'Ready',
    resolved: false,
    labels: [],
    target: 'T-optimization',
  } as Ticket
  const ROSTER = ['listBuilds', 'listOpenBuilds', 'getRepoBuildDigests']
  const PATHS = ['capacity', 'served', 'openPr', 'nodes', 'tiers', 'deferred', 'carried'] as const
  type Path = (typeof PATHS)[number]

  /** A warmed world, then each in-scope method on a fresh dispatcher over a
   * refreshed view, measured alone. */
  async function measure(idleLeaves: number, idleNodes: number) {
    const w = await world(idleLeaves, idleNodes)
    const recorded: [string, boolean][] = []
    const record = w.store.recordSlotIdle.bind(w.store)
    w.store.recordSlotIdle = async (...args: Parameters<typeof record>) => {
      const result = await record(...args)
      recorded.push([args[1], result])
      return result
    }
    // Warm-up: the once-per-key reductions, then one unserved measurement
    // that records every idle build's verdict, then a settling pass of every
    // path so one-time writes are made before anything is measured.
    await readRepositoryFacts(w.store, repo)
    await readBuildDigests(w.store, repo)
    const warm = w.dispatcher() as unknown as Methods
    await warm.store.refresh()
    await warm.capacityBuilds()
    const idle = [
      ...Array.from({ length: idleLeaves }, (_, i) => `idle-${i}`),
      ...Array.from({ length: idleNodes }, (_, i) => `node-idle-${i}`),
      'integration',
      'pr-1',
      'pr-2',
    ].sort()
    expect(recorded.map(([slug]) => slug).sort()).toEqual(idle)
    expect(recorded.every(([, result]) => result)).toBe(true)
    recorded.length = 0

    const run = async (dispatcher: Methods, path: Path) => {
      const report = emptyTickReport()
      const launched = new Set<string>()
      switch (path) {
        case 'capacity':
          return void (await dispatcher.capacityBuilds())
        case 'served':
          return void (await dispatcher.capacityBuilds(launched, true))
        case 'openPr':
          return void (await dispatcher.withOpenPrBuilds(
            await dispatcher.capacityBuilds(),
            launched,
            false,
          ))
        case 'nodes':
          return dispatcher.admitWaitingNodes(report, launched, {})
        case 'tiers':
          return void (await dispatcher.attemptClaimTiers([attempt]))
        case 'deferred':
          Reflect.get(dispatcher, 'carriedOutstanding').set('holder', {
            step: 'resume',
            visited: false,
          })
          return dispatcher.serviceDeferredBuilds(report, launched, false, () => true)
        case 'carried':
          Reflect.set(dispatcher, 'carriedWitness', {
            position: await w.store.getRepoChangePosition(repo),
            holders: ['holder'],
            waiters: [],
            volatile: [],
          })
          Reflect.get(dispatcher, 'carriedParked').set('waiter', { decided: false })
          return dispatcher.serviceCarriedAdmissions(report, launched, false, {})
      }
    }
    const fresh = async () => {
      const dispatcher = w.dispatcher() as unknown as Methods
      await dispatcher.store.refresh()
      return dispatcher
    }
    for (const path of PATHS) await run(await fresh(), path)

    const feedReads = Reflect.get(w.store, 'feedReads') as { examined: number }
    const results = {} as Record<
      Path,
      { requests: Record<string, number>; examined: number; facts: string[]; slugs: string[] }
    >
    for (const path of PATHS) {
      const dispatcher = await fresh()
      const view = memoryStoreRequestCounter(dispatcher.store)
      const facts: string[] = []
      const getReducerValue = w.store.getReducerValue.bind(w.store)
      w.store.getReducerValue = (async (...args: Parameters<typeof getReducerValue>) => {
        const [scope, query] = args
        if (scope.kind === 'build' && query.reducer === 'buildReadFacts') facts.push(scope.slug)
        return getReducerValue(...args)
      }) as typeof getReducerValue
      const examined = feedReads.examined
      const appended = (await w.store.getRepoEvents(repo)).length
      let metrics: StoreReadMetrics
      try {
        metrics = await measureStoreReads(w.store, () => run(dispatcher, path))
      } finally {
        Reflect.deleteProperty(w.store, 'getReducerValue')
        view.restore()
      }
      for (const name of ROSTER) {
        expect([path, name, view.vector()[name] ?? 0]).toEqual([path, name, 0])
        expect([path, name, metrics.requests[name] ?? 0]).toEqual([path, name, 0])
      }
      expect([path, metrics.rows, metrics.repoRows]).toEqual([path, 0, 0])
      expect((await w.store.getRepoEvents(repo)).length).toBe(appended)
      results[path] = {
        requests: metrics.requests,
        examined: feedReads.examined - examined,
        facts: [...new Set(facts)].sort(),
        slugs: Object.keys(metrics.slugs).sort(),
      }
    }
    // A measured pass records nothing: every idle verdict still stands.
    expect(recorded).toEqual([])
    return { w, results, recorded, fresh }
  }

  const small = await measure(10, 1)
  const large = await measure(200, 1)
  for (const path of PATHS) {
    expect([path, large.results[path]]).toEqual([path, small.results[path]])
    // No idle leaf is ever touched.
    expect(small.results[path].slugs.filter((slug) => slug.startsWith('idle-'))).toEqual([])
    for (const slug of small.results[path].facts)
      expect(['holder', 'waiter', 'pr-1', 'pr-2', 'optimization']).toContain(slug)
  }
  // The open-PR leaves are read only to count open PRs.
  expect(small.results.capacity.facts).toEqual(['holder', 'optimization', 'waiter'])
  expect(small.results.openPr.facts).toEqual(['holder', 'optimization', 'pr-1', 'pr-2', 'waiter'])

  // One quiet event on an idle leaf: one facts read and one re-recorded
  // verdict, then nothing.
  await small.w.store.append('idle-0', {
    actor: humanActor('budget'),
    type: 'build.auto-merge-cancelled',
    payload: {},
  })
  const touched = async () => {
    const dispatcher = await small.fresh()
    const metrics = await measureStoreReads(small.w.store, async () => {
      await dispatcher.capacityBuilds()
    })
    return metrics.slugs['idle-0'] ?? 0
  }
  expect(await touched()).toBeGreaterThan(0)
  expect(small.recorded).toEqual([['idle-0', true]])
  expect(await touched()).toBe(0)
  expect(small.recorded).toEqual([['idle-0', true]])

  // Node admission reads follow open nodes, never leaves: twenty idle nodes cost
  // node admission one record and one digest each more
  // than one does, and change nothing else.
  const nodes = await measure(10, 20)
  for (const path of PATHS) {
    const base = small.results[path]
    const grown = nodes.results[path]
    expect(grown.facts).toEqual(base.facts)
    if (path !== 'nodes') {
      expect([path, grown]).toEqual([path, base])
      continue
    }
    expect([path, grown.requests]).toEqual([
      path,
      {
        ...base.requests,
        getBuild: (base.requests.getBuild ?? 0) + 19,
        getReducerValue: (base.requests.getReducerValue ?? 0) + 19,
      },
    ])
    expect(grown.requests.listWorkBuilds).toBe(base.requests.listWorkBuilds)
  }
}

/**
 * #1520: active-ticket identity by per-ticket lookups. For K candidate
 * tickets beside N unrelated open builds and H completed historical builds
 * of the same tickets, `activeKeys` makes no listing at all: one indexed
 * `listWorkBuilds({ticket})` per candidate ref (the ticket and its
 * `database` alias) and one record and digest read per open hit, zero event
 * rows. Identical at every N and H; doubling K doubles every count.
 */
export async function activeTicketIdentityReadBudget(): Promise<
  Record<number, Record<string, number>>
> {
  const { MemoryBuildStore } = await import('../store/memory')
  const { ActiveTicketLookup } = await import('../processes/active-tickets')
  const repo = 'identity-budget/repo'
  const create = async (
    store: import('../store/memory').MemoryBuildStore,
    slug: string,
    ticket: { source: string; id: string },
  ) =>
    store.createBuild({
      slug,
      repo,
      ticket,
      created: {
        actor: DISPATCHER,
        type: 'build.created',
        payload: { ticket, repo, baseBranch: 'main' },
      },
    })
  const costs: Record<number, Record<string, number>> = {}
  for (const k of [2, 4]) {
    const runs: Record<string, number>[] = []
    for (const [open, history] of [
      [10, 0],
      [200, 0],
      [10, 500],
      [200, 500],
    ] as const) {
      const store = new MemoryBuildStore({ clock: () => new Date('2026-12-03T00:00:00.000Z') })
      for (let i = 0; i < open; i++)
        await create(store, `other-${i}`, { source: 'hosted', id: `OTHER-${i}` })
      for (let i = 0; i < history; i++) {
        const slug = `old-${i}`
        await create(store, slug, { source: 'hosted', id: `ENG-${(i % k) + 1}` })
        await store.append(slug, {
          actor: DISPATCHER,
          type: 'build.completed',
          payload: { outcome: 'merged' },
        })
      }
      for (let i = 1; i <= k; i++)
        await create(store, `match-${i}`, { source: 'hosted', id: `ENG-${i}` })
      // The one reduction per key happens before anything is measured.
      for (const record of await store.listBuilds())
        await readPersistedBuildDigest(store, record.slug)
      const tickets = Array.from({ length: k }, (_, i) => ({
        ref: { source: 'hosted', id: `ENG-${i + 1}` },
      }))
      let keys: Set<string> | undefined
      const metrics = await measureStoreReads(store, async () => {
        keys = await new ActiveTicketLookup(store, {
          repo,
          destination: 'hosted',
          migrations: { migrations: [] },
          identities: {},
        }).activeKeys(tickets)
      })
      expect([...keys!].sort()).toEqual(tickets.map(({ ref }) => `hosted:${ref.id}`).sort())
      for (const listing of [
        'listBuilds',
        'listOpenBuilds',
        'getRepoBuildDigests',
        'listBuildsPage',
        'listBuildsChangedSince',
      ])
        expect(metrics.calls[listing]).toBeUndefined()
      expect(metrics.rows).toBe(0)
      expect(metrics.repoRows).toBe(0)
      expect(metrics.calls.listWorkBuilds).toBe(2 * k)
      expect(metrics.calls.getBuild).toBe(k)
      runs.push(metrics.calls)
      await store.close()
    }
    for (const run of runs) expect(run).toEqual(runs[0]!)
    costs[k] = runs[0]!
  }
  for (const [name, count] of Object.entries(costs[2]!)) expect(costs[4]![name]).toBe(2 * count)
  return costs
}

/**
 * #1520: hosted identity projection rides the janitor's own visits. A hosted
 * world whose open builds record legacy aliases runs bounded passes beside a
 * lockstep control whose file source projects nothing; every pass runs on a
 * fresh dispatcher, so no per-process cache helps. The identity work is the
 * difference between the two, identical at 10 and 200 open builds:
 *
 * - the first pass after upgrade owes one sweep, records coverage when it
 *   drains, and resolves at most `IDENTITY_RESOLUTIONS_PER_TICK` per pass;
 * - a steady covered pass, and an idle `observeReady`, read nothing more
 *   than the control beyond the observation's one wake-head read;
 * - a legacy build entering work costs one `get` and one append, a failing
 *   `get` one read per pass for that build alone, and no listing.
 */
export async function identityCoverageReadBudget(): Promise<Record<string, unknown>> {
  const { MemoryBuildStore } = await import('../store/memory')
  const { CONFORMING_BODY } = await import('../scenarios/harness')
  const sha = 'a'.repeat(40)
  const LISTINGS = [
    'listBuilds',
    'listOpenBuilds',
    'getRepoBuildDigests',
    'listBuildsPage',
    'listWorkBuilds',
  ]
  async function world(n: number, hosted: boolean) {
    let now = Date.parse('2026-12-03T00:00:00.000Z')
    let slow = false
    const clock = () => new Date(now)
    const store = new MemoryBuildStore({ clock })
    const repo = `/repos/identity-${hosted ? 'hosted' : 'control'}-${n}`
    await store.ensureRepo(repo)
    const name = hosted ? 'hosted' : 'file'
    const ref = (i: number | string) =>
      hosted ? { source: 'hosted', id: `ticket-${i}` } : { source: 'file', id: `F-${i}` }
    const fake = new FakeTicketSource(
      [
        {
          revision: 'budget',
          ref: { source: name, id: 'AB-R' },
          title: 'ready',
          body: CONFORMING_BODY,
          state: 'Ready',
          resolved: false,
          labels: [],
        },
      ],
      { doneState: 'done' },
    )
    const gets: string[] = []
    let failing = false
    const tickets = new Proxy(fake, {
      get(target, key) {
        if (key === 'name') return name
        if (key === 'assets') return store
        if (key === 'get')
          return async (id: string) => {
            gets.push(id)
            if (failing && id.endsWith('-new')) throw new Error('source offline')
            const ticket = await target.get(id)
            return ticket ?? null
          }
        return Reflect.get(target, key, target)
      },
    }) as unknown as import('../ports/types').TicketSource
    // Each build runs under an attached runner's live lease, as in
    // `ticketStartReadBudget`, so its janitor visits write nothing.
    const create = async (slug: string, ticket: { source: string; id: string }) => {
      await store.createBuild({
        slug,
        repo,
        ticket,
        branch: `ab/${slug}`,
        created: {
          actor: DISPATCHER,
          type: 'build.created',
          payload: { ticket, repo, baseBranch: 'main' },
        },
      })
      await store.append(slug, {
        actor: KERNEL,
        type: 'runner.attached',
        payload: { instance: `${slug}-runner`, host: 'budget' },
      })
      await store.claimLease(slug, `${slug}-runner`, 365 * 24 * 3_600_000)
    }
    for (let i = 1; i <= n; i++) await create(`build-${String(i).padStart(3, '0')}`, ref(i))
    await readRepositoryFacts(store, repo)
    await readBuildDigests(store, repo)
    const config = parseConfig(
      hosted
        ? `capacity = ${n + 5}\n[tickets]\nsource = "hosted"\nteamKey = "ENG"\nreadyState = "Ready"\n`
        : `capacity = ${n + 5}\n[tickets]\nsource = "file"\nreadyState = "Ready"\n`,
    )
    const forge = new FakeForge()
    forge.seedBranch('main', sha)
    const dispatcher = () =>
      new Dispatcher({
        store,
        tickets,
        workspaces: new FakeWorkspaceProvider({
          root: '/ws',
          mode: 'logical',
          base: { source: 'remote', sha },
        }),
        forge,
        config,
        repo,
        exec: async () => ({ stdout: `${sha}\trefs/heads/main\n`, stderr: '', exitCode: 0 }),
        launchRunner: async () => 'scheduled' as const,
        ids: sequentialIds(),
        clock,
        // Advance a manual clock during each visit in both worlds. Identity
        // projection runs outside this meter, so both get the same share cut.
        opts: {
          janitorClock: () => {
            if (slow) now += 12_000
            return now
          },
        },
      })
    const identityEvents = async () =>
      (await store.getRepoEvents(repo)).filter((e) => e.type === 'ticket.identity-recorded')
    const measure = async (run: (d: Dispatcher) => Promise<unknown>) => {
      now += 60_000
      gets.length = 0
      const before = (await identityEvents()).length
      const current = dispatcher()
      const metrics = await measureStoreReads(store, async () => {
        await run(current)
      })
      const appended = (await identityEvents()).slice(before)
      const state = (await readRepositoryFacts(store, repo)).value.passState
      return {
        calls: metrics.calls,
        rows: metrics.rows,
        gets: gets.length,
        identities: appended.flatMap((e) =>
          e.type === 'ticket.identity-recorded' ? e.payload.identities : [],
        ).length,
        covered: state?.identity?.covered === true,
        sweep: state?.sweep,
      }
    }
    return {
      store,
      tick: () => measure((d) => d.tick({ acceptNewWork: false, deadlineAt: now + 250_000 })),
      observe: () => measure((d) => d.observeReady({ deadlineAt: now + 250_000 })),
      enter: () => create('build-new', ref('new')),
      slow: (value: boolean) => {
        slow = value
      },
      fail: (value: boolean) => {
        failing = value
      },
    }
  }
  /** The hosted pass's store calls beyond the control's. */
  const beyond = (a: Record<string, number>, b: Record<string, number>) => {
    const out: Record<string, number> = {}
    for (const key of new Set([...Object.keys(a), ...Object.keys(b)])) {
      const delta = (a[key] ?? 0) - (b[key] ?? 0)
      if (delta !== 0) out[key] = delta
    }
    // Snapshot upkeep after an append is not a read.
    delete out.putSnapshot
    delete out.snapshotTail
    return out
  }
  const results: Record<number, Record<string, unknown>> = {}
  for (const n of [10, 200]) {
    const hosted = await world(n, true)
    const control = await world(n, false)
    const lockstep = async (step: 'tick' | 'observe') => {
      const base = await control[step]()
      const measured = await hosted[step]()
      expect(base.identities).toBe(0)
      expect(measured.rows - base.rows).toBe(0)
      return {
        ...measured,
        gets: measured.gets - base.gets,
        extra: beyond(measured.calls, base.calls),
      }
    }
    const run: Record<string, unknown> = {}
    // (e) The first pass after upgrade owes a sweep, drained in this pass:
    // coverage is recorded at once; projection is capped per pass and the
    // carried builds finish over later passes.
    const first = await lockstep('tick')
    expect(first.covered).toBe(true)
    let projected = first.identities
    expect(first.gets).toBeLessThanOrEqual(16)
    for (let pass = 1; projected < n; pass++) {
      expect(pass).toBeLessThan(20)
      const next = await lockstep('tick')
      expect(next.gets).toBeLessThanOrEqual(16)
      for (const listing of LISTINGS) expect(next.extra[listing] ?? 0).toBe(0)
      projected += next.identities
    }
    expect(projected).toBe(n)
    // (a, f) A steady covered pass, each on a fresh process: nothing extra.
    for (let i = 0; i < 2; i++) {
      const idle = await lockstep('tick')
      expect(idle.covered).toBe(true)
      expect([idle.gets, idle.identities]).toEqual([0, 0])
      expect(idle.extra).toEqual({})
    }
    // (b) An idle observation: one wake-head read, then the ready ticket's
    // own lookup alias; no feed and no build read.
    const observed = await lockstep('observe')
    expect(observed.gets).toBe(0)
    expect(observed.extra).toEqual({ getRepoWakeHead: 1, listWorkBuilds: 1 })
    run.observe = observed.extra
    // (d) A legacy build entering work whose `get` fails: one read per pass,
    // only that build carried, no listing added, each pass a fresh process.
    hosted.fail(true)
    await hosted.enter()
    await control.enter()
    const failing: Record<string, number>[] = []
    for (let i = 0; i < 3; i++) {
      const pass = await lockstep('tick')
      expect([pass.gets, pass.identities]).toEqual([1, 0])
      for (const listing of LISTINGS) expect(pass.extra[listing] ?? 0).toBe(0)
      failing.push(pass.extra)
    }
    run.failing = failing.at(-1)
    // (c) Once the source answers: exactly one `get` and one append.
    hosted.fail(false)
    const entered = await lockstep('tick')
    expect([entered.gets, entered.identities]).toEqual([1, 1])
    for (const listing of LISTINGS) expect(entered.extra[listing] ?? 0).toBe(0)
    run.entered = entered.extra
    const settled = await lockstep('tick')
    expect([settled.gets, settled.identities]).toEqual([0, 0])
    expect(settled.extra).toEqual({})
    // A deadline-cut upgrade sweep advances durably over several passes.
    // It adds no listing relative to the same janitor work without identities.
    const partialHosted = await world(n, true)
    const partialControl = await world(n, false)
    partialHosted.slow(true)
    partialControl.slow(true)
    const partialBase = await partialControl.tick()
    const partial = await partialHosted.tick()
    expect(partial.covered).toBe(false)
    expect(partial.sweep?.after).toBeDefined()
    expect(partial.gets).toBeLessThanOrEqual(16)
    const partialExtra = beyond(partial.calls, partialBase.calls)
    for (const listing of LISTINGS) expect(partialExtra[listing] ?? 0).toBe(0)
    partialHosted.slow(false)
    partialControl.slow(false)
    const drainedControl = await partialControl.tick()
    const drained = await partialHosted.tick()
    expect(drained.covered).toBe(true)
    expect(drained.sweep).toBeUndefined()
    const extra = beyond(drained.calls, drainedControl.calls)
    for (const listing of LISTINGS) expect(extra[listing] ?? 0).toBe(0)
    await partialHosted.store.close()
    await partialControl.store.close()
    results[n] = run
    await hosted.store.close()
    await control.store.close()
  }
  expect(results[200]).toEqual(results[10]!)
  return results[10]!
}
