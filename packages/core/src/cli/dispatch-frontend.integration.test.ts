import { historicalEffectiveConfig } from '../config/effective-artifact.fixture'
import { FakeTicketSource } from '../ports/tickets/fake'
import type { TicketSource } from '../ports/types'
import { expect, test } from 'bun:test'
import { DISPATCHER, KERNEL, agentActor, humanActor } from '../events/envelope'
import type { BuildStore } from '../store/types'
import { MemoryBuildStore } from '../store/memory'
import { steppingClock } from '../testing/fixed'
import type { RepositoryEventWrite } from '../events/repository'
import { assembleUIMessageDocument } from '../store/streams/assemble'
import {
  abortPart,
  errorPart,
  promptPart,
  reasoningDeltaPart,
  reasoningEndPart,
  reasoningStartPart,
  sessionPart,
  startPart,
  startStepPart,
  textDeltaPart,
  textStartPart,
  toolInputPart,
  toolOutputPart,
} from '../ports/runner/stream-parts'
import { createTerminalModeController } from './terminal-restore'
import { projectHarvest, type DashboardModel } from './dashboard/model'
import {
  dashboardContentWidth,
  detailScrollLimit,
  renderDashboard,
  stripAnsi,
} from './dashboard/render'
import { DispatchFrontend } from './dispatch-frontend'
import { WebModelHub } from '../web/hub'
import { lazyTicketSource, type ControlTickets, type ResolvedTicketCommand } from './ticket'
import type { DispatchChildResult } from './dispatch-process'
import type { TerminalInputEvent } from './terminal'
import { paintableRows } from './dashboard/live'
import { cellWidth } from './dashboard/cells'

function deferred<T>() {
  let resolve!: (value: T) => void
  const promise = new Promise<T>((done) => {
    resolve = done
  })
  return { promise, resolve }
}

const tickCounters = {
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

/** The ticket scan a real dispatcher records before it publishes a tick. Its
 * depth is every frontend's queue count, whichever run recorded it. */
function ticketScanCompleted(
  queued: number,
): RepositoryEventWrite<'dispatcher.ticket-scan-completed'> {
  return {
    actor: DISPATCHER,
    type: 'dispatcher.ticket-scan-completed',
    payload: {
      startedAt: '2026-01-01T00:00:00.000Z',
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
  }
}

async function waitFor(
  predicate: () => boolean | Promise<boolean>,
  message: string,
): Promise<void> {
  for (let attempt = 0; attempt < 1200; attempt += 1) {
    if (await predicate()) return
    await Bun.sleep(5)
  }
  throw new Error(`timed out waiting for ${message}`)
}

test('once renders one durable snapshot without starting interactive presentation', async () => {
  const repo = '/once-repo'
  const store = new MemoryBuildStore()
  await store.ensureRepo(repo)
  const slug = 'durable-snapshot'
  const ticket = { source: 'fake', id: 'AUT-ONCE', title: 'Durable snapshot' }
  await store.createBuild({ slug, repo, ticket, branch: `ab/${slug}` })
  await store.append(slug, {
    actor: DISPATCHER,
    type: 'build.created',
    payload: { repo, ticket, baseBranch: 'main' },
  })

  const snapshots: DashboardModel[] = []
  let output = ''
  let inputStarts = 0
  let childStops = 0
  let childOnce: boolean | undefined
  const write = (chunk: string): void => {
    output += chunk
  }
  const frontend = new DispatchFrontend({
    repo,
    storeRef: 'memory',
    store,
    env: {},
    terminal: {
      write,
      modes: createTerminalModeController(write, write),
      columns: 100,
      rows: 24,
      interactive: true,
    },
    input: {
      start: () => {
        inputStarts += 1
        return () => {}
      },
    },
    once: true,
    resolveDashboardRenderer: () => (model) => {
      snapshots.push(model)
      return ['once snapshot']
    },
    launchChild: ({ run, options }) => {
      childOnce = options.once
      const completed = store
        .appendRepoWithArtifacts(
          repo,
          [
            {
              kind: 'dispatcher-effective-config',
              content: JSON.stringify({
                capacity: 4,
                roles: { default: { runtime: 'claude' } },
                policy: { harvestThreshold: 9 },
                tickets: { source: 'file', readyState: 'ready' },
              }),
            },
          ],
          (artifacts) => ({
            actor: DISPATCHER,
            type: 'dispatcher.run-started',
            payload: {
              run,
              pid: 999,
              effectiveConfig: { kind: artifacts[0]!.kind, rev: artifacts[0]!.revision },
              roleWarnings: ['durable role warning'],
            },
          }),
        )
        .then(() => store.appendRepo(repo, ticketScanCompleted(3)))
        .then(() =>
          store.appendRepo(repo, {
            actor: DISPATCHER,
            type: 'dispatcher.tick-completed',
            payload: {
              run,
              queued: 3,
              triage: 2,
              counters: tickCounters,
              janitorDiagnostics: ['routine janitor diagnostic'],
              ticketDiagnostics: [],
              creationDiagnostics: [],
              dependencyDiagnostics: [],
            },
          }),
        )
        .then(async () => {
          for (const check of ['squash', 'rebase'] as const)
            await store.appendRepo(repo, {
              actor: DISPATCHER,
              type: 'dispatcher.forge-readiness-failed',
              payload: {
                run,
                forge: 'github',
                rootBranch: 'main',
                check,
                detail: `${check} disabled`,
                remediation: `Enable ${check}`,
              },
            })
        })
        .then(() =>
          store.appendRepo(repo, {
            actor: DISPATCHER,
            type: 'dispatcher.tick-failed',
            payload: { run, error: 'durable failure' },
          }),
        )
        .then(() =>
          store.appendRepo(repo, {
            actor: humanActor('operator'),
            type: 'dispatcher.operator-reported',
            payload: { run, level: 'info', message: 'routine dispatcher notice' },
          }),
        )
        .then(() => ({ outcome: 'normal', exitCode: 0 }) as const)
      return {
        completed,
        async stop() {
          childStops += 1
        },
      }
    },
  })

  await frontend.run()

  expect(childOnce).toBe(true)
  expect(childStops).toBe(1)
  expect(inputStarts).toBe(0)
  expect(snapshots).toHaveLength(1)
  expect(output).toContain('once snapshot')
  expect(output).not.toContain('\x1b[?1004')
  const snapshot = snapshots[0]!
  expect(snapshot.builds.map((build) => build.slug)).toContain(slug)
  expect(snapshot.queued).toBe(3)
  expect(snapshot.active).toEqual({ current: 1, limit: 4 })
  // The kernel's published triage count is retained across the later failure.
  expect(snapshot.triage).toBe(2)
  expect(snapshot).not.toHaveProperty('observations')
  expect(snapshot.warningLines).toEqual([
    'durable role warning',
    'Forge squash: squash disabled Enable squash',
    'Forge rebase: rebase disabled Enable rebase',
    'tick failed: durable failure',
  ])
  expect(snapshot.warningLines).not.toContain('routine janitor diagnostic')
  expect(snapshot.warningLines).not.toContain('routine dispatcher notice')
})

test('frontend input and captured controls remain responsive while the kernel is gated', async () => {
  const repo = '/repo'
  const backing = new MemoryBuildStore()
  await backing.ensureRepo(repo)
  for (const slug of ['alpha', 'beta']) {
    const ticket = { source: 'fake', id: slug, title: slug }
    await backing.createBuild({ slug, repo, ticket, branch: `ab/${slug}` })
    await backing.append(slug, {
      actor: DISPATCHER,
      type: 'build.created',
      payload: { repo, ticket, baseBranch: 'main' },
    })
  }

  const intakeEntered = deferred<void>()
  const releaseIntake = deferred<void>()
  let delayed = false
  const repositoryReads: Array<{ sinceSeq: number; count: number }> = []
  let boundedReads = 0
  const store = new Proxy(backing, {
    get(target, property) {
      if (property === 'getRepoEvents') {
        return async (requestedRepo: string, sinceSeq = 0) => {
          const events = await target.getRepoEvents(requestedRepo, sinceSeq)
          repositoryReads.push({ sinceSeq, count: events.length })
          return events
        }
      }
      if (property === 'getRepoStateEvents') {
        return async (requestedRepo: string) => {
          boundedReads += 1
          return target.getRepoStateEvents(requestedRepo)
        }
      }
      if (property === 'appendRepo') {
        return async (...args: Parameters<BuildStore['appendRepo']>) => {
          const event = args[1]
          if (!delayed && event.type === 'dispatcher.intake-set') {
            delayed = true
            intakeEntered.resolve()
            await releaseIntake.promise
          }
          return target.appendRepo(...args)
        }
      }
      const value = Reflect.get(target, property, target) as unknown
      return typeof value === 'function' ? value.bind(target) : value
    },
  }) as BuildStore

  let input: ((event: TerminalInputEvent) => void) | undefined
  let output = ''
  const write = (chunk: string): void => {
    output += chunk
  }
  const childDone = deferred<DispatchChildResult>()
  const frontend = new DispatchFrontend({
    repo,
    storeRef: 'memory',
    store,
    env: { USER: 'operator' },
    terminal: {
      write,
      modes: createTerminalModeController(write, write),
      columns: 100,
      rows: 30,
      interactive: true,
    },
    input: {
      start(handler) {
        input = handler
        return () => {
          input = undefined
        }
      },
    },
    once: false,
    launchChild: ({ run }) => {
      const startup = backing.appendRepoWithArtifacts(
        repo,
        [
          {
            kind: 'dispatcher-effective-config',
            content: JSON.stringify({
              capacity: 2,
              roles: { default: { runtime: 'claude' } },
              tickets: { source: 'file', readyState: 'ready' },
            }),
          },
        ],
        (artifacts) => ({
          actor: DISPATCHER,
          type: 'dispatcher.run-started',
          payload: {
            run,
            pid: 999,
            effectiveConfig: {
              kind: artifacts[0]!.kind,
              rev: artifacts[0]!.revision,
            },
            roleWarnings: [],
          },
        }),
      )
      return {
        completed: startup.then(() => childDone.promise),
        async stop() {},
      }
    },
  })

  const running = frontend.run()
  await waitFor(() => output.includes('alpha') && input !== undefined, 'first dashboard frame')
  await backing.appendRepo(repo, {
    actor: humanActor('operator'),
    type: 'dispatcher.pause-set',
    payload: { enabled: false },
  })
  await waitFor(() => repositoryReads.some((read) => read.sinceSeq > 0), 'incremental repo cursor')
  // The frontend journal cursor still advances incrementally.
  expect(repositoryReads.filter((read) => read.sinceSeq > 0).length).toBeGreaterThan(0)
  // AUT-534: the initial fold is the canonical seed (issued pre-launch by
  // the warm-up), never the journal's state events. With an empty-at-seed
  // journal the seed leaves the cursor at 0, so the delta path may read from
  // zero until the child's first facts advance it. The invariant that rules
  // out a whole-journal rescan is monotonicity: once the cursor has advanced,
  // no read ever returns to zero.
  expect(boundedReads).toBe(0)
  let cursorAdvanced = false
  for (const read of repositoryReads) {
    if (read.sinceSeq > 0) cursorAdvanced = true
    else expect(cursorAdvanced, 'a from-zero journal read after the cursor advanced').toBe(false)
  }

  // Occupy the Store-action queue, then navigate and confirm abort while both
  // that action and the child kernel remain unresolved.
  input!({ type: 'text', text: 'i' })
  await intakeEntered.promise
  input!({ type: 'text', text: 'p' })
  input!({ type: 'text', text: 'o' })
  input!({ type: 'text', text: 'h' })
  input!({ type: 'down' })
  input!({ type: 'enter' })
  expect(output).toContain('Keys: d discard  a abort  Esc back')
  input!({ type: 'escape' })
  input!({ type: 'text', text: 'a' })
  expect(output).toContain('Abort alpha and delete its workspace')
  input!({ type: 'enter' })
  input!({ type: 'down' })
  input!({ type: 'text', text: 'd' })
  expect(output).toContain('beta')

  releaseIntake.resolve()
  await waitFor(async () => {
    const alpha = await backing.getEvents('alpha')
    const beta = await backing.getEvents('beta')
    return (
      alpha.some((event) => event.type === 'build.abort-requested') &&
      beta.some((event) => event.type === 'build.discard-requested')
    )
  }, 'captured build-control writes')
  const alphaEvents = await backing.getEvents('alpha')
  const betaEvents = await backing.getEvents('beta')
  expect(alphaEvents.filter((event) => event.type === 'build.abort-requested')).toHaveLength(1)
  expect(betaEvents.some((event) => event.type === 'build.abort-requested')).toBe(false)
  expect(betaEvents.some((event) => event.type === 'build.discard-requested')).toBe(true)
  let repoEvents = await backing.getRepoEvents(repo)
  expect(
    repoEvents.some(
      (event) =>
        event.type === 'dispatcher.operator-reported' &&
        event.payload.message === 'build alpha: abort requested',
    ),
  ).toBe(true)
  expect(
    repoEvents.some(
      (event) => event.type === 'dispatcher.intake-set' && event.payload.enabled === false,
    ),
  ).toBe(true)
  expect(
    repoEvents.some(
      (event) => event.type === 'dispatcher.pause-set' && event.payload.enabled === true,
    ),
  ).toBe(true)
  expect(repoEvents.some((event) => event.type === 'dispatcher.auto-merge-default-set')).toBe(false)
  expect(repoEvents.some((event) => event.type === 'harvest.pause-requested')).toBe(true)

  // Resume and countermand the Harvest gate while the child is still gated.
  input!({ type: 'up' })
  input!({ type: 'up' })
  input!({ type: 'text', text: 'r' })
  input!({ type: 'text', text: 'h' })
  await waitFor(async () => {
    repoEvents = await backing.getRepoEvents(repo)
    return (
      repoEvents.some(
        (event) => event.type === 'dispatcher.pause-set' && event.payload.enabled === false,
      ) && repoEvents.some((event) => event.type === 'harvest.resume-requested')
    )
  }, 'resume controls')

  input!({ type: 'interrupt' })
  expect(output).toContain('\x1b[?1049l')
  childDone.resolve({ outcome: 'forced', exitCode: 137, signal: 'SIGKILL' })
  await running
})

test('frontend renders the dispatcher-published triage count and never fabricates one', async () => {
  const repo = '/triage-repo'
  const backing = new MemoryBuildStore()
  await backing.ensureRepo(repo)
  await backing.createBuild({ slug: 'source', repo })
  const tick = (run: string, extra: Record<string, unknown>) =>
    backing.appendRepo(repo, {
      actor: DISPATCHER,
      type: 'dispatcher.tick-completed',
      payload: {
        run,
        queued: 0,
        ...extra,
        counters: tickCounters,
        janitorDiagnostics: ['janitor diagnostic'],
        ticketDiagnostics: ['ticket diagnostic'],
        creationDiagnostics: ['creation diagnostic'],
        dependencyDiagnostics: [
          'incomplete blocker',
          'absent blocker',
          'dependency cycle',
          'self dependency',
        ],
      },
    })

  const childDone = deferred<DispatchChildResult>()
  const frames: Array<{ triage: number | undefined; warnings: readonly string[] }> = []
  let childRun: string | undefined
  const write = (_chunk: string): void => {}
  // Execution mode renders published status and never reads the source.
  let sourceReads = 0
  const tickets = Object.assign(new FakeTicketSource(), {
    countStates: async () => {
      sourceReads++
      return [{ name: 'Triage', tickets: 1 }]
    },
  })
  const frontend = new DispatchFrontend({
    repo,
    storeRef: 'memory',
    store: backing,
    ticketSource: async () => tickets,
    env: {},
    terminal: {
      write,
      modes: createTerminalModeController(write, write),
      columns: 100,
      rows: 24,
      interactive: true,
    },
    input: { start: () => () => {} },
    once: false,
    resolveDashboardRenderer: () => (model) => {
      frames.push({ triage: model.triage, warnings: model.warningLines ?? [] })
      return ['frame']
    },
    launchChild: ({ run }) => {
      childRun = run
      const startup = backing
        .appendRepoWithArtifacts(
          repo,
          [
            {
              kind: 'dispatcher-effective-config',
              content: JSON.stringify({
                capacity: 1,
                roles: { default: { runtime: 'claude' } },
                policy: { harvestThreshold: 7 },
                tickets: { source: 'file', readyState: 'ready' },
              }),
            },
          ],
          (artifacts) => ({
            actor: DISPATCHER,
            type: 'dispatcher.run-started',
            payload: {
              run,
              pid: 999,
              effectiveConfig: { kind: artifacts[0]!.kind, rev: artifacts[0]!.revision },
              roleWarnings: [],
            },
          }),
        )
        // A legacy display key has no visible effect, and an unsampled tick
        // leaves the count unknown rather than zero.
        .then(() => tick(run, { observations: 99 }))
      return { completed: startup.then(() => childDone.promise), async stop() {} }
    },
  })

  const running = frontend.run()
  await waitFor(() => frames.length > 0, 'first frame before any triage sample')
  expect(frames.every((frame) => frame.triage === undefined)).toBe(true)
  // Routine tick diagnostics stay out of the warning region.
  expect(frames.flatMap((frame) => frame.warnings)).toEqual([])

  await tick(childRun!, { triage: 4 })
  await waitFor(() => frames.some((frame) => frame.triage === 4), 'published triage count')
  // A failed kernel tick keeps the last published value.
  const beforeFailure = frames.length
  await backing.appendRepo(repo, {
    actor: DISPATCHER,
    type: 'dispatcher.tick-failed',
    payload: { run: childRun!, error: 'tracker offline' },
  })
  await waitFor(
    () => frames.slice(beforeFailure).some((frame) => frame.warnings.length > 0),
    'failed tick frame',
  )
  expect(frames.at(-1)?.triage).toBe(4)
  expect(frames.some((frame) => frame.triage === 0)).toBe(false)
  expect(sourceReads).toBe(0)

  childDone.resolve({ outcome: 'normal', exitCode: 0 })
  await running
})

test('harvest run controls preserve the frontend no-action compatibility report', async () => {
  const invoke = async (
    name: string,
    seed: (store: MemoryBuildStore, repo: string) => Promise<void>,
    run: string | undefined,
  ) => {
    const repo = `/harvest-control-${name}`
    const store = new MemoryBuildStore()
    await store.ensureRepo(repo)
    await seed(store, repo)
    const before = (await store.getRepoEvents(repo)).length
    const frontend = new DispatchFrontend({
      repo,
      storeRef: 'memory',
      store,
      env: { USER: 'frontend-operator' },
      terminal: {
        write: () => {},
        modes: createTerminalModeController(
          () => {},
          () => {},
        ),
        columns: 80,
        rows: 24,
        interactive: true,
      },
      input: { start: () => () => {} },
      once: true,
    })

    const harvestRun = Reflect.get(frontend, 'harvestRun') as (
      expectedRun: string | undefined,
    ) => Promise<void>
    await harvestRun.call(frontend, run)
    return (await store.getRepoEvents(repo)).slice(before)
  }
  const start = async (store: MemoryBuildStore, repo: string): Promise<void> => {
    await store.appendRepo(repo, {
      actor: KERNEL,
      type: 'harvest.started',
      payload: {
        run: 'h_frontend',
        observations: [{ build: 'source', seq: 1 }],
        scan: { kind: 'harvest-scan', rev: 0 },
      },
    })
  }
  const fail = async (store: MemoryBuildStore, repo: string): Promise<void> => {
    await start(store, repo)
    await store.appendRepo(repo, {
      actor: KERNEL,
      type: 'harvest.failed',
      payload: {
        run: 'h_frontend',
        step: 'scan',
        attempt: 1,
        error: 'store unavailable',
        willRetry: false,
      },
    })
  }
  const reportMessages = (events: Awaited<ReturnType<typeof invoke>>): string[] =>
    events.flatMap((event) =>
      event.type === 'dispatcher.operator-reported' ? [event.payload.message] : [],
    )

  const missing = await invoke('missing', async () => {}, undefined)
  expect(missing.map((event) => event.type)).toEqual(['dispatcher.operator-reported'])
  expect(reportMessages(missing)).toEqual([
    'harvest run action ignored: selected run is no longer active',
  ])

  const unavailable = await invoke(
    'unavailable',
    async (store, repo) => {
      await start(store, repo)
      const projected = projectHarvest(await store.getRepoEvents(repo))
      expect(projected).toMatchObject({ run: 'h_frontend', status: 'running' })
      expect(projected?.action).toBeUndefined()
    },
    'h_frontend',
  )
  expect(unavailable.map((event) => event.type)).toEqual(['dispatcher.operator-reported'])
  expect(reportMessages(unavailable)).toEqual([
    'harvest run action ignored: selected run is no longer active',
  ])
  expect(reportMessages(unavailable)).not.toContain('harvest run has no available action')

  const successful = await invoke('successful', fail, 'h_frontend')
  expect(successful.map((event) => event.type)).toEqual([
    'harvest.resume-requested',
    'dispatcher.operator-reported',
  ])
  expect(reportMessages(successful)).toEqual(['harvest: resume requested'])

  const pending = await invoke(
    'pending',
    async (store, repo) => {
      await fail(store, repo)
      await store.appendRepo(repo, {
        actor: humanActor('other-operator'),
        type: 'harvest.resume-requested',
        payload: {},
      })
    },
    'h_frontend',
  )
  expect(pending.map((event) => event.type)).toEqual(['dispatcher.operator-reported'])
  expect(reportMessages(pending)).toEqual(['harvest run: resume acknowledgement pending'])
})

test('frontend reveals a reclaimed-session message against the candidate detail model', async () => {
  const repo = '/reclaimed-message-repo'
  const store = new MemoryBuildStore()
  await store.ensureRepo(repo)
  const slug = 'reclaimed-message'
  const ticket = { source: 'fake', id: 'AUT-1', title: 'Reclaimed message' }
  await store.createBuild({ slug, repo, ticket, branch: `ab/${slug}` })
  await store.append(slug, {
    actor: DISPATCHER,
    type: 'build.created',
    payload: { repo, ticket, baseBranch: 'main' },
  })
  await store.append(slug, {
    actor: KERNEL,
    type: 'session.started',
    payload: {
      session: 's_reclaimed',
      role: 'implement',
      runner: 'pi',
      phase: 'implement',
      round: 1,
    },
  })
  await store.append(slug, {
    actor: KERNEL,
    type: 'session.ended',
    payload: {
      session: 's_reclaimed',
      outcome: 'reclaimed',
      reclaimedBy: { instance: 'runner-2', resumedFromSeq: 2 },
    },
  })
  for (let round = 2; round <= 9; round += 1) {
    await store.append(slug, {
      actor: KERNEL,
      type: 'session.started',
      payload: {
        session: `s_open_${round}`,
        role: 'implement',
        runner: 'pi',
        phase: 'implement',
        round,
      },
    })
  }

  const columns = 100
  const rows = 12
  const message = 'This session was reclaimed by a recovering runner; transcript unavailable.'
  const detailPaints: Array<{
    message?: string
    scroll: number
    limit: number
    frame: string
  }> = []
  let buildPainted = false
  let input: ((event: TerminalInputEvent) => void) | undefined
  const childDone = deferred<DispatchChildResult>()
  const frontend = new DispatchFrontend({
    repo,
    storeRef: 'memory',
    store,
    env: {},
    terminal: {
      write: () => {},
      modes: createTerminalModeController(
        () => {},
        () => {},
      ),
      columns,
      rows,
      interactive: true,
    },
    input: {
      start(handler) {
        input = handler
        return () => {
          input = undefined
        }
      },
    },
    once: false,
    resolveDashboardRenderer: () => (model, options) => {
      const frame = renderDashboard(model, { ...options, color: false })
      buildPainted ||= model.builds.some((build) => build.slug === slug)
      if (model.view?.kind === 'detail') {
        detailPaints.push({
          ...(model.view.message !== undefined ? { message: model.view.message } : {}),
          scroll: model.view.scroll,
          limit: detailScrollLimit(model, dashboardContentWidth(columns), paintableRows(rows)),
          frame: frame.join('\n'),
        })
      }
      return frame
    },
    launchChild: ({ run }) => {
      const startup = store.appendRepoWithArtifacts(
        repo,
        [
          {
            kind: 'dispatcher-effective-config',
            content: JSON.stringify({
              capacity: 1,
              roles: { default: { runtime: 'claude' } },
              tickets: { source: 'file', readyState: 'ready' },
            }),
          },
        ],
        (artifacts) => ({
          actor: DISPATCHER,
          type: 'dispatcher.run-started',
          payload: {
            run,
            pid: 999,
            effectiveConfig: { kind: artifacts[0]!.kind, rev: artifacts[0]!.revision },
            roleWarnings: [],
          },
        }),
      )
      return { completed: startup.then(() => childDone.promise), async stop() {} }
    },
  })

  const running = frontend.run()
  await waitFor(() => input !== undefined && buildPainted, 'first build frame')
  input!({ type: 'down' })
  input!({ type: 'enter' })
  await waitFor(() => detailPaints.length > 0, 'build detail')

  for (let index = 0; index < 100; index += 1) input!({ type: 'down' })
  const before = detailPaints.at(-1)!
  expect(before.message).toBeUndefined()
  expect(before.limit).toBeGreaterThan(0)
  expect(before.scroll).toBe(before.limit)

  const paintBoundary = detailPaints.length
  input!({ type: 'enter' })
  await waitFor(
    () => detailPaints.slice(paintBoundary).some((paint) => paint.message === message),
    'reclaimed-session message paint',
  )
  const firstMessagePaint = detailPaints
    .slice(paintBoundary)
    .find((paint) => paint.message === message)!
  expect(firstMessagePaint.limit).toBeGreaterThan(before.limit)
  expect(firstMessagePaint.scroll).toBeGreaterThan(before.scroll)
  expect(firstMessagePaint.scroll).toBe(firstMessagePaint.limit)
  expect(firstMessagePaint.scroll).toBeLessThanOrEqual(firstMessagePaint.limit)
  expect(firstMessagePaint.frame).toContain(message)

  childDone.resolve({ outcome: 'normal', exitCode: 0 })
  await running
})

test('frontend rejects an abort confirmation that becomes terminal while its action is queued', async () => {
  const repo = '/stale-abort-repo'
  const backing = new MemoryBuildStore()
  await backing.ensureRepo(repo)
  for (const slug of ['alpha', 'beta']) {
    const ticket = { source: 'fake', id: slug, title: slug }
    await backing.createBuild({ slug, repo, ticket, branch: `ab/${slug}` })
    await backing.append(slug, {
      actor: DISPATCHER,
      type: 'build.created',
      payload: { repo, ticket, baseBranch: 'main' },
    })
  }

  const intakeEntered = deferred<void>()
  const releaseIntake = deferred<void>()
  let delayed = false
  const store = new Proxy(backing, {
    get(target, property) {
      if (property === 'appendRepo') {
        return async (...args: Parameters<BuildStore['appendRepo']>) => {
          if (!delayed && args[1].type === 'dispatcher.intake-set') {
            delayed = true
            intakeEntered.resolve()
            await releaseIntake.promise
          }
          return target.appendRepo(...args)
        }
      }
      const value = Reflect.get(target, property, target) as unknown
      return typeof value === 'function' ? value.bind(target) : value
    },
  }) as BuildStore

  let input: ((event: TerminalInputEvent) => void) | undefined
  let output = ''
  const write = (chunk: string): void => {
    output += chunk
  }
  const childDone = deferred<DispatchChildResult>()
  let confirmationSlug: string | undefined
  const frontend = new DispatchFrontend({
    repo,
    storeRef: 'memory',
    store,
    env: { USER: 'operator' },
    terminal: {
      write,
      modes: createTerminalModeController(write, write),
      columns: 100,
      rows: 30,
      interactive: true,
    },
    input: {
      start(handler) {
        input = handler
        return () => {
          input = undefined
        }
      },
    },
    once: false,
    resolveDashboardRenderer: () => (model, options) => {
      confirmationSlug = model.abortConfirmation?.slug
      return renderDashboard(model, options)
    },
    launchChild: ({ run }) => {
      const startup = backing.appendRepoWithArtifacts(
        repo,
        [
          {
            kind: 'dispatcher-effective-config',
            content: JSON.stringify({
              capacity: 1,
              roles: { default: { runtime: 'claude' } },
              tickets: { source: 'file', readyState: 'ready' },
            }),
          },
        ],
        (artifacts) => ({
          actor: DISPATCHER,
          type: 'dispatcher.run-started',
          payload: {
            run,
            pid: 999,
            effectiveConfig: { kind: artifacts[0]!.kind, rev: artifacts[0]!.revision },
            roleWarnings: [],
          },
        }),
      )
      return {
        completed: startup.then(() => childDone.promise),
        async stop() {},
      }
    },
  })

  const running = frontend.run()
  await waitFor(() => output.includes('alpha') && input !== undefined, 'first dashboard frame')

  input!({ type: 'text', text: 'i' })
  await intakeEntered.promise
  input!({ type: 'down' })
  input!({ type: 'text', text: 'a' })
  expect(output).toContain('Abort alpha and delete its workspace')
  expect(confirmationSlug).toBe('alpha')

  await backing.append('alpha', {
    actor: DISPATCHER,
    type: 'build.completed',
    payload: { outcome: 'abandoned' },
  })
  input!({ type: 'enter' })

  // The stale alpha confirmation is queued, but a new beta confirmation is
  // process-local state and must survive alpha's eventual stale dismissal.
  input!({ type: 'down' })
  input!({ type: 'text', text: 'a' })
  expect(confirmationSlug).toBe('beta')
  releaseIntake.resolve()

  await waitFor(async () => {
    const events = await backing.getRepoEvents(repo)
    return events.some(
      (event) =>
        event.type === 'dispatcher.operator-reported' &&
        event.payload.level === 'warning' &&
        event.payload.message ===
          'build alpha: abort confirmation dismissed because the build state changed',
    )
  }, 'stale abort warning')

  const buildEvents = await backing.getEvents('alpha')
  expect(buildEvents.some((event) => event.type === 'build.abort-requested')).toBe(false)
  expect(confirmationSlug).toBe('beta')
  const repoEvents = await backing.getRepoEvents(repo)
  expect(
    repoEvents.some(
      (event) =>
        event.type === 'dispatcher.operator-reported' &&
        (event.payload.message === 'build alpha: abort requested' ||
          event.payload.message === 'build alpha: action recorded'),
    ),
  ).toBe(false)
  await waitFor(
    () => output.includes('abort confirmation dismissed because the build state changed'),
    'operator-visible stale abort warning',
  )

  input!({ type: 'interrupt' })
  childDone.resolve({ outcome: 'normal', exitCode: 0 })
  await running
})

test.each<[string, DispatchChildResult, string]>([
  [
    'a recorded normal outcome with a nonzero exit',
    { outcome: 'normal', exitCode: 17 },
    'dispatcher kernel normal (exit code 17)',
  ],
  [
    'an unsolicited failure, keeping its detail and process evidence',
    { outcome: 'abnormal', exitCode: 2, signal: 'SIGTERM', error: 'adapter startup exploded' },
    'dispatcher kernel failed: adapter startup exploded (exit code 2, signal SIGTERM)',
  ],
])('frontend rejects %s from the child', async (_case, result, message) => {
  const repo = '/child-failure-repo'
  const store = new MemoryBuildStore()
  await store.ensureRepo(repo)
  const childDone = deferred<DispatchChildResult>()
  const frontend = new DispatchFrontend({
    repo,
    storeRef: 'memory',
    store,
    env: {},
    terminal: {
      write: () => {},
      modes: createTerminalModeController(
        () => {},
        () => {},
      ),
      columns: 80,
      rows: 24,
      interactive: true,
    },
    input: { start: () => () => {} },
    once: false,
    launchChild: () => ({ completed: childDone.promise, async stop() {} }),
  })

  const running = frontend.run()
  childDone.resolve(result)
  await expect(running).rejects.toThrow(message)
})

test('frontend keeps the durable effective config across rejection and adopts a published reload', async () => {
  const repo = '/reload-repo'
  const store = new MemoryBuildStore()
  await store.ensureRepo(repo)
  const childDone = deferred<DispatchChildResult>()
  const frames: Array<{
    capacity: number
    warnings: readonly string[]
    availableUpgrade?: string
  }> = []
  let runId = ''
  // Presentation polls on test time: each check first advances the refresh
  // clock past a scheduled idle poll instead of waiting it out.
  const { FakeRefreshScheduler } = await import('../testing/refresh-scheduler')
  const time = new FakeRefreshScheduler()
  const polled = (predicate: () => boolean) => async () => {
    await time.advance(1_000)
    return predicate()
  }
  const write = (_chunk: string): void => {}
  const configContent = (capacity: number): string =>
    JSON.stringify({
      ...historicalEffectiveConfig(true),
      capacity,
      roles: { default: { runtime: 'claude' } },
      tickets: { source: 'file', readyState: 'ready' },
    })
  const frontend = new DispatchFrontend({
    repo,
    storeRef: 'memory',
    store,
    env: {},
    terminal: {
      write,
      modes: createTerminalModeController(write, write),
      columns: 80,
      rows: 24,
      interactive: true,
    },
    input: { start: () => () => {} },
    once: false,
    refreshScheduler: time,
    resolveDashboardRenderer: () => (model) => {
      frames.push({
        capacity: model.active.limit,
        warnings: model.warningLines ?? [],
        ...(model.availableUpgrade !== undefined
          ? { availableUpgrade: model.availableUpgrade }
          : {}),
      })
      return ['frame']
    },
    launchChild: ({ run }) => {
      runId = run
      const startup = store.appendRepoWithArtifacts(
        repo,
        [{ kind: 'dispatcher-effective-config', content: configContent(2) }],
        (artifacts) => ({
          actor: DISPATCHER,
          type: 'dispatcher.run-started',
          payload: {
            run,
            pid: 999,
            effectiveConfig: {
              kind: artifacts[0]!.kind,
              rev: artifacts[0]!.revision,
            },
            roleWarnings: [],
          },
        }),
      )
      return {
        completed: startup.then(() => childDone.promise),
        async stop() {},
      }
    },
  })

  const running = frontend.run()
  await waitFor(() => frames.some((frame) => frame.capacity === 2), 'startup effective config')
  await store.appendRepo(repo, {
    actor: DISPATCHER,
    type: 'dispatcher.config-rejected',
    payload: { run: runId, error: 'invalid capacity on disk' },
  })
  await waitFor(
    polled(() => frames.some((frame) => frame.warnings.some((line) => line.includes('rejected')))),
    'rejected reload notice',
  )
  expect(frames.at(-1)?.capacity).toBe(2)

  await store.appendRepoWithArtifacts(
    repo,
    [
      { kind: 'dispatcher-config', content: 'capacity = 3' },
      { kind: 'dispatcher-effective-config', content: configContent(3) },
    ],
    (artifacts) => ({
      actor: DISPATCHER,
      type: 'dispatcher.config-reloaded',
      payload: {
        artifact: { kind: artifacts[0]!.kind, rev: artifacts[0]!.revision },
        restartRequired: [],
        effectiveChanged: true,
        run: runId,
        effectiveConfig: { kind: artifacts[1]!.kind, rev: artifacts[1]!.revision },
        roleWarnings: [],
      },
    }),
  )
  await waitFor(
    polled(() => frames.some((frame) => frame.capacity === 3)),
    'accepted effective config',
  )

  await store.appendRepo(repo, {
    actor: DISPATCHER,
    type: 'dispatcher.upgrade-available',
    payload: { run: runId, version: '0.5.0' },
  })
  await waitFor(
    polled(() => frames.some((frame) => frame.availableUpgrade === '0.5.0')),
    'durable upgrade notice',
  )

  childDone.resolve({ outcome: 'normal', exitCode: 0 })
  await running
}, 30_000)

// ── The read-only session view (production frontend path) ───────────────────
//
// The capture harness can only drive DispatchLoop; these tests exercise the
// controller production `ab dispatch` actually runs.

const SESSION_VIEW_PARTS = [
  sessionPart({ session: 's_watch', role: 'implement', runner: 'pi', phase: 'implement' }),
  promptPart('watch the limiter'),
  startPart('m1'),
  startStepPart(),
  reasoningStartPart('r1'),
  reasoningDeltaPart('r1', 'weighing the throttle window'),
  reasoningEndPart('r1'),
  textStartPart('t1'),
  textDeltaPart('t1', 'adding the limiter now'),
  toolInputPart('c1', 'bash', { command: 'bun test' }),
]

interface SessionViewHarness {
  frontend: DispatchFrontend
  store: MemoryBuildStore
  slug: string
  streamId: string
  press: (event: TerminalInputEvent) => void
  output: () => string
  /** The most recent painted frame, escapes stripped. */
  frame: () => string
  /** Renderer invocations — one per paint timer tick. */
  paints: () => number
  /** The `now` each renderer invocation received, in paint order. */
  nows: () => number[]
  focus: (focused: boolean) => void
  /** Stop the run: interrupt, then release the gated child. */
  finish: () => Promise<void>
}

function webStub(
  url: string,
): NonNullable<ConstructorParameters<typeof DispatchFrontend>[0]['web']> {
  return {
    dispatch: {
      hub: new WebModelHub({}),
      url,
      publishFacts: () => {},
      attachStore: () => {},
      close: async () => {},
    },
  }
}

async function seedSessionViewHarness(
  overrides: {
    viewer?: boolean
    clock?: () => Date
    controlTickets?: () => ControlTickets
    /** Wrap the store (for a slow or pruned readStream). */
    refreshScheduler?: import('./dashboard/refresh').RefreshScheduler
    wrapStore?: (store: MemoryBuildStore) => BuildStore
    columns?: number
    rows?: number
    /** `--web`: the served URL the TTY dashboard pins to its top line. */
    webUrl?: string
  } = {},
): Promise<SessionViewHarness> {
  const repo = '/session-view-repo'
  const store = new MemoryBuildStore()
  await store.ensureRepo(repo)
  const slug = 'watched'
  const ticket = { source: 'fake', id: 'AUT-WATCH', title: 'Watched' }
  await store.createBuild({ slug, repo, ticket, branch: `ab/${slug}` })
  await store.append(slug, {
    actor: DISPATCHER,
    type: 'build.created',
    payload: { repo, ticket, baseBranch: 'main' },
  })
  const stream = await store.createStream({ kind: 'build', build: slug }, 'session:s_watch')
  await store.appendStreamParts(stream.id, SESSION_VIEW_PARTS)
  await store.append(slug, {
    actor: KERNEL,
    type: 'session.started',
    payload: {
      session: 's_watch',
      role: 'implement',
      runner: 'pi',
      phase: 'implement',
      stream: stream.id,
    },
  })
  const seedRun = (run: string): Promise<unknown> =>
    store.appendRepoWithArtifacts(
      repo,
      [
        {
          kind: 'dispatcher-effective-config',
          content: JSON.stringify({
            capacity: 2,
            roles: { default: { runtime: 'claude' } },
            tickets: { source: 'file', readyState: 'ready' },
          }),
        },
      ],
      (artifacts) => ({
        actor: DISPATCHER,
        type: 'dispatcher.run-started',
        payload: {
          run,
          pid: 999,
          effectiveConfig: { kind: artifacts[0]!.kind, rev: artifacts[0]!.revision },
          roleWarnings: [],
        },
      }),
    )

  const chunks: string[] = []
  let handler: ((event: TerminalInputEvent) => void) | undefined
  let focus: ((focused: boolean) => void) | undefined
  let paintCount = 0
  const paintNows: number[] = []
  const childDone = deferred<DispatchChildResult>()
  if (overrides.viewer) await seedRun('remote-dispatcher')
  const frontend = new DispatchFrontend({
    ...(overrides.viewer ? { viewer: {} } : {}),
    repo,
    storeRef: 'memory',
    store: overrides.wrapStore ? overrides.wrapStore(store) : store,
    ...(overrides.controlTickets ? { controlTickets: overrides.controlTickets } : {}),
    ...(overrides.clock !== undefined ? { clock: overrides.clock } : {}),
    ...(overrides.refreshScheduler !== undefined
      ? { refreshScheduler: overrides.refreshScheduler }
      : {}),
    ...(overrides.webUrl !== undefined ? { web: webStub(overrides.webUrl) } : {}),
    env: {},
    terminal: {
      write: (chunk: string) => chunks.push(chunk),
      modes: createTerminalModeController(
        (chunk: string) => chunks.push(chunk),
        (chunk: string) => chunks.push(chunk),
      ),
      columns: overrides.columns ?? 100,
      rows: overrides.rows ?? 30,
      interactive: true,
    },
    input: {
      start: (h, hooks) => {
        focus = hooks?.onFocus
        handler = h
        return () => {
          handler = undefined
        }
      },
    },
    once: false,
    resolveDashboardRenderer: () => (model, opts) => {
      paintCount += 1
      paintNows.push(opts.now)
      return renderDashboard(model, opts)
    },
    launchChild: ({ run }) => ({
      completed: seedRun(run).then(() => childDone.promise),
      async stop() {},
    }),
  })
  const running = frontend.run()
  return {
    frontend,
    store,
    slug,
    streamId: stream.id,
    press: (event) => handler?.(event),
    output: () => stripAnsi(chunks.join('')),
    frame: () => stripAnsi(chunks.join('').split('\x1b[2J\x1b[1;1H').at(-1) ?? ''),
    paints: () => paintCount,
    nows: () => [...paintNows],
    focus: (focused) => focus?.(focused),
    finish: async () => {
      handler?.({ type: 'interrupt' })
      childDone.resolve({ outcome: 'forced', exitCode: 137, signal: 'SIGKILL' })
      await running
    },
  }
}

/** Bring the harness build to a node awaiting consent with every gate passed. */
async function seedReadyNode(h: SessionViewHarness): Promise<void> {
  await h.store.append(h.slug, {
    actor: KERNEL,
    type: 'session.ended',
    payload: {
      session: 's_watch',
      outcome: 'reclaimed',
      reclaimedBy: { instance: 'test', resumedFromSeq: 0 },
    },
  })
  await h.store.append(h.slug, {
    actor: DISPATCHER,
    type: 'build.created',
    payload: {
      repo: '/session-view-repo',
      ticket: { source: 'fake', id: 'AUT-WATCH' },
      baseBranch: 'main',
      kind: 'node',
    },
  })
  await h.store.append(h.slug, {
    actor: DISPATCHER,
    type: 'node.opened',
    payload: { sha: 'parent' },
  })
  await h.store.append(h.slug, {
    actor: DISPATCHER,
    type: 'integration.observed',
    payload: { openChildren: [], diagnostics: [], contributions: ['child'] },
  })
  await h.store.append(h.slug, {
    actor: KERNEL,
    type: 'integration.prepared',
    payload: { id: 'cycle', head: 'head', parent: 'parent', config: 'config' },
  })
  await h.store.append(h.slug, {
    actor: DISPATCHER,
    type: 'pr.opened',
    payload: { pr: { number: 1, url: 'https://forge/1', headSha: 'head' } },
  })
  await h.store.append(h.slug, {
    actor: DISPATCHER,
    type: 'landing.decided',
    payload: {
      candidate: { head: 'head', parent: 'parent', cycle: 'cycle' },
      from: 'node',
      into: { kind: 'root' },
      labels: [],
      mode: 'consent',
      rule: { default: true },
    },
  })
  const controller = h.frontend as unknown as { renderOnce(): Promise<void> }
  await controller.renderOnce()
}

test('a viewer merge key records consent for a ready node using a fresh ticket-source read', async () => {
  let reads = 0
  const tickets = new FakeTicketSource()
  const h = await seedSessionViewHarness({
    viewer: true,
    controlTickets: () => ({
      ticketSource: async () => {
        reads++
        return tickets
      },
    }),
  })
  try {
    await waitFor(() => h.output().includes('watched'), 'initial frame')
    await seedReadyNode(h)
    h.press({ type: 'down' })
    h.press({ type: 'text', text: 'l' })
    await waitFor(
      async () => (await h.store.getEvents(h.slug)).some((e) => e.type === 'build.land-requested'),
      'node merge request',
    )
    expect(reads).toBeGreaterThan(0)
  } finally {
    await h.finish()
  }
})

test('each merge key press reads the current rejected role for node completeness', async () => {
  // The node's only open child sits in Rejected; the configured role decides
  // whether it still holds the node incomplete.
  const tickets = new FakeTicketSource([
    {
      ref: { source: 'fake', id: 'AUT-CHILD' },
      target: 'AUT-WATCH',
      revision: 'r1',
      title: 'Rejected child',
      body: '',
      state: 'Rejected',
      resolved: false,
      labels: [],
    },
  ])
  let rejectedState = 'Declined'
  let opens = 0
  const h = await seedSessionViewHarness({
    controlTickets: () =>
      lazyTicketSource(async () => {
        opens++
        return {
          source: tickets,
          config: { tickets: { source: 'file', readyState: 'ready', rejectedState } },
        } as unknown as ResolvedTicketCommand
      }),
  })
  try {
    await waitFor(() => h.output().includes('watched'), 'initial frame')
    await seedReadyNode(h)
    h.press({ type: 'down' })
    h.press({ type: 'text', text: 'l' })
    await waitFor(() => opens === 1, 'first merge request')
    await waitFor(
      async () =>
        (await h.store.getRepoEvents('/session-view-repo')).some(
          (event) =>
            event.type === 'dispatcher.operator-reported' &&
            event.payload.message.includes('Node is incomplete'),
        ),
      'incomplete refusal',
    )
    const landed = async () =>
      (await h.store.getEvents(h.slug)).filter((e) => e.type === 'build.land-requested')
    expect(await landed()).toHaveLength(0)

    // A hot reload moves the role onto the child's state.
    rejectedState = 'Rejected'
    h.press({ type: 'text', text: 'l' })
    await waitFor(async () => (await landed()).length === 1, 'second merge request lands')
    expect(opens).toBe(2)
  } finally {
    await h.finish()
  }
})

test('Enter on a session with a stream opens the read-only session view; every control key is inert', async () => {
  const h = await seedSessionViewHarness({ rows: 24 })
  await waitFor(() => h.output().includes('watched'), 'first dashboard frame')
  const before = await h.store.getEvents(h.slug)

  h.press({ type: 'down' })
  h.press({ type: 'enter' })
  await waitFor(() => h.output().includes('Build  watched'), 'detail view')
  // The single session is auto-selected; Enter opens its stream view.
  h.press({ type: 'enter' })
  await waitFor(() => h.output().includes('Session  watched'), 'session view')
  // The first feed poll lands the projection within one poll interval.
  await waitFor(
    () => h.frame().includes('Prompt: watch the limiter'),
    'session projection within one poll',
  )
  const frame = h.frame()
  expect(frame).toContain(`session s_watch · ${h.streamId} · live`)
  expect(frame).toContain('implement · pi · phase implement')
  expect(frame).toContain('Prompt: watch the limiter')
  expect(frame).toContain('~ weighing the throttle window')
  expect(frame).toContain('adding the limiter now')
  expect(frame).toContain('bash({"command":"bun test"})')
  expect(frame).toContain('waiting for output')
  expect(frame).toContain('following tail')

  // New parts appear within one poll interval (the store poll at POLL_MS).
  await h.store.appendStreamParts(h.streamId, [
    toolOutputPart('c1', 'all green'),
    textDeltaPart('t1', ' with tests'),
  ])
  await waitFor(() => h.frame().includes('all green'), 'live parts within one poll')
  expect(h.frame()).not.toContain('waiting for output')

  // Strictly read-only: every control key appends no store event, opens no
  // abort confirmation, and leaves the view open.
  for (const key of [
    { type: 'text', text: 'm' },
    { type: 'text', text: 'i' },
    { type: 'text', text: 'p' },
    { type: 'text', text: 'r' },
    { type: 'text', text: 'd' },
    { type: 'text', text: 'a' },
    { type: 'text', text: 'h' },
    { type: 'enter' },
    { type: 'newline' },
    { type: 'text', text: 'x' },
    { type: 'paste', text: 'pasted' },
  ] as TerminalInputEvent[]) {
    h.press(key)
  }
  await new Promise((resolve) => setTimeout(resolve, 700))
  expect(await h.store.getEvents(h.slug)).toEqual(before)
  expect(h.frame()).toContain('Session  watched')
  expect(h.frame()).not.toContain('Abort watched')
  // Enter stayed inert: no transcript view opened on top of the session view.
  expect(h.frame()).not.toContain('Transcript  watched')

  // Follow-and-pause: grow the content beyond the viewport, Up pauses (the
  // legend flips), Down back at the bottom resumes.
  await h.store.appendStreamParts(
    h.streamId,
    Array.from({ length: 20 }, (_, index) => textDeltaPart(`u${index}`, `extra ${index}`)),
  )
  await waitFor(() => h.frame().includes('extra 19'), 'grown content')
  h.press({ type: 'up' })
  await waitFor(() => h.frame().includes('(paused)'), 'paused legend')
  expect(h.frame()).not.toContain('following tail')
  h.press({ type: 'down' })
  await waitFor(() => h.frame().includes('following tail'), 'resumed legend')

  // Escape returns to detail with the same session selected.
  h.press({ type: 'escape' })
  await waitFor(() => h.frame().includes('Build  watched'), 'back to detail')
  expect(await h.store.getEvents(h.slug)).toEqual(before)

  await h.finish()
})

test('a stream closing mid-view shows the outcome and keeps error, abort and earlier content', async () => {
  const h = await seedSessionViewHarness()
  await waitFor(() => h.output().includes('watched'), 'first dashboard frame')
  h.press({ type: 'down' })
  h.press({ type: 'enter' })
  await waitFor(() => h.output().includes('Build  watched'), 'detail view')
  h.press({ type: 'enter' })
  await waitFor(() => h.output().includes('Session  watched'), 'session view')
  await waitFor(
    () => h.frame().includes('Prompt: watch the limiter'),
    'session projection within one poll',
  )

  // These lines exist only on the parts path: assembly drops `error` and
  // `abort` chunks, so a fallback swap to the finalized document would lose
  // them. Appending before closeStream keeps the real close-time artifact
  // faithful to what the chunk log can still carry.
  await h.store.appendStreamParts(h.streamId, [
    errorPart('provider exploded'),
    abortPart('operator aborted'),
  ])
  await waitFor(() => h.frame().includes('ERROR: provider exploded'), 'live error line')
  await waitFor(() => h.frame().includes('ABORTED: operator aborted'), 'live abort line')
  await h.store.closeStream(h.streamId, 'completed')
  await waitFor(() => h.frame().includes('Stream closed: completed'), 'outcome line')
  expect(h.frame()).toContain('· closed')
  // The close must not swap sources: both lines survive on the parts path,
  // and so does the content streamed before them.
  expect(h.frame()).toContain('ERROR: provider exploded')
  expect(h.frame()).toContain('ABORTED: operator aborted')
  expect(h.frame()).toContain('bash({"command":"bun test"})')

  await h.finish()
})

test('a closed session whose chunks were pruned renders the finalized artifact document', async () => {
  const h = await seedSessionViewHarness({
    wrapStore: (inner) =>
      new Proxy(inner, {
        get(target, property) {
          if (property === 'readStream') {
            return async (streamId: string, opts?: { since?: number }) => {
              const read = await target.readStream(streamId, opts)
              return { ...read, chunks: [] }
            }
          }
          const value = Reflect.get(target, property, target) as unknown
          return typeof value === 'function' ? value.bind(target) : value
        },
      }) as BuildStore,
  })
  // Deposit the artifact exactly as closeStream would, then close with no
  // readable chunks: the view must fall back to the document.
  const { document } = await assembleUIMessageDocument(SESSION_VIEW_PARTS)
  await h.store.putArtifact(h.slug, {
    kind: `stream:${h.streamId}`,
    content: JSON.stringify(document),
    metadata: { stream: h.streamId },
  })
  await h.store.closeStream(h.streamId, 'completed')

  await waitFor(() => h.output().includes('watched'), 'first dashboard frame')
  h.press({ type: 'down' })
  h.press({ type: 'enter' })
  await waitFor(() => h.output().includes('Build  watched'), 'detail view')
  h.press({ type: 'enter' })
  await waitFor(() => h.output().includes('Session  watched'), 'session view')
  await waitFor(() => h.frame().includes('Stream closed: completed'), 'artifact fallback')
  expect(h.frame()).toContain('adding the limiter now')
  expect(h.frame()).toContain('bash({"command":"bun test"})')

  await h.finish()
})

test('the frame keeps painting with an advancing clock while a stream read is slow', async () => {
  let releaseRead!: () => void
  const gate = new Promise<void>((resolve) => {
    releaseRead = resolve
  })
  const h = await seedSessionViewHarness({
    wrapStore: (inner) =>
      new Proxy(inner, {
        get(target, property) {
          if (property === 'readStream') {
            return async (streamId: string, opts?: { since?: number }) => {
              await gate
              return target.readStream(streamId, opts)
            }
          }
          const value = Reflect.get(target, property, target) as unknown
          return typeof value === 'function' ? value.bind(target) : value
        },
      }) as BuildStore,
  })
  await waitFor(() => h.output().includes('watched'), 'first dashboard frame')
  h.press({ type: 'down' })
  h.press({ type: 'enter' })
  await waitFor(() => h.output().includes('Build  watched'), 'detail view')
  h.press({ type: 'enter' })
  await waitFor(() => h.output().includes('Session  watched'), 'session view')

  // With the read gated, the paint timer (250 ms) keeps repainting: the
  // renderer keeps being invoked with an advancing clock (elapsed time ticks
  // while the child stays gated) and the frame chrome stays on screen.
  const before = h.paints()
  const beforeNow = h.nows().at(-1)!
  await new Promise((resolve) => setTimeout(resolve, 800))
  expect(h.paints()).toBeGreaterThan(before + 1)
  expect(h.nows().at(-1)!).toBeGreaterThan(beforeNow)
  expect(h.output()).toContain('Session  watched')
  expect(h.output()).toContain('Esc back')
  releaseRead()

  // Once released, the next poll applies the read and content lands.
  await waitFor(() => h.output().includes('bash({"command":"bun test"})'), 'content after read')
  await h.finish()
})

test('Enter keeps today’s behavior for sessions without a stream', async () => {
  const repo = '/no-stream-repo'
  const store = new MemoryBuildStore()
  await store.ensureRepo(repo)
  const slug = 'legacy'
  const ticket = { source: 'fake', id: 'AUT-LEGACY', title: 'Legacy' }
  await store.createBuild({ slug, repo, ticket, branch: `ab/${slug}` })
  await store.append(slug, {
    actor: DISPATCHER,
    type: 'build.created',
    payload: { repo, ticket, baseBranch: 'main' },
  })
  // An open session without a stream, then an ended one with a transcript.
  await store.append(slug, {
    actor: KERNEL,
    type: 'session.started',
    payload: { session: 's_open', role: 'plan', runner: 'pi', phase: 'plan' },
  })
  const transcript = await store.appendWithArtifacts(
    slug,
    [
      {
        kind: 'transcript',
        content: JSON.stringify({
          turns: [
            {
              prompt: 'draft it',
              text: 'the plan text',
              usage: { inputTokens: 1, outputTokens: 1 },
            },
          ],
        }),
      },
    ],
    ([artifact]) => ({
      actor: KERNEL,
      type: 'session.ended' as const,
      payload: {
        session: 's_open',
        transcript: { kind: artifact!.kind, rev: artifact!.revision },
        usage: { inputTokens: 1, outputTokens: 1, turns: 1 },
      },
    }),
  )
  void transcript
  const seedRun = (run: string): Promise<unknown> =>
    store.appendRepoWithArtifacts(
      repo,
      [
        {
          kind: 'dispatcher-effective-config',
          content: JSON.stringify({
            capacity: 2,
            roles: { default: { runtime: 'claude' } },
            tickets: { source: 'file', readyState: 'ready' },
          }),
        },
      ],
      (artifacts) => ({
        actor: DISPATCHER,
        type: 'dispatcher.run-started',
        payload: {
          run,
          pid: 999,
          effectiveConfig: { kind: artifacts[0]!.kind, rev: artifacts[0]!.revision },
          roleWarnings: [],
        },
      }),
    )

  const chunks: string[] = []
  let handler: ((event: TerminalInputEvent) => void) | undefined
  const childDone = deferred<DispatchChildResult>()
  const frontend = new DispatchFrontend({
    repo,
    storeRef: 'memory',
    store,
    env: {},
    terminal: {
      write: (chunk: string) => chunks.push(chunk),
      modes: createTerminalModeController(
        (chunk: string) => chunks.push(chunk),
        (chunk: string) => chunks.push(chunk),
      ),
      columns: 100,
      rows: 30,
      interactive: true,
    },
    input: {
      start: (h) => {
        handler = h
        return () => {
          handler = undefined
        }
      },
    },
    once: false,
    launchChild: ({ run }) => ({
      completed: seedRun(run).then(() => childDone.promise),
      async stop() {},
    }),
  })
  const running = frontend.run()
  const finish = async (): Promise<void> => {
    handler?.({ type: 'interrupt' })
    childDone.resolve({ outcome: 'forced', exitCode: 137, signal: 'SIGKILL' })
    await running
  }

  const frames = (): string => stripAnsi(chunks.join(''))
  await waitFor(() => frames().includes('legacy'), 'first frame')
  handler?.({ type: 'down' })
  handler?.({ type: 'enter' })
  await waitFor(() => frames().includes('Build  legacy'), 'detail view')
  // The ended session is the only one; Enter renders its transcript exactly
  // as today.
  handler?.({ type: 'enter' })
  await waitFor(() => frames().includes('Transcript  legacy'), 'transcript view')
  expect(frames()).toContain('Agent: the plan text')
  handler?.({ type: 'escape' })
  await waitFor(() => frames().includes('Build  legacy'), 'back to detail')

  // A second, OPEN session without a stream: Enter is the frontend's silent
  // open-session return — no message, no view change.
  await store.append(slug, {
    actor: KERNEL,
    type: 'session.started',
    payload: { session: 's_second', role: 'implement', runner: 'pi', phase: 'implement' },
  })
  await waitFor(() => frames().includes('implement phase implement'), 'second session row')
  handler?.({ type: 'right' })
  handler?.({ type: 'enter' })
  await new Promise((resolve) => setTimeout(resolve, 700))
  expect(frames()).not.toContain('Transcript unavailable')
  expect(frames().includes('Session  legacy')).toBe(false)
  expect(frames().includes('Build  legacy')).toBe(true)

  await finish()
})

test('frontend repository traffic stays flat as finished builds accumulate (AUT-487)', async () => {
  const repo = '/digest-pressure-repo'

  const runOnce = async (finishedBuilds: number) => {
    const backing = new MemoryBuildStore()
    await backing.ensureRepo(repo)
    // One active build that renders a row.
    await backing.createBuild({ slug: 'active', repo })
    await backing.append('active', {
      actor: KERNEL,
      type: 'runner.attached',
      payload: { instance: 'active-runner', host: 'host' },
    })
    await backing.append('active', {
      actor: agentActor('implement', 's_obs'),
      type: 'observation.recorded',
      payload: { id: 'obs-1', kind: 'followup', summary: 'unclaimed observation' },
    })
    // Finished builds render no rows.
    for (let index = 1; index <= finishedBuilds; index += 1) {
      const slug = `finished-${index}`
      await backing.createBuild({ slug, repo })
      await backing.append(slug, {
        actor: DISPATCHER,
        type: 'build.created',
        payload: {
          repo,
          baseBranch: 'main',
          ticket: { source: 'fake', id: slug, title: slug },
        },
      })
      await backing.append(slug, {
        actor: DISPATCHER,
        type: 'build.completed',
        payload: { outcome: 'merged' },
      })
    }

    const counts = new Map<string, number>()
    const store = new Proxy(backing as unknown as Record<string, unknown>, {
      get(target, property) {
        if (typeof property === 'symbol') return Reflect.get(target, property, target)
        const value = (target as Record<string, unknown>)[property]
        if (typeof value !== 'function') return value
        return (...args: unknown[]) => {
          counts.set(property, (counts.get(property) ?? 0) + 1)
          return (value as (...a: unknown[]) => unknown).apply(target, args)
        }
      },
    }) as unknown as BuildStore

    let rendered = false
    const frontend = new DispatchFrontend({
      repo,
      storeRef: 'memory',
      store,
      env: {},
      terminal: {
        write: () => {},
        modes: createTerminalModeController(
          () => {},
          () => {},
        ),
        columns: 100,
        rows: 24,
        interactive: true,
      },
      input: { start: () => () => {} },
      once: true,
      resolveDashboardRenderer: () => (model) => {
        rendered = model.builds.some((build) => build.slug === 'active')
        return ['frame']
      },
      launchChild: ({ run }) => {
        const completed = store
          .appendRepoWithArtifacts(
            repo,
            [
              {
                kind: 'dispatcher-effective-config',
                content: JSON.stringify({
                  capacity: 2,
                  roles: { default: { runtime: 'claude' } },
                  policy: { harvestThreshold: 7 },
                  tickets: { source: 'file', readyState: 'ready' },
                }),
              },
            ],
            (artifacts) => ({
              actor: DISPATCHER,
              type: 'dispatcher.run-started',
              payload: {
                run,
                pid: 999,
                effectiveConfig: {
                  kind: artifacts[0]!.kind,
                  rev: artifacts[0]!.revision,
                },
                roleWarnings: [],
              },
            }),
          )
          .then(() => ({ outcome: 'normal', exitCode: 0 }) as const)
        return { completed, async stop() {} }
      },
    })
    await frontend.run()
    return { counts, rendered }
  }

  const baseline = await runOnce(1)
  const more = await runOnce(4)

  expect(baseline.rendered).toBe(true)
  expect(more.rendered).toBe(true)

  // Repository-scoped store traffic is identical regardless of finished-build
  // count. The dashboard row cache may still read row-rendering histories on
  // its first refresh, which this repository-scoped check deliberately excludes.
  const sampleMethods = ['getRepo', 'getRepoEvents', 'getRepoBuildDigests'] as const
  for (const method of sampleMethods) {
    expect(more.counts.get(method) ?? 0).toBe(baseline.counts.get(method) ?? 0)
  }
})

// --- AUT-534: the interactive surfaces' initial replays become bounded reads ---

interface ProbeCall {
  method: 'getRepoEvents' | 'getRepoStateEvents' | 'getRepositoryTail' | 'repositoryReadFacts'
  sinceSeq?: number
  order: number
  failed: boolean
}

/** A counting proxy over a real `MemoryBuildStore`: records every repository
 * journal read (canonical seed or delta) in issue order and can fail the
 * pre-launch canonical seed read. `getRepoStateEvents` is recorded so tests can
 * pin that startup never falls back to it. `markLaunch` stamps the shared order
 * counter when `launchChild` is invoked, so every recorded call is attributable
 * to the pre- or post-launch window. */
function frontendProbe(
  backing: MemoryBuildStore,
  opts: {
    failBounded?: boolean
    failPreLaunchFullRead?: boolean
  } = {},
) {
  let counter = 0
  let launchOrder: number | undefined
  let launched = false
  const calls: ProbeCall[] = []
  const store = new Proxy(backing, {
    get(target, property) {
      if (property === 'getRepoStateEvents') {
        return async (requestedRepo: string) => {
          calls.push({ method: 'getRepoStateEvents', order: counter++, failed: false })
          return target.getRepoStateEvents(requestedRepo)
        }
      }
      if (property === 'getReducerValue') {
        return async (...args: Parameters<BuildStore['getReducerValue']>) => {
          if (args[1].reducer !== 'repositoryReadFacts') return target.getReducerValue(...args)
          const order = counter++
          try {
            // The failure is confined to the pre-launch window: the warm-up
            // seed attempt is what must fail; later canonical reads
            // (post-launch) stay served.
            if (opts.failBounded === true && !launched) throw new Error('bounded read unavailable')
            const result = await target.getReducerValue(...args)
            calls.push({ method: 'repositoryReadFacts', order, failed: false })
            return result
          } catch (error) {
            calls.push({ method: 'repositoryReadFacts', order, failed: true })
            throw error
          }
        }
      }
      if (property === 'getRepoEvents' || property === 'getRepositoryTail') {
        return async (requestedRepo: string, sinceSeq = 0) => {
          const order = counter++
          if (opts.failPreLaunchFullRead === true && !launched) {
            calls.push({ method: property, sinceSeq, order, failed: true })
            throw new Error('pre-launch journal read unavailable')
          }
          try {
            const result = await target[property](requestedRepo, sinceSeq)
            calls.push({ method: property, sinceSeq, order, failed: false })
            return result
          } catch (error) {
            calls.push({ method: property, sinceSeq, order, failed: true })
            throw error
          }
        }
      }
      const value = Reflect.get(target, property, target) as unknown
      return typeof value === 'function' ? value.bind(target) : value
    },
  }) as BuildStore
  return {
    store,
    calls,
    markLaunch: () => {
      launched = true
      launchOrder = counter++
    },
    get launchOrder() {
      return launchOrder
    },
  }
}

/** An aged journal: two completed dispatcher invocations interleaved with the
 * durable facts the dashboard folds. The bounded subset drops the first
 * invocation's run-scoped facts entirely; equivalence must not depend on
 * them, because `reduceDispatchStatus(…, this.runId)` skips every event whose
 * run is not the frontend's own (not yet launched) run, and the dashboard
 * filter keeps only durable types. */
async function seedAgedJournal(store: MemoryBuildStore, repo: string): Promise<number> {
  await store.ensureRepo(repo)
  const tick = (run: string) => ({
    actor: DISPATCHER,
    type: 'dispatcher.tick-completed',
    payload: {
      run,
      queued: 0,
      counters: tickCounters,
      janitorDiagnostics: [] as string[],
      ticketDiagnostics: [] as string[],
      creationDiagnostics: [] as string[],
      dependencyDiagnostics: [] as string[],
    },
  })
  for (const write of [
    {
      actor: DISPATCHER,
      type: 'dispatcher.run-started',
      payload: {
        run: 'old-1',
        pid: 1,
        effectiveConfig: { kind: 'effective-config', rev: 0 },
        roleWarnings: [],
      },
    },
    tick('old-1'),
    {
      actor: DISPATCHER,
      type: 'dispatcher.run-stopped',
      payload: { run: 'old-1', outcome: 'normal' },
    },
    {
      actor: humanActor('operator'),
      type: 'dispatcher.intake-set',
      payload: { enabled: false },
    },
    { actor: humanActor('operator'), type: 'harvest.pause-requested', payload: {} },
    {
      actor: DISPATCHER,
      type: 'dispatcher.run-started',
      payload: {
        run: 'old-2',
        pid: 2,
        effectiveConfig: { kind: 'effective-config', rev: 0 },
        roleWarnings: [],
      },
    },
    tick('old-2'),
    {
      actor: DISPATCHER,
      type: 'dispatcher.run-stopped',
      payload: { run: 'old-2', outcome: 'normal' },
    },
    {
      actor: humanActor('operator'),
      type: 'dispatcher.pause-set',
      payload: { enabled: true },
    },
    {
      actor: KERNEL,
      type: 'harvest.started',
      payload: {
        run: 'old-h',
        observations: [{ build: 'b1', seq: 1 }],
        scan: { kind: 'harvest-scan', rev: 0 },
      },
    },
  ] as RepositoryEventWrite[]) {
    await store.appendRepo(repo, write)
  }
  return 10
}

/** Run the interactive frontend against an aged journal until the first frame
 * paints, then stop the child cleanly. The child appends its own
 * `run-started` (with a durable effective-config artifact) and a
 * `tick-completed`, plus any caller-supplied extra facts after those. */
async function runBoundedSeed(input: {
  repo: string
  backing: MemoryBuildStore
  probe: ReturnType<typeof frontendProbe>
  afterChildFacts?: (backing: MemoryBuildStore, repo: string, run: string) => Promise<unknown>
}): Promise<string[]> {
  const childDone = deferred<DispatchChildResult>()
  const frames: string[] = []
  const frontend = new DispatchFrontend({
    repo: input.repo,
    storeRef: 'memory',
    store: input.probe.store,
    env: {},
    terminal: {
      write: () => {},
      modes: createTerminalModeController(
        () => {},
        () => {},
      ),
      columns: 100,
      rows: 24,
      interactive: true,
    },
    input: { start: () => () => {} },
    once: false,
    resolveDashboardRenderer: () => (model) => {
      frames.push(JSON.stringify(model))
      return ['frame']
    },
    launchChild: ({ run }) => {
      input.probe.markLaunch()
      const startup = input.backing
        .appendRepoWithArtifacts(
          input.repo,
          [
            {
              kind: 'dispatcher-effective-config',
              content: JSON.stringify({
                capacity: 4,
                roles: { default: { runtime: 'claude' } },
                policy: { harvestThreshold: 9 },
                tickets: { source: 'file', readyState: 'ready' },
              }),
            },
          ],
          (artifacts) => ({
            actor: DISPATCHER,
            type: 'dispatcher.run-started',
            payload: {
              run,
              pid: 999,
              effectiveConfig: { kind: artifacts[0]!.kind, rev: artifacts[0]!.revision },
              roleWarnings: ['durable role warning'],
            },
          }),
        )
        .then(() => input.backing.appendRepo(input.repo, ticketScanCompleted(3)))
        .then(() =>
          input.backing.appendRepo(input.repo, {
            actor: DISPATCHER,
            type: 'dispatcher.tick-completed',
            payload: {
              run,
              queued: 3,
              counters: tickCounters,
              janitorDiagnostics: [],
              ticketDiagnostics: [],
              creationDiagnostics: [],
              dependencyDiagnostics: [],
            },
          }),
        )
        .then(() => input.afterChildFacts?.(input.backing, input.repo, run))
      return { completed: startup.then(() => childDone.promise), async stop() {} }
    },
  })
  const running = frontend.run()
  // The first paint can precede the child's tick fact (queued 0); wait for
  // the complete frame the run's facts produce — nothing changes afterwards.
  await waitFor(
    () => frames.some((frame) => (JSON.parse(frame) as DashboardModel).queued === 3),
    'first complete dashboard frame',
  )
  childDone.resolve({ outcome: 'normal', exitCode: 0 })
  await running
  return frames
}

test('the interactive frontend seeds its initial fold from canonical facts before launch (AUT-534)', async () => {
  const repo = '/bounded-seed-repo'
  const backing = new MemoryBuildStore({ clock: steppingClock() })
  const journalEnd = await seedAgedJournal(backing, repo)
  const probe = frontendProbe(backing)
  const frames = await runBoundedSeed({ repo, backing, probe })

  // The canonical seed completes before launch; other initialization reads
  // capture the high-water boundary and fetch its contiguous tail. Startup
  // never downloads the current run's tail through getRepoStateEvents.
  expect(probe.launchOrder).toBeDefined()
  const preLaunch = probe.calls.filter((call) => call.order < probe.launchOrder!)
  expect(probe.calls.filter((call) => call.method === 'getRepoStateEvents')).toEqual([])
  expect(preLaunch[0]).toEqual({
    method: 'repositoryReadFacts',
    order: preLaunch[0]!.order,
    failed: false,
  })

  // Warm reads use the consumed cursor; nothing adds an independent
  // repository history scan.
  const post = probe.calls.filter((call) => call.order > probe.launchOrder!)
  expect(post.length).toBeGreaterThan(0)
  expect(post.every((call) => call.method !== 'getRepoEvents' || (call.sinceSeq ?? 0) > 0)).toBe(
    true,
  )
  expect(post.some((call) => call.method === 'getRepoEvents' && call.sinceSeq === journalEnd)).toBe(
    true,
  )

  // The first complete frame folds the child's run facts through the delta
  // path: the aged journal's facts stayed silently baselined, and the frame
  // is complete.
  const model = JSON.parse(
    frames.find((frame) => (JSON.parse(frame) as DashboardModel).queued === 3)!,
  ) as DashboardModel
  expect(model.queued).toBe(3)
  expect(model.warningLines).toEqual(['durable role warning'])
  expect(model).not.toHaveProperty('observations')
})

test('post-launch recovery survives a competitor anchor', async () => {
  const repo = '/post-launch-seed-repo'
  const backing = new MemoryBuildStore({ clock: steppingClock() })
  await seedAgedJournal(backing, repo)
  // Warm-up fails after capturing high water. The competitor's run-started
  // lands AFTER the child's facts: it is the journal's latest anchor, so a
  // bounded subset taken now would drop the child's run-started and the
  // frame would never render.
  const probe = frontendProbe(backing, {
    failBounded: true,
    failPreLaunchFullRead: true,
  })
  const frames = await runBoundedSeed({
    repo,
    backing,
    probe,
    afterChildFacts: async (store, repoArg) => {
      await store.appendRepo(repoArg, {
        actor: DISPATCHER,
        type: 'dispatcher.run-started',
        payload: {
          run: 'competitor',
          pid: 7,
          effectiveConfig: { kind: 'effective-config', rev: 0 },
          roleWarnings: [],
        },
      })
    },
  })

  // Prelaunch attempts the canonical seed only.
  expect(probe.launchOrder).toBeDefined()
  const preLaunch = probe.calls.filter((call) => call.order < probe.launchOrder!)
  expect(preLaunch.map((call) => [call.method, call.sinceSeq ?? null, call.failed])).toEqual([
    ['repositoryReadFacts', null, true],
  ])

  // Recovery folds every event newer than the prelaunch boundary, even
  // though the canonical latest run is now the competitor's.
  const post = probe.calls.filter((call) => call.order > probe.launchOrder!)
  expect(post.some((call) => call.method === 'getRepositoryTail' && call.sinceSeq === 10)).toBe(
    true,
  )
  expect(post.some((call) => call.method === 'getRepoEvents' && call.sinceSeq === 0)).toBe(false)
  const model = JSON.parse(
    frames.find((frame) => (JSON.parse(frame) as DashboardModel).queued === 3)!,
  ) as DashboardModel
  expect(model.queued).toBe(3)
  expect(model.warningLines).toEqual(['durable role warning'])
})

test('once mode warms before launch and folds only the final delta', async () => {
  const repo = '/once-exclusion-repo'
  const backing = new MemoryBuildStore({ clock: steppingClock() })
  await seedAgedJournal(backing, repo)
  const probe = frontendProbe(backing)
  const frames: string[] = []
  const frontend = new DispatchFrontend({
    repo,
    storeRef: 'memory',
    store: probe.store,
    env: {},
    terminal: {
      write: () => {},
      modes: createTerminalModeController(
        () => {},
        () => {},
      ),
      columns: 100,
      rows: 24,
      interactive: true,
    },
    input: { start: () => () => {} },
    once: true,
    resolveDashboardRenderer: () => (model) => {
      frames.push(JSON.stringify(model))
      return ['frame']
    },
    launchChild: ({ run }) => {
      probe.markLaunch()
      const completed = backing
        .appendRepoWithArtifacts(
          repo,
          [
            {
              kind: 'dispatcher-effective-config',
              content: JSON.stringify({
                capacity: 4,
                roles: { default: { runtime: 'claude' } },
                policy: { harvestThreshold: 9 },
                tickets: { source: 'file', readyState: 'ready' },
              }),
            },
          ],
          (artifacts) => ({
            actor: DISPATCHER,
            type: 'dispatcher.run-started',
            payload: {
              run,
              pid: 999,
              effectiveConfig: { kind: artifacts[0]!.kind, rev: artifacts[0]!.revision },
              roleWarnings: ['durable role warning'],
            },
          }),
        )
        .then(() => backing.appendRepo(repo, ticketScanCompleted(3)))
        .then(() =>
          backing.appendRepo(repo, {
            actor: DISPATCHER,
            type: 'dispatcher.tick-completed',
            payload: {
              run,
              queued: 3,
              counters: tickCounters,
              janitorDiagnostics: [],
              ticketDiagnostics: [],
              creationDiagnostics: [],
              dependencyDiagnostics: [],
            },
          }),
        )
        .then(() => ({ outcome: 'normal', exitCode: 0 }) as const)
      return { completed, async stop() {} }
    },
  })
  await frontend.run()

  // Once mode also seeds before launch, then renders the child's delta
  // during final presentation.
  expect(probe.calls[0]).toEqual({
    method: 'repositoryReadFacts',
    order: probe.calls[0]!.order,
    failed: false,
  })
  expect(probe.calls.some((call) => call.method === 'getRepoStateEvents')).toBe(false)
  expect(frames).toHaveLength(1)
  const model = JSON.parse(frames[0]!) as DashboardModel
  expect(model.queued).toBe(3)
  expect(model.warningLines).toEqual(['durable role warning'])
})

test('the canonical seed renders the same first frame as a full-journal checkpoint (AUT-534 equivalence)', async () => {
  const { dispatchFrontendReducer } = await import('./dispatch-repository-feed')
  const { persistReducerSnapshot } = await import('../store/snapshots')
  const run = async (opts: { checkpoint: false | 'current' | 'legacy' }): Promise<string> => {
    const repo = '/equivalence-repo'
    const backing = new MemoryBuildStore({ clock: steppingClock() })
    await seedAgedJournal(backing, repo)
    // A migration written before startup: the capacity identity reads it from
    // canonical facts whether or not the frontend's checkpoint retained it.
    await backing.appendRepo(repo, {
      actor: humanActor('operator'),
      type: 'tickets.migration-recorded',
      payload: { identity: 'move', from: 'linear', to: 'file', mapping: { 'AUT-1': 'AUT-1' } },
    })
    if (opts.checkpoint) {
      const full = await backing.getRepoEvents(repo)
      const identities = dispatchFrontendReducer.reduce(full)
      // A pre-upgrade version-4 cache also retained every dashboard-class fact.
      const dashboard = full.filter(
        (e) =>
          e.type.startsWith('harvest.') ||
          e.type === 'tickets.migration-recorded' ||
          e.type === 'dispatcher.intake-set' ||
          e.type === 'dispatcher.pause-set' ||
          e.type === 'dispatcher.auto-merge-default-set',
      )
      await persistReducerSnapshot(
        backing,
        { kind: 'repo', repo },
        'dispatchFrontend',
        opts.checkpoint === 'current'
          ? {
              version: dispatchFrontendReducer.version,
              cursor: full.at(-1)!.seq,
              state: { identities },
            }
          : {
              version: 4,
              cursor: full.at(-1)!.seq,
              state: {
                retained: [...dashboard, ...identities].sort((a, b) => a.seq - b.seq),
                incompleteIdentities: true,
              },
            },
      )
    }
    const probe = frontendProbe(backing)
    const frames = await runBoundedSeed({ repo, backing, probe })
    expect(probe.calls.some((call) => call.method === 'getRepoStateEvents')).toBe(false)
    return frames.find((frame) => (JSON.parse(frame) as DashboardModel).queued === 3)!
  }
  // Same journal, same child facts, same clock: the only difference is
  // whether startup restores a checkpoint folded from the whole journal (current
  // or legacy version 4) or seeds from the canonical repository value with no
  // checkpoint at all.
  const canonical = await run({ checkpoint: false })
  expect(await run({ checkpoint: 'current' })).toEqual(canonical)
  expect(await run({ checkpoint: 'legacy' })).toEqual(canonical)
})

test('frontend standby refreshes ownership independently of yield notices and reuses seed/delta identities', async () => {
  const { manualClock } = await import('../testing/fixed')
  const clock = manualClock()
  const repo = '/standby-frontend'
  const backing = new MemoryBuildStore({ clock })
  await backing.ensureRepo(repo)
  const start = (run: string, pid: number) =>
    backing.appendRepo(repo, {
      actor: DISPATCHER,
      type: 'dispatcher.run-started',
      payload: {
        run,
        pid,
        host: `host-${run}`,
        roleWarnings: [],
        effectiveConfig: { kind: 'unused', rev: 0 },
      },
    })
  await start('owner', 123)
  await backing.claimRepoLease(repo, 'owner', 60000)
  await backing.heartbeatRepo(repo, 'owner')
  let recordFails = false
  let fullReads = 0
  const store = new Proxy(backing, {
    get(target, key) {
      if (key === 'getRepo')
        return (repo: string) =>
          recordFails ? Promise.reject(new Error('unavailable')) : target.getRepo(repo)
      if (key === 'getRepoEvents')
        return (repo: string, cursor = 0) => {
          if (cursor === 0) fullReads++
          return target.getRepoEvents(repo, cursor)
        }
      const value = Reflect.get(target, key, target)
      return typeof value === 'function' ? value.bind(target) : value
    },
  }) as BuildStore
  const done = deferred<DispatchChildResult>()
  const ready = deferred<void>()
  const frames: DashboardModel[] = []
  let ownRun = ''
  let terminalOutput = ''
  const frontend = new DispatchFrontend({
    repo,
    storeRef: 'memory',
    store,
    clock,
    env: {},
    once: false,
    terminal: {
      interactive: true,
      columns: 180,
      rows: 30,
      write: (text) => {
        terminalOutput += text
      },
      modes: createTerminalModeController(
        () => {},
        () => {},
      ),
    },
    input: { start: () => () => {} },
    resolveDashboardRenderer: () => (model) => {
      frames.push(model)
      if (model.standby) ready.resolve()
      return ['frame']
    },
    launchChild: ({ run }) => {
      ownRun = run
      const startup = backing
        .appendRepoWithArtifacts(
          repo,
          [
            {
              kind: 'dispatcher-effective-config',
              content: JSON.stringify({
                capacity: 4,
                roles: { default: { runtime: 'claude' } },
                tickets: { source: 'file', readyState: 'ready' },
              }),
            },
          ],
          (artifacts) => ({
            actor: DISPATCHER,
            type: 'dispatcher.run-started',
            payload: {
              run,
              pid: 999,
              effectiveConfig: { kind: artifacts[0]!.kind, rev: artifacts[0]!.revision },
              roleWarnings: ['startup warning'],
            },
          }),
        )
        .then(() =>
          backing.appendRepo(repo, {
            actor: DISPATCHER,
            type: 'dispatcher.tick-yielded',
            payload: { run, holder: 'owner' },
          }),
        )
      return { completed: startup.then(() => done.promise), async stop() {} }
    },
  })
  // Drive ordinary projection cycles directly after the actual supervised-child
  // startup, avoiding wall-clock waits for the frontend's two-second poll timer.
  const poll = async () => {
    const presentation = frontend as unknown as {
      refresh: { join(): Promise<void> }
      renderOnce(): Promise<void>
    }
    await presentation.refresh.join()
    await presentation.renderOnce()
  }
  const running = frontend.run()
  try {
    await ready.promise
    expect(frames.at(-1)!.standby).toContain('owner; pid 123; host host-owner;')
    const baseline = fullReads
    for (let i = 1; i <= 3; i++) {
      clock.advance(500)
      await poll()
      expect(frames.at(-1)!.standby).toContain(`heartbeat ${i * 500}ms ago`)
    }
    expect(fullReads).toBe(baseline)
    await backing.appendRepo(repo, {
      actor: humanActor('operator'),
      type: 'dispatcher.operator-reported',
      payload: { run: ownRun, level: 'warning', message: 'transient warning' },
    })
    await backing.appendRepo(repo, {
      actor: DISPATCHER,
      type: 'dispatcher.upgrade-available',
      payload: { run: ownRun, version: '9.1.0' },
    })
    await poll()
    expect(frames.at(-1)!.warningLines).toEqual(['startup warning', 'transient warning'])
    expect(frames.at(-1)!.availableUpgrade).toBe('9.1.0')
    expect(frames.at(-1)!.standby).toContain('owner;')
    // A peer switch needs no additional yield event; its delta start avoids correlation.
    await backing.releaseRepoLease(repo, 'owner')
    await start('peer', 456)
    await backing.claimRepoLease(repo, 'peer', 60000)
    await poll()
    expect(frames.at(-1)!.standby).toContain('peer; pid 456; host host-peer;')
    expect(fullReads).toBe(baseline)
    recordFails = true
    await backing.appendRepo(repo, {
      actor: DISPATCHER,
      type: 'dispatcher.tick-started',
      payload: { run: 'unrelated' },
    })
    await poll()
    expect(frames.at(-1)!.standby).toBe('owner') // durable fallback, never peer metadata
    await backing.appendRepo(repo, {
      actor: DISPATCHER,
      type: 'dispatcher.tick-started',
      payload: { run: ownRun },
    })
    await poll()
    expect(frames.at(-1)).not.toHaveProperty('standby')
    recordFails = false
    await backing.releaseRepoLease(repo, 'peer')
    await backing.claimRepoLease(repo, ownRun, 60000)
    await poll()
    expect(frames.at(-1)).not.toHaveProperty('standby')
    expect(terminalOutput).not.toContain('tick yielded:')
  } finally {
    done.resolve({ outcome: 'normal', exitCode: 0 })
    await running
  }
})

for (const mode of [
  'unfocused-local',
  'unfocused-local-live',
  'unfocused-network',
  'unfocused-network-live',
  'idle',
  'live',
] as const) {
  test(`frontend full store boundary: ${mode} minute, key wakeup, kernel independence`, async () => {
    const { FakeRefreshScheduler } = await import('../testing/refresh-scheduler')
    const time = new FakeRefreshScheduler()
    const repo = `/focus-${mode}`
    const backing = new MemoryBuildStore()
    await backing.ensureRepo(repo)
    const calls: Record<string, number> = {}
    const store = new Proxy(backing, {
      get(target, key) {
        const value = Reflect.get(target, key, target)
        if (key === 'networkReads') return mode.startsWith('unfocused-network')
        if (typeof value !== 'function') return value
        return (...args: unknown[]) => {
          if (/^(get|list|read)/u.test(String(key)))
            calls[String(key)] = (calls[String(key)] ?? 0) + 1
          return Reflect.apply(value, target, args)
        }
      },
    }) as BuildStore
    const addBuild = async () => {
      const slug = 'new-build'
      const ticket = { source: 'fake', id: 'FOCUS', title: 'Focus' }
      await backing.createBuild({ slug, repo, ticket, branch: `ab/${slug}` })
      await backing.append(slug, {
        actor: DISPATCHER,
        type: 'build.created',
        payload: { repo, ticket, baseBranch: 'main' },
      })
    }
    if (mode.endsWith('live')) await addBuild()
    let hooks: import('./terminal').TerminalInputHooks | undefined
    let key: ((event: TerminalInputEvent) => void) | undefined
    const done = deferred<DispatchChildResult>()
    const started = deferred<void>()
    const frames: DashboardModel[] = []
    let output = ''
    const write = (chunk: string) => {
      output += chunk
    }
    const frontend = new DispatchFrontend({
      repo,
      storeRef: 'memory',
      store,
      env: {},
      once: false,
      refreshScheduler: time,
      clock: () => new Date(time.now()),
      terminal: {
        interactive: true,
        columns: 100,
        rows: 24,
        write,
        modes: createTerminalModeController(write),
      },
      input: {
        start(handler, inputHooks) {
          key = handler
          hooks = inputHooks
          return () => {
            key = undefined
          }
        },
      },
      resolveDashboardRenderer: () => (model) => {
        frames.push(model)
        return ['frame']
      },
      launchChild: ({ run }) => {
        const startup = backing
          .appendRepoWithArtifacts(
            repo,
            [
              {
                kind: 'dispatcher-effective-config',
                content: JSON.stringify({
                  roles: { default: { runtime: 'claude' } },
                  tickets: { source: 'file', readyState: 'ready' },
                }),
              },
            ],
            (artifacts) => ({
              actor: DISPATCHER,
              type: 'dispatcher.run-started',
              payload: {
                run,
                pid: 999,
                roleWarnings: [],
                effectiveConfig: { kind: artifacts[0]!.kind, rev: artifacts[0]!.revision },
              },
            }),
          )
          .then(() => {
            started.resolve()
          })
        return { completed: startup.then(() => done.promise), async stop() {} }
      },
    })
    const running = frontend.run()
    try {
      await started.promise
      await time.settle()
      await time.advance(501)
      expect(frames.length).toBeGreaterThan(0)
      if (mode.startsWith('unfocused')) hooks!.onFocus!(false)
      for (const name of Object.keys(calls)) calls[name] = 0
      if (mode.startsWith('unfocused-network')) {
        // The cadence transition may bring the ten-second enrichment deadline
        // forward. Warm that read before measuring an ordinary unchanged poll.
        if (mode.endsWith('live')) {
          await time.advance(5000)
          for (const name of Object.keys(calls)) calls[name] = 0
        }
        await time.advance(5000)
        expect(calls.getRepoChangePosition).toBe(1)
        expect(Object.values(calls).reduce((sum, count) => sum + count, 0)).toBe(1)
        for (const name of Object.keys(calls)) calls[name] = 0
      }
      await time.advance(60_000)
      const expected = mode.endsWith('live') && !mode.startsWith('unfocused-network') ? 120 : 12
      const full = 6
      expect(calls.getRepoChangePosition ?? 0).toBe(expected)
      expect(calls.listBuilds ?? 0).toBe(0)
      // Full refreshes advance by the changed-builds feed; nothing lists builds.
      expect(calls.listBuildsForRepo ?? 0).toBe(0)
      expect(calls.listBuildsChangedSince ?? 0).toBe(full)
      // The frontend no longer samples observation pressure, so a full
      // refresh reads no repository digest batch.
      expect(calls.getRepoBuildDigests ?? 0).toBe(0)
      expect(calls.getRepoEvents ?? 0).toBe(full)
      expect(calls.getRepo ?? 0).toBe(full)
      expect(calls.getArtifact ?? 0).toBe(mode.endsWith('live') ? full : 0)
      expect(calls.readStream ?? 0).toBe(0)
      if (mode === 'idle') {
        await addBuild()
        await time.advance(5001)
        expect(frames.at(-1)!.builds.map((build) => build.slug)).toContain('new-build')
        await backing.append('new-build', {
          actor: DISPATCHER,
          type: 'build.completed',
          payload: { outcome: 'merged' },
        })
        await time.advance(501)
        expect(frames.at(-1)!.builds).toEqual([])
        const afterCompletion = calls.listBuilds
        await time.advance(4500)
        expect(calls.listBuilds).toBe(afterCompletion)
      }
      if (mode.startsWith('unfocused')) {
        if (!mode.endsWith('live')) await addBuild()
        await time.advance(5001)
        expect(frames.at(-1)!.builds.map((build) => build.slug)).toContain('new-build')
        key!({ type: 'text', text: '?' })
        await time.settle()
        const beforePoll = calls.getRepoChangePosition!
        await time.advance(mode.startsWith('unfocused-network') ? 4999 : 499)
        expect(calls.getRepoChangePosition).toBe(beforePoll)
        await time.advance(2)
        expect(calls.getRepoChangePosition).toBe(beforePoll + 1)
      }
      hooks!.onFocus!(false)
      const beforeQuit = { ...calls }
      done.resolve({ outcome: 'normal', exitCode: 0 })
      await running
      expect(calls).toEqual(beforeQuit)
      expect(output).toContain('\x1b[?1004h')
      expect(output).toContain('\x1b[?1004l')
    } finally {
      done.resolve({ outcome: 'normal', exitCode: 0 })
      await running
    }
  })
}

for (const network of [false, true]) {
  test(`focus loss keeps session feeds live (network=${network})`, async () => {
    const { FakeRefreshScheduler } = await import('../testing/refresh-scheduler')
    const time = new FakeRefreshScheduler()
    let reads = 0
    const h = await seedSessionViewHarness({
      refreshScheduler: time,
      wrapStore: (backing) =>
        new Proxy(backing, {
          get(target, key) {
            if (key === 'networkReads') return network
            const value = Reflect.get(target, key, target)
            if (typeof value !== 'function') return value
            return (...args: unknown[]) => {
              if (/^(get|list|read)/u.test(String(key))) reads++
              return Reflect.apply(value, target, args)
            }
          },
        }),
    })
    try {
      await time.advance(501)
      // The cold start's first rollup reduction outlasts one settle window.
      await time.settle()
      h.press({ type: 'down' })
      h.press({ type: 'enter' })
      await time.settle()
      h.press({ type: 'enter' })
      await time.settle()
      expect(h.frame()).toContain('Prompt: watch the limiter')
      h.focus(false)
      reads = 0
      await h.store.appendStreamParts(h.streamId, [textDeltaPart('t1', ' updated while away')])
      await time.advance(network ? 5001 : 501)
      expect(reads).toBeGreaterThan(0)
      expect(h.frame()).toContain('updated while away')
      h.focus(true)
      await time.settle()
      expect(h.frame()).toContain('updated while away')
      expect(reads).toBeGreaterThan(0)
    } finally {
      await h.finish()
    }
  })
}

test('gated and always-read frontend frames agree after repository and build mutations', async () => {
  const { manualClock } = await import('../testing/fixed')
  const exercise = async (always: boolean) => {
    const repo = '/frame-parity'
    const clock = manualClock()
    const backing = new MemoryBuildStore({ clock })
    await backing.ensureRepo(repo)
    const calls: string[] = []
    let probe = 0
    const store = new Proxy(backing, {
      get(target, key) {
        if (key === 'listBuilds')
          return () => {
            throw new Error('global discovery forbidden')
          }
        const value = Reflect.get(target, key, target)
        if (typeof value !== 'function') return value
        return (...args: unknown[]) => {
          if (/^(get|list)/u.test(String(key))) calls.push(String(key))
          if (always && key === 'getRepoChangePosition') return Promise.resolve(String(++probe))
          return Reflect.apply(value, target, args)
        }
      },
    }) as BuildStore
    const done = deferred<DispatchChildResult>()
    const started = deferred<void>()
    const frames: string[][] = []
    const frontend = new DispatchFrontend({
      repo,
      storeRef: 'memory',
      store,
      clock,
      env: {},
      once: false,
      terminal: {
        interactive: true,
        columns: 120,
        rows: 30,
        write() {},
        modes: createTerminalModeController(() => {}),
      },
      input: { start: () => () => {} },
      resolveDashboardRenderer: () => (model, options) => {
        const frame = renderDashboard(model, options)
        frames.push(frame)
        return frame
      },
      launchChild: ({ run }) => {
        const startup = backing
          .appendRepoWithArtifacts(
            repo,
            [
              {
                kind: 'config',
                content: JSON.stringify({
                  roles: { default: { runtime: 'claude' } },
                  tickets: { source: 'file', readyState: 'ready' },
                }),
              },
            ],
            (artifacts) => ({
              actor: DISPATCHER,
              type: 'dispatcher.run-started',
              payload: {
                run,
                pid: 1,
                roleWarnings: [],
                effectiveConfig: { kind: 'config', rev: artifacts[0]!.revision },
              },
            }),
          )
          .then(() => started.resolve())
        return { completed: startup.then(() => done.promise), async stop() {} }
      },
    })
    const running = frontend.run()
    const control = frontend as unknown as {
      refresh: { join(): Promise<void> }
      renderOnce(): Promise<void>
    }
    const outputs: string[][] = []
    const poll = async () => {
      await control.refresh.join()
      await control.renderOnce()
      outputs.push(frames.at(-1)!)
    }
    try {
      await started.promise
      await waitFor(() => frames.length > 0, 'parity hydration')
      await control.refresh.join()
      calls.length = 0
      await poll()
      if (!always) expect(calls).toEqual(['getRepoChangePosition'])
      const ticket = { source: 'fake', id: 'PARITY' }
      await backing.createBuild({
        slug: 'parity',
        repo,
        ticket,
        created: {
          actor: DISPATCHER,
          type: 'build.created',
          payload: { repo, ticket, baseBranch: 'main' },
        },
      })
      await poll()
      await backing.append('parity', {
        actor: KERNEL,
        type: 'runner.attached',
        payload: { instance: 'runner', host: 'host' },
      })
      await poll()
      await backing.appendRepo(repo, {
        actor: humanActor('op'),
        type: 'dispatcher.intake-set',
        payload: { enabled: false },
      })
      await poll()
      await backing.claimRepoLease(repo, 'peer', 1000)
      await poll()
      // Passive expiry leaves the position stable, yet the safety read refreshes facts.
      clock.advance(10_000)
      await poll()
      await backing.releaseRepoLease(repo, 'peer')
      await poll()
      return outputs
    } finally {
      done.resolve({ outcome: 'normal', exitCode: 0 })
      await running
    }
  }
  expect(await exercise(false)).toEqual(await exercise(true))
})

test('position changes enrich only affected rows while safety reads still refresh standalone metadata', async () => {
  const { manualClock } = await import('../testing/fixed')
  const { FakeRefreshScheduler } = await import('../testing/refresh-scheduler')
  const clock = manualClock()
  const artifacts: string[] = []
  const streams: string[] = []
  const h = await seedSessionViewHarness({
    clock,
    refreshScheduler: new FakeRefreshScheduler(),
    wrapStore: (store) =>
      new Proxy(store, {
        get(target, key) {
          if (key === 'getArtifact')
            return (slug: string, kind: string) => {
              artifacts.push(slug)
              return target.getArtifact(slug, kind)
            }
          if (key === 'listStreams')
            return (scope: Parameters<BuildStore['listStreams']>[0]) => {
              if (scope.kind === 'build') streams.push(scope.build)
              return target.listStreams(scope)
            }
          const value = Reflect.get(target, key, target)
          return typeof value === 'function' ? value.bind(target) : value
        },
      }),
  })
  const control = h.frontend as unknown as {
    refresh: { join(): Promise<void> }
    renderOnce(): Promise<void>
    model: DashboardModel
  }
  const poll = async () => {
    await control.refresh.join()
    await control.renderOnce()
  }
  try {
    await waitFor(() => h.output().includes('watched'), 'metadata hydration')
    const repo = '/session-view-repo'
    const ticket = { source: 'fake', id: 'OTHER' }
    await h.store.createBuild({
      slug: 'other',
      repo,
      ticket,
      created: {
        actor: DISPATCHER,
        type: 'build.created',
        payload: { repo, ticket, baseBranch: 'main' },
      },
    })
    await poll()
    artifacts.length = streams.length = 0
    clock.advance(1000)
    await h.store.append(h.slug, {
      actor: KERNEL,
      type: 'runner.attached',
      payload: { instance: 'runner', host: 'host' },
    })
    await poll()
    expect(artifacts).toEqual([h.slug])
    expect(streams).toEqual([h.slug])
    const position = await h.store.getRepoChangePosition(repo)
    await h.store.putArtifact('other', {
      kind: 'build-runner-effective-config',
      content: '{}',
      metadata: { revision: 17 },
    })
    expect(await h.store.getRepoChangePosition(repo)).toBe(position)
    artifacts.length = streams.length = 0
    clock.advance(8000)
    await poll()
    expect(artifacts).toEqual([])
    clock.advance(1000)
    await poll()
    expect(artifacts.sort()).toEqual(['other', h.slug].sort())
    expect(streams.sort()).toEqual(['other', h.slug].sort())
    expect(control.model.builds.find((build) => build.slug === 'other')?.effectiveConfigRev).toBe(
      17,
    )
  } finally {
    await h.finish()
  }
})

test('a frame superseded by confirmAbort is discarded without a durable render warning', async () => {
  const { FakeRefreshScheduler } = await import('../testing/refresh-scheduler')
  const entered = deferred<void>()
  const release = deferred<void>()
  let gate = false
  const h = await seedSessionViewHarness({
    refreshScheduler: new FakeRefreshScheduler(),
    wrapStore: (store) =>
      new Proxy(store, {
        get(target, key) {
          if (key === 'getRepo')
            return async (repo: string) => {
              if (gate) {
                gate = false
                entered.resolve()
                await release.promise
              }
              return target.getRepo(repo)
            }
          const value = Reflect.get(target, key, target)
          return typeof value === 'function' ? value.bind(target) : value
        },
      }),
  })
  const control = h.frontend as unknown as {
    refresh: { join(): Promise<void> }
    renderOnce(): Promise<void>
    confirmAbort(slug: string): Promise<void>
  }
  let action: Promise<void> | undefined
  try {
    await waitFor(() => h.output().includes('watched'), 'race hydration')
    await control.refresh.join()
    await h.store.appendRepo('/session-view-repo', {
      actor: humanActor('op'),
      type: 'dispatcher.intake-set',
      payload: { enabled: false },
    })
    gate = true
    const pending = control.renderOnce()
    await entered.promise
    action = control.confirmAbort(h.slug)
    await waitFor(
      async () =>
        (await h.store.getEvents(h.slug)).some((event) => event.type === 'build.abort-requested'),
      'abort refresh superseding frame',
    )
    release.resolve()
    await pending
    await action
    const events = await h.store.getRepoEvents('/session-view-repo')
    expect(
      events.filter(
        (event) =>
          event.type === 'dispatcher.operator-reported' &&
          event.payload.message.includes('dashboard render failed'),
      ),
    ).toEqual([])
    expect(h.output()).not.toContain('superseded dashboard snapshot')
    // The superseded position was not acknowledged: a following frame succeeds.
    await control.renderOnce()
  } finally {
    release.resolve()
    await action
    await h.finish()
  }
})

test('a failing dashboard poll journals one render warning per failure streak', async () => {
  const { FakeRefreshScheduler } = await import('../testing/refresh-scheduler')
  let failure: string | undefined
  const h = await seedSessionViewHarness({
    refreshScheduler: new FakeRefreshScheduler(),
    wrapStore: (store) =>
      new Proxy(store, {
        get(target, key) {
          if (key === 'getRepoChangePosition')
            return async (repo: string) => {
              if (failure !== undefined) throw new Error(failure)
              return target.getRepoChangePosition(repo)
            }
          const value = Reflect.get(target, key, target)
          return typeof value === 'function' ? value.bind(target) : value
        },
      }),
  })
  const control = h.frontend as unknown as {
    refresh: { join(): Promise<void> }
    renderOnce(): Promise<void>
  }
  const warnings = async () =>
    (await h.store.getRepoEvents('/session-view-repo')).flatMap((event) =>
      event.type === 'dispatcher.operator-reported' &&
      event.payload.message.startsWith('dashboard render failed')
        ? [event.payload.message]
        : [],
    )
  try {
    await waitFor(() => h.output().includes('watched'), 'first dashboard frame')
    await control.refresh.join()
    // Each poll's message differs, as a moving "too old" cursor's would.
    for (let poll = 0; poll < 5; poll++) {
      failure = `cursor ${poll} is too old`
      await control.renderOnce()
    }
    expect(await warnings()).toEqual(['dashboard render failed: cursor 0 is too old'])

    failure = undefined
    await control.renderOnce()
    failure = 'store unavailable'
    await control.renderOnce()
    await control.renderOnce()
    expect(await warnings()).toEqual([
      'dashboard render failed: cursor 0 is too old',
      'dashboard render failed: store unavailable',
    ])
  } finally {
    failure = undefined
    await h.finish()
  }
})

test('handoff release retries a failed durable acknowledgement without reacquiring or repainting the terminal', async () => {
  const store = new MemoryBuildStore()
  const repo = '/handoff-release-retry'
  await store.ensureRepo(repo)
  const completed = deferred<DispatchChildResult>()
  let run = '',
    inputLive = false,
    writes = 0,
    attempts = 0,
    writesAtRelease = 0,
    webClosed = 0
  const append = store.appendRepo.bind(store)
  store.appendRepo = async (repo, event) => {
    if (event.type === 'dispatcher.terminal-released') {
      attempts++
      expect(inputLive).toBe(false)
      // The web port is free before a successor may bind it.
      expect(webClosed).toBeGreaterThan(0)
      if (attempts === 1) {
        writesAtRelease = writes
        throw new Error('temporary store outage')
      }
      expect(writes).toBe(writesAtRelease)
    }
    return append(repo, event)
  }
  const write = () => {
    writes++
  }
  const hub = new WebModelHub({})
  // Every frame the frontend publishes carries the position its read sampled.
  const published: (string | undefined)[] = []
  const frontend = new DispatchFrontend({
    repo,
    store,
    storeRef: '/unused',
    env: {},
    once: false,
    web: {
      dispatch: {
        hub,
        url: 'http://127.0.0.1:1/',
        publishFacts: (_facts, position) => void published.push(position),
        attachStore: () => {},
        close: async () => {
          webClosed++
        },
      },
    },
    terminal: {
      write,
      modes: createTerminalModeController(write, write),
      columns: 100,
      rows: 24,
      interactive: true,
    },
    input: {
      start: () => {
        inputLive = true
        return () => {
          inputLive = false
        }
      },
    },
    launchChild: (input) => {
      run = input.run
      return {
        completed: completed.promise,
        stop: async () => {
          completed.resolve({ outcome: 'normal', exitCode: 0 })
        },
      }
    },
  })
  const running = frontend.run()
  try {
    await waitFor(() => !!run && inputLive, 'frontend input')
    const runtime = {
      version: '1.0.0',
      commit: 'unknown',
      source: { kind: 'package' as const, location: '/old' },
    }
    const handoff = {
      correlation: 'handoff',
      run,
      lineage: 'launcher',
      from: runtime,
      to: { ...runtime, version: '2.0.0' },
      root: '/new',
      cacheId: 'new',
      target: { mode: 'installed' as const, key: 'new', source: '/install' },
    }
    await store.appendRepo(repo, {
      actor: DISPATCHER,
      type: 'dispatcher.target-prepared',
      payload: handoff,
    })
    await store.appendRepo(repo, {
      actor: DISPATCHER,
      type: 'dispatcher.yield-requested',
      payload: { ...handoff, successor: 'new', mode: 'drain', evidence: 'same schema' },
    })
    await store.appendRepo(repo, {
      actor: DISPATCHER,
      type: 'dispatcher.handoff-started',
      payload: { ...handoff, successor: 'new', mode: 'drain', builds: [] },
    })
    await waitFor(
      async () =>
        (await store.getRepoEvents(repo)).some(
          (event) => event.type === 'dispatcher.terminal-released',
        ),
      'retried terminal release',
    )
    expect(attempts).toBe(2)
    expect(published.length).toBeGreaterThan(0)
    for (const position of published) expect(position).toMatch(/^(0|[1-9][0-9]*)$/)
    completed.resolve({ outcome: 'normal', exitCode: 0 })
    await running
    expect(writes).toBe(writesAtRelease)
  } finally {
    completed.resolve({ outcome: 'normal', exitCode: 0 })
    await running
    await store.close()
  }
})

test('interactive frontend restores older handoffs from bounded seed and clears markers on repository-only updates', async () => {
  const { handoffEvents } = await import('../../../../tools/handoff-capture')
  const { persistReducerSnapshot } = await import('../store/snapshots')
  const repo = '/frontend-handoff'
  const store = new MemoryBuildStore()
  await store.ensureRepo(repo)
  for (const slug of ['old-build', 'unaffected']) {
    await store.createBuild({ slug, repo })
    await store.append(slug, {
      actor: DISPATCHER,
      type: 'build.created',
      payload: { repo, ticket: { source: 'fake', id: slug }, baseBranch: 'main' },
    })
    await store.append(slug, {
      actor: KERNEL,
      type: 'runner.attached',
      payload: { instance: `${slug}-execution`, host: 'test' },
    })
  }
  const append = (event: ReturnType<typeof handoffEvents>[number]) =>
    store.appendRepo(repo, {
      actor: event.actor,
      type: event.type,
      payload: event.payload,
    } as RepositoryEventWrite)
  for (const event of handoffEvents('old-build')) await append(event)
  // The previous frontend version consumed the cursor while dropping handoffs.
  await persistReducerSnapshot(store, { kind: 'repo', repo }, 'dispatchFrontend', {
    version: 2,
    cursor: await store.getRepoHighWater(repo),
    state: { retained: [], incompleteIdentities: true },
  })
  const snapshots: DashboardModel[] = []
  const startup = deferred<void>()
  const child = deferred<DispatchChildResult>()
  const frontend = new DispatchFrontend({
    repo,
    storeRef: 'test',
    store,
    env: {},
    once: true,
    input: { start: () => () => {} },
    terminal: {
      columns: 120,
      rows: 30,
      interactive: true,
      write: () => {},
      modes: createTerminalModeController(
        () => {},
        () => {},
      ),
    },
    resolveDashboardRenderer: () => (model, options) => {
      snapshots.push(model)
      return renderDashboard(model, options)
    },
    launchChild: ({ run }) => {
      void store
        .appendRepoWithArtifacts(
          repo,
          [
            {
              kind: 'config',
              content: JSON.stringify({
                capacity: 4,
                roles: { default: { runtime: 'claude' } },
                tickets: { source: 'file', readyState: 'ready' },
              }),
            },
          ],
          (artifacts) => ({
            actor: DISPATCHER,
            type: 'dispatcher.run-started',
            payload: {
              run,
              pid: 1,
              roleWarnings: [],
              effectiveConfig: { kind: artifacts[0]!.kind, rev: artifacts[0]!.revision },
            },
          }),
        )
        .then(() => startup.resolve())
      return { completed: child.promise, stop: async () => {} }
    },
  })
  const running = frontend.run()
  try {
    await startup.promise
    const refresh = () => (frontend as unknown as { renderOnce(): Promise<void> }).renderOnce()
    await refresh()
    const active = snapshots.at(-1)!
    expect(active.handoffs).toHaveLength(1)
    const activeText = stripAnsi(
      renderDashboard(active, { width: 120, height: 30, color: false, now: 0 }).join('\n'),
    )
    expect(activeText).toContain('handoff 1.0.0 aaaaaaaaaaaa to 1.1.0 bbbbbbbbbbbb; mode drain;')
    expect(activeText).toContain('2026-07-15T12:15:00.000Z')
    expect(activeText).toContain('(draining)')
    expect(active.builds.find((row) => row.slug === 'old-build')?.draining).toBe(true)
    expect(active.builds.find((row) => row.slug === 'unaffected')?.draining).toBeUndefined()
    await append(handoffEvents('old-build', 'settled').at(-1)!)
    await refresh()
    const settled = snapshots.at(-1)!
    expect(settled.handoffs).toHaveLength(1)
    expect(settled.builds.every((row) => row.draining === undefined)).toBe(true)
    expect(settled.builds.find((row) => row.slug === 'old-build')?.status).toBe('running')
    await append(handoffEvents('old-build', 'completed').at(-1)!)
    await refresh()
    const complete = snapshots.at(-1)!
    expect(complete.handoffs).toBeUndefined()
    const text = stripAnsi(
      renderDashboard(complete, { width: 120, height: 30, color: false, now: 0 }).join('\n'),
    )
    expect(text).not.toContain('handoff 1.0.0')
    expect(text).not.toContain('(draining)')
  } finally {
    child.resolve({ outcome: 'normal', exitCode: 0 })
    await running
  }
})

test('interactive frontend reads rollback authority beyond its bounded repository feed', async () => {
  const { rollbackEvents, rollbackFact, rollbackRun } = await import(
    '../../../../tools/rollback-capture'
  )
  const { persistReducerSnapshot, loadReducerSnapshot } = await import('../store/snapshots')
  const { dispatchFrontendReducer } = await import('./dispatch-repository-feed')
  const repo = '/frontend-rollback'
  const store = new MemoryBuildStore({ clock: () => new Date('2026-07-15T12:10:00.000Z') })
  await store.ensureRepo(repo)
  const append = (event: ReturnType<typeof rollbackEvents>[number]) =>
    store.appendRepo(repo, {
      actor: event.actor,
      type: event.type,
      payload: event.payload,
    } as RepositoryEventWrite)
  for (const event of rollbackEvents()) await append(event)
  // A valid existing cache has consumed rollback facts without retaining them.
  // The reduced upgrade read must recover them even when the feed needs no seed.
  await persistReducerSnapshot(store, { kind: 'repo', repo }, 'dispatchFrontend', {
    version: dispatchFrontendReducer.version,
    cursor: await store.getRepoHighWater(repo),
    state: { identities: [] },
  })
  const snapshots: DashboardModel[] = []
  const startup = deferred<void>()
  const child = deferred<DispatchChildResult>()
  const frontend = new DispatchFrontend({
    repo,
    storeRef: 'test',
    store,
    env: {},
    once: true,
    input: { start: () => () => {} },
    terminal: {
      columns: 120,
      rows: 30,
      interactive: true,
      write: () => {},
      modes: createTerminalModeController(
        () => {},
        () => {},
      ),
    },
    resolveDashboardRenderer: () => (model, options) => {
      snapshots.push(model)
      return renderDashboard(model, options)
    },
    launchChild: ({ run }) => {
      void store
        .appendRepoWithArtifacts(
          repo,
          [
            {
              kind: 'config',
              content: JSON.stringify({
                capacity: 4,
                roles: { default: { runtime: 'claude' } },
                tickets: { source: 'file', readyState: 'ready' },
              }),
            },
          ],
          (artifacts) => ({
            actor: DISPATCHER,
            type: 'dispatcher.run-started',
            payload: {
              run,
              lineage: 'frontend-peer',
              pid: 1,
              roleWarnings: [],
              effectiveConfig: { kind: artifacts[0]!.kind, rev: artifacts[0]!.revision },
            },
          }),
        )
        .then(() => startup.resolve())
      return { completed: child.promise, stop: async () => {} }
    },
  })
  const running = frontend.run()
  try {
    await startup.promise
    const refresh = () => (frontend as unknown as { renderOnce(): Promise<void> }).renderOnce()
    const text = () =>
      stripAnsi(
        renderDashboard(snapshots.at(-1)!, {
          width: 120,
          height: 30,
          color: false,
          now: 0,
        }).join('\n'),
      ).replace(/\s+/g, ' ')
    await refresh()
    expect(snapshots.at(-1)?.rollback?.correlation).toBe('capture-rollback')
    expect(text()).toContain(
      'rollback: failed 1.1.0 bbbbbbbbbbbb; restored 1.0.0 aaaaaaaaaaaa; held 1.1.0 bbbbbbbbbbbb; at 2026-07-15T12:10:00.000Z',
    )

    await append(rollbackEvents('cleared').at(-1)!)
    await refresh()
    expect(snapshots.at(-1)?.rollback).toBeUndefined()
    expect(text()).not.toContain('rollback:')

    const second = structuredClone(rollbackEvents()[1]!)
    if (second.type !== 'dispatcher.runtime-rolled-back') throw new Error('fixture')
    second.payload.correlation = 'second-rollback'
    await append(second)
    await refresh()
    expect(snapshots.at(-1)?.rollback?.correlation).toBe('second-rollback')

    await append(rollbackRun('operator', 'fresh'))
    await append(rollbackFact('dispatcher.tick-yielded', { run: 'operator', holder: 'restored' }))
    await refresh()
    expect(snapshots.at(-1)?.rollback?.correlation).toBe('second-rollback')
    await append(rollbackFact('dispatcher.tick-started', { run: 'operator' }))
    await refresh()
    expect(snapshots.at(-1)?.rollback).toBeUndefined()
    expect(text()).not.toContain('rollback:')

    // Quiet operational ticks advance authority without growing the replay cache.
    const feedState = async () =>
      (
        await loadReducerSnapshot(store, { kind: 'repo', repo }, 'dispatchFrontend', {
          version: dispatchFrontendReducer.version,
        })
      )?.state
    const feed = (
      frontend as unknown as { repositoryFeed: { save(force: boolean): Promise<void> } }
    ).repositoryFeed
    await feed.save(true)
    const initialFeedState = await feedState()
    expect(initialFeedState).toBeDefined()
    const before = JSON.stringify(initialFeedState)
    for (let index = 0; index < 128; index++)
      await append(rollbackFact('dispatcher.tick-started', { run: 'operator' }))
    await refresh()
    await feed.save(true)
    expect(JSON.stringify(await feedState())).toBe(before)
    expect(JSON.stringify(await feedState())).not.toContain('tick-started')
    expect(snapshots.at(-1)?.rollback).toBeUndefined()
  } finally {
    child.resolve({ outcome: 'normal', exitCode: 0 })
    await running
  }
})

test('viewer once follows canonical run/config changes without child, raw history, or lease access', async () => {
  const store = new MemoryBuildStore()
  const repo = '/viewer-repo'
  await store.ensureRepo(repo)
  const start = async (run: string, capacity: number) => {
    await store.appendRepoWithArtifacts(
      repo,
      [
        {
          kind: 'config',
          content: JSON.stringify({
            capacity,
            roles: { default: { runtime: 'claude' } },
            tickets: { source: 'file', readyState: 'ready' },
          }),
        },
      ],
      (artifacts) => ({
        actor: DISPATCHER,
        type: 'dispatcher.run-started',
        payload: {
          run,
          pid: 42,
          roleWarnings: [],
          effectiveConfig: { kind: artifacts[0]!.kind, rev: artifacts[0]!.revision },
        },
      }),
    )
  }
  const seed = async (run: string, capacity: number, queued: number) => {
    await start(run, capacity)
    await store.appendRepo(repo, ticketScanCompleted(queued))
    await store.appendRepo(repo, {
      actor: DISPATCHER,
      type: 'dispatcher.tick-completed',
      payload: {
        run,
        queued,
        counters: tickCounters,
        janitorDiagnostics: [],
        ticketDiagnostics: [],
        creationDiagnostics: [],
        dependencyDiagnostics: [],
      },
    })
  }
  await seed('hosted-one', 2, 3)
  await store.claimRepoLease(repo, 'hosted-one', 60_000)
  // An overlapping hosted invocation starts, yields to the lease holder, and
  // stops without a tick (#1278): it must not displace the scanned depth.
  await start('hosted-yielded', 2)
  await store.appendRepo(repo, {
    actor: DISPATCHER,
    type: 'dispatcher.tick-yielded',
    payload: { run: 'hosted-yielded', holder: 'hosted-one' },
  })
  await store.appendRepo(repo, {
    actor: DISPATCHER,
    type: 'dispatcher.run-stopped',
    payload: { run: 'hosted-yielded', outcome: 'normal' },
  })
  const before = await store.getRepoEvents(repo)
  const leaseBefore = await store.getRepo(repo)
  const watched = new Proxy(store, {
    get(target, key) {
      if (
        [
          'getRepoEvents',
          'getRepoStateEvents',
          'ensureRepo',
          'acquireRepoLease',
          'renewRepoLease',
          'claimRepoLease',
          'heartbeatRepo',
          'releaseRepoLease',
          'appendRepo',
        ].includes(String(key))
      )
        return () => {
          throw new Error(`viewer called ${String(key)}`)
        }
      const value = Reflect.get(target, key, target)
      return typeof value === 'function' ? value.bind(target) : value
    },
  })
  const models: DashboardModel[] = []
  const lines: string[] = []
  const frontend = new DispatchFrontend({
    viewer: { dispatchedBy: 'app.autobuild.run' },
    repo,
    store: watched,
    storeRef: 'memory',
    env: {},
    once: true,
    plainOutput: (line) => lines.push(line),
    terminal: {
      write: () => {
        throw new Error('plain terminal write')
      },
      columns: 100,
      rows: 24,
      interactive: false,
      modes: createTerminalModeController(
        () => {},
        () => {},
      ),
    },
    input: {
      start: () => {
        throw new Error('viewer once opened input')
      },
    },
    launchChild: () => {
      throw new Error('viewer launched child')
    },
    resolveDashboardRenderer: () => (model, opts) => {
      models.push(model)
      return renderDashboard(model, opts)
    },
  })
  await frontend.run()
  expect(models.at(-1)?.queued).toBe(3)
  expect(models.at(-1)?.active.limit).toBe(2)
  expect(lines.join('\n')).toContain('viewer · dispatched by app.autobuild.run')
  expect(await store.getRepoEvents(repo)).toEqual(before)
  expect(await store.getRepo(repo)).toEqual(leaseBefore)
  await seed('hosted-two', 5, 7)
  // A fresh viewer must observe the next dispatcher's identity/config too.
  const next = new DispatchFrontend({
    viewer: {},
    repo,
    store: watched,
    storeRef: 'memory',
    env: {},
    once: true,
    plainOutput: () => {},
    terminal: {
      write: () => {},
      columns: 100,
      rows: 24,
      interactive: false,
      modes: createTerminalModeController(
        () => {},
        () => {},
      ),
    },
    input: { start: () => () => {} },
    resolveDashboardRenderer: () => (model) => {
      models.push(model)
      return []
    },
    launchChild: () => {
      throw new Error('viewer launched child')
    },
  })
  await next.run()
  expect(models.at(-1)?.queued).toBe(7)
  expect(models.at(-1)?.active.limit).toBe(5)
})

test.each([false, true])(
  'viewer without dispatcher exits cleanly (already aborted=%s)',
  async (aborted) => {
    const store = new MemoryBuildStore()
    const signal = new AbortController()
    if (aborted) signal.abort()
    const output: string[] = []
    await new DispatchFrontend({
      viewer: {},
      repo: '/absent-viewer',
      store,
      storeRef: 'memory',
      env: {},
      once: true,
      signal: signal.signal,
      plainOutput: (line) => output.push(line),
      terminal: {
        write: () => {},
        columns: 100,
        rows: 24,
        interactive: false,
        modes: createTerminalModeController(
          () => {},
          () => {},
        ),
      },
      input: {
        start: () => {
          throw new Error('input')
        },
      },
      launchChild: () => {
        throw new Error('child')
      },
    }).run()
    expect(output[0]).toBe('viewer')
    if (!aborted) expect(output.join('\n')).toContain('No dispatcher has run for this project yet.')
    expect(await store.getRepo('/absent-viewer')).toBeNull()
  },
)

const WEB_URL = 'http://127.0.0.1:41234/'

/** The frame's first line ends with the URL in the terminal's last column. */
function expectUrlPinned(frame: string, columns: number): void {
  const first = frame.split('\n')[0]!
  expect(first.endsWith(`  ${WEB_URL}`)).toBe(true)
  expect(cellWidth(first)).toBe(columns)
}

test('--web pins the served URL to the top line of every dashboard view', async () => {
  const h = await seedSessionViewHarness({ rows: 24, columns: 110, webUrl: WEB_URL })
  try {
    await waitFor(() => h.frame().includes('watched'), 'list view')
    expect(h.frame()).toContain('Autobuild')
    expectUrlPinned(h.frame(), 110)
    h.press({ type: 'down' })
    h.press({ type: 'enter' })
    await waitFor(() => h.frame().includes('Build  watched'), 'detail view')
    expectUrlPinned(h.frame(), 110)
    h.press({ type: 'enter' })
    await waitFor(() => h.frame().includes('Session  watched'), 'session view')
    expectUrlPinned(h.frame(), 110)
  } finally {
    await h.finish()
  }
})

test('--web pins the URL beside the viewer indicator', async () => {
  const h = await seedSessionViewHarness({ viewer: true, webUrl: WEB_URL })
  try {
    await waitFor(() => h.frame().includes('watched'), 'viewer frame')
    expect(h.frame().split('\n')[0]).toStartWith(' viewer')
    expectUrlPinned(h.frame(), 100)
  } finally {
    await h.finish()
  }
})

function webFrontendTerminal(chunks: string[]) {
  const write = (chunk: string) => void chunks.push(chunk)
  return {
    write,
    modes: createTerminalModeController(write, write),
    columns: 100,
    rows: 24,
    interactive: true,
  }
}

const lastFrame = (chunks: string[]) =>
  stripAnsi(chunks.join('').split('\x1b[2J\x1b[1;1H').at(-1) ?? '')

test('--web pins the URL on the viewer notice frame', async () => {
  const signal = new AbortController()
  const chunks: string[] = []
  const running = new DispatchFrontend({
    viewer: {},
    repo: '/absent-viewer-web',
    store: new MemoryBuildStore(),
    storeRef: 'memory',
    env: {},
    once: false,
    signal: signal.signal,
    web: webStub(WEB_URL),
    terminal: webFrontendTerminal(chunks),
    input: { start: () => () => {} },
    launchChild: () => {
      throw new Error('child')
    },
  }).run()
  try {
    await waitFor(() => lastFrame(chunks).includes('No dispatcher has run'), 'notice frame')
    const lines = lastFrame(chunks).split('\n')
    expect(lines[0]).toStartWith(' viewer')
    expectUrlPinned(lines.join('\n'), 100)
    expect(lines[1]).toContain('No dispatcher has run for this project yet.')
  } finally {
    signal.abort()
    await running
  }
})

test.each([true, false])(
  'the startup-failure frame carries the URL only with --web (web=%s)',
  async (web) => {
    const store = new MemoryBuildStore()
    const repo = '/startup-failure-web'
    await store.ensureRepo(repo)
    const chunks: string[] = []
    const completed = deferred<DispatchChildResult>()
    const running = new DispatchFrontend({
      repo,
      store,
      storeRef: 'memory',
      env: {},
      once: false,
      ...(web ? { web: webStub(WEB_URL) } : {}),
      terminal: webFrontendTerminal(chunks),
      input: { start: () => () => {} },
      launchChild: ({ run }) => ({
        completed: store
          .appendRepo(repo, {
            actor: DISPATCHER,
            type: 'dispatcher.run-stopped',
            payload: { run, outcome: 'abnormal', error: 'config invalid' },
          })
          .then(() => completed.promise),
        async stop() {},
      }),
    }).run()
    try {
      await waitFor(
        () => lastFrame(chunks).includes('dispatcher stopped unexpectedly'),
        'startup-failure frame',
      )
      const frame = lastFrame(chunks).replace(/\n$/, '')
      if (web) {
        expect(frame.split('\n')).toHaveLength(1)
        expect(frame).toStartWith('dispatcher stopped unexpectedly: config invalid')
        expectUrlPinned(frame, 100)
      } else expect(frame).toBe('dispatcher stopped unexpectedly: config invalid')
    } finally {
      completed.resolve({ outcome: 'abnormal', exitCode: 1 })
      await expect(running).rejects.toThrow('dispatcher kernel abnormal')
    }
  },
)

test('plain output stays plain with --web', async () => {
  const output: string[] = []
  await new DispatchFrontend({
    viewer: {},
    repo: '/absent-viewer-plain-web',
    store: new MemoryBuildStore(),
    storeRef: 'memory',
    env: {},
    once: true,
    plainOutput: (line) => output.push(line),
    web: webStub(WEB_URL),
    terminal: {
      write: () => {},
      columns: 100,
      rows: 24,
      interactive: false,
      modes: createTerminalModeController(
        () => {},
        () => {},
      ),
    },
    input: {
      start: () => {
        throw new Error('input')
      },
    },
    launchChild: () => {
      throw new Error('child')
    },
  }).run()
  expect(output[0]).toBe('viewer')
  expect(output.join('\n')).not.toContain(WEB_URL)
})

async function viewerTriageHarness(ticketSource?: () => Promise<TicketSource>) {
  const store = new MemoryBuildStore()
  const repo = '/viewer-triage'
  await store.ensureRepo(repo)
  await store.appendRepoWithArtifacts(
    repo,
    [
      {
        kind: 'config',
        content: JSON.stringify({
          capacity: 2,
          roles: { default: { runtime: 'claude' } },
          tickets: { source: 'file', readyState: 'ready', triageState: 'inbox' },
        }),
      },
    ],
    (artifacts) => ({
      actor: DISPATCHER,
      type: 'dispatcher.run-started',
      payload: {
        run: 'interactive',
        pid: 42,
        roleWarnings: [],
        effectiveConfig: { kind: artifacts[0]!.kind, rev: artifacts[0]!.revision },
      },
    }),
  )
  // Some interactive dispatcher published a count the viewer must not show.
  await store.appendRepo(repo, {
    actor: DISPATCHER,
    type: 'dispatcher.tick-completed',
    payload: {
      run: 'interactive',
      queued: 0,
      triage: 9,
      counters: tickCounters,
      janitorDiagnostics: [],
      ticketDiagnostics: [],
      creationDiagnostics: [],
      dependencyDiagnostics: [],
    },
  })
  let now = 0
  const controller = new AbortController()
  const painted = deferred<void>()
  let outputs = 0
  const frontend = new DispatchFrontend({
    viewer: {},
    repo,
    store,
    storeRef: 'memory',
    env: {},
    once: false,
    signal: controller.signal,
    ...(ticketSource
      ? { controlTickets: () => ({ ticketSource, rejectedState: async () => undefined }) }
      : {}),
    refreshScheduler: { now: () => now, set: () => undefined, clear: () => {} },
    clock: () => new Date(now),
    plainOutput: () => {
      if (++outputs >= 2) painted.resolve()
    },
    terminal: {
      columns: 100,
      rows: 24,
      interactive: false,
      write: () => {},
      modes: createTerminalModeController(
        () => {},
        () => {},
      ),
    },
    input: {
      start: () => {
        throw new Error('viewer input')
      },
    },
    launchChild: () => {
      throw new Error('viewer child')
    },
  })
  const internals = frontend as unknown as {
    readFrame(): Promise<void>
    viewerTriageRead?: Promise<void>
    model?: DashboardModel
  }
  const running = frontend.run()
  await painted.promise
  return {
    running,
    controller,
    triage: () => internals.model?.triage,
    settle: () => internals.viewerTriageRead,
    frame: (ms: number) => {
      now += ms
      return internals.readFrame()
    },
    advance: async (ms: number) => {
      now += ms
      await internals.readFrame()
      await internals.viewerTriageRead
      // The next projection carries what the background read obtained.
      await internals.readFrame()
    },
  }
}

test('a viewer without a counting ticket source shows – even when a count was published', async () => {
  for (const ticketSource of [undefined, async () => new FakeTicketSource() as TicketSource]) {
    const h = await viewerTriageHarness(ticketSource)
    await h.advance(15_000)
    expect(h.triage()).toBeUndefined()
    h.controller.abort()
    await h.running
  }
})

test('a viewer shows only its own triage count, read at most once per 60 s', async () => {
  const names: string[] = []
  let gate = deferred<void>()
  let inbox = 3
  const source = Object.assign(new FakeTicketSource(), {
    countStates: async (requested: readonly string[]) => {
      names.push(...requested)
      await gate.promise
      return [{ name: 'Inbox', tickets: inbox }]
    },
  })
  const h = await viewerTriageHarness(async () => source)
  await waitFor(() => names.length === 1, 'first count request')
  expect(names).toEqual(['inbox'])
  // Before the viewer's own first read succeeds, the header shows –.
  await h.frame(0)
  expect(h.triage()).toBeUndefined()
  gate.resolve()
  await h.settle()
  await h.advance(0)
  expect(h.triage()).toBe(3)
  // 500 ms, 15 s and 59 s after the first read: no second request.
  await h.advance(500)
  await h.advance(14_500)
  await h.advance(44_000)
  expect(names).toHaveLength(1)
  // The ticket source changes with no store event; the count converges on the
  // next due read without any further update.
  inbox = 6
  await h.advance(1_000)
  expect(names).toHaveLength(2)
  expect(h.triage()).toBe(6)
  // A stalled read suppresses the next due request instead of stacking one.
  gate = deferred<void>()
  await h.frame(60_000)
  await waitFor(() => names.length === 3, 'due count request')
  await h.frame(60_000)
  expect(names).toHaveLength(3)
  gate.resolve()
  await h.settle()
  h.controller.abort()
  await h.running
  // A stopped viewer starts no further reads.
  await h.advance(60_000)
  expect(names).toHaveLength(3)
})

test('failed opens and counts never fail the viewer and retry on the next due refresh', async () => {
  let opens = 0
  let counts = 0
  const source = Object.assign(new FakeTicketSource(), {
    countStates: async () => {
      if (++counts === 1) throw new Error('ticket service unavailable')
      return [{ name: 'inbox', tickets: 5 }]
    },
  })
  const h = await viewerTriageHarness(async () => {
    if (++opens === 1) throw new Error('cannot open ticket source')
    return source
  })
  await h.settle()
  expect(h.triage()).toBeUndefined()
  await h.advance(60_000)
  expect([opens, counts]).toEqual([2, 1])
  expect(h.triage()).toBeUndefined()
  await h.advance(60_000)
  expect([opens, counts]).toEqual([2, 2])
  expect(h.triage()).toBe(5)
  h.controller.abort()
  await h.running
})

test('viewer keeps shared intake, harvest, global pause/resume controls and Ctrl-C closes only presentation', async () => {
  const h = await seedSessionViewHarness({ viewer: true })
  try {
    await waitFor(() => h.output().includes('viewer'), 'viewer startup')
    await waitFor(() => h.output().includes('watched'), 'viewer builds')
    const command = async (key: string, type: string) => {
      const before = (await h.store.getRepoEvents('/session-view-repo')).filter(
        (e) => e.type === type,
      ).length
      h.press({ type: 'text', text: key })
      await waitFor(
        async () =>
          (await h.store.getRepoEvents('/session-view-repo')).filter((e) => e.type === type)
            .length > before,
        key,
      )
    }
    await command('i', 'dispatcher.intake-set')
    await command('h', 'harvest.pause-requested')
    await command('p', 'dispatcher.pause-set')
    await command('r', 'dispatcher.pause-set')
  } finally {
    await h.finish()
  }
  const events = await h.store.getRepoEvents('/session-view-repo')
  expect(events.filter((e) => e.type === 'dispatcher.run-started')).toHaveLength(1)
  expect(
    events.some((e) =>
      [
        'dispatcher.run-stopped',
        'dispatcher.tick-started',
        'dispatcher.terminal-released',
      ].includes(e.type),
    ),
  ).toBe(false)
  expect(
    events
      .filter((e) => e.type === 'dispatcher.operator-reported')
      .every((e) => e.actor.kind === 'human'),
  ).toBe(true)
})

test('live viewer follows a new dispatcher run and changed config on the same controller', async () => {
  const h = await seedSessionViewHarness({ viewer: true })
  try {
    await waitFor(() => h.output().includes('watched'), 'initial viewer frame')
    await h.store.appendRepoWithArtifacts(
      '/session-view-repo',
      [
        {
          kind: 'dispatcher-effective-config',
          content: JSON.stringify({
            capacity: 6,
            roles: { default: { runtime: 'claude' } },
            tickets: { source: 'file', readyState: 'ready' },
          }),
        },
      ],
      (artifacts) => ({
        actor: DISPATCHER,
        type: 'dispatcher.run-started',
        payload: {
          run: 'successor',
          pid: 99,
          roleWarnings: ['new dispatcher warning'],
          effectiveConfig: { kind: artifacts[0]!.kind, rev: artifacts[0]!.revision },
        },
      }),
    )
    await h.store.appendRepo('/session-view-repo', ticketScanCompleted(9))
    await h.store.appendRepo('/session-view-repo', {
      actor: DISPATCHER,
      type: 'dispatcher.tick-completed',
      payload: {
        run: 'successor',
        queued: 9,
        counters: tickCounters,
        janitorDiagnostics: [],
        ticketDiagnostics: [],
        creationDiagnostics: [],
        dependencyDiagnostics: [],
      },
    })
    await (h.frontend as unknown as { renderOnce(): Promise<void> }).renderOnce()
    expect(h.frame()).toContain('queue 9')
    expect(h.frame()).toContain('active 1/6')
    expect(h.frame()).toContain('new dispatcher warning')
    expect(h.frame()).toContain('viewer')

    // An overlapping run starts, yields, and stops: the queue keeps the
    // holder's scanned depth (#1278). A later scan, as after a claim, shows
    // on the next frame without a restart.
    await h.store.appendRepo('/session-view-repo', {
      actor: DISPATCHER,
      type: 'dispatcher.run-started',
      payload: {
        run: 'yielded',
        pid: 100,
        roleWarnings: [],
        effectiveConfig: { kind: 'dispatcher-effective-config', rev: 1 },
      },
    })
    await h.store.appendRepo('/session-view-repo', {
      actor: DISPATCHER,
      type: 'dispatcher.tick-yielded',
      payload: { run: 'yielded', holder: 'successor' },
    })
    await h.store.appendRepo('/session-view-repo', {
      actor: DISPATCHER,
      type: 'dispatcher.run-stopped',
      payload: { run: 'yielded', outcome: 'normal' },
    })
    await (h.frontend as unknown as { renderOnce(): Promise<void> }).renderOnce()
    expect(h.frame()).toContain('queue 9')
    await h.store.appendRepo('/session-view-repo', ticketScanCompleted(8))
    await (h.frontend as unknown as { renderOnce(): Promise<void> }).renderOnce()
    expect(h.frame()).toContain('queue 8')
  } finally {
    await h.finish()
  }
})

test('viewer startup fails closed on an incompatible canonical value and restores presentation', async () => {
  const { ReducerValueValidationError } = await import('../store/reduced-reads')
  const store = new MemoryBuildStore()
  const repo = '/viewer-incompatible'
  await store.ensureRepo(repo)
  const failure = new ReducerValueValidationError(
    'repositoryReadFacts',
    { kind: 'repo', repo },
    0,
    { path: 'status', expected: 'compatible status' },
  )
  let historyCalls = 0
  const reader = new Proxy(store, {
    get(target, key) {
      if (key === 'getReducerValue')
        return async () => {
          throw failure
        }
      if (key === 'getRepoEvents' || key === 'getRepoStateEvents')
        return async () => {
          historyCalls++
          throw new Error('history fallback')
        }
      const value = Reflect.get(target, key, target)
      return typeof value === 'function' ? value.bind(target) : value
    },
  })
  const output: string[] = []
  await expect(
    new DispatchFrontend({
      viewer: {},
      repo,
      store: reader,
      storeRef: 'memory',
      env: {},
      once: false,
      plainOutput: (line) => output.push(line),
      terminal: {
        write: () => {
          throw new Error('plain terminal traffic')
        },
        columns: 100,
        rows: 24,
        interactive: false,
        modes: createTerminalModeController(
          () => {},
          () => {},
        ),
      },
      input: {
        start: () => {
          throw new Error('startup input')
        },
      },
      launchChild: () => {
        throw new Error('startup child')
      },
    }).run(),
  ).rejects.toBe(failure)
  expect(output.join('\n')).toContain('viewer')
  expect(output.join('\n')).toContain('Viewer unavailable')
  expect(historyCalls).toBe(0)
})
