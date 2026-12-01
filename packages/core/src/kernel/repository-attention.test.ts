import type { RepositoryEvent } from '../events/repository'
import { expect, test } from 'bun:test'
import { MemoryBuildStore } from '../store/memory'
import { DISPATCHER } from '../events/envelope'
import { manualClock } from '../testing/fixed'
import { RepositoryAttention } from './repository-attention'

test('forge persistence requires a post-reset retry and repeated resets cannot postpone its episode', async () => {
  const clock = manualClock('2026-10-20T00:00:00.000Z')
  const store = new MemoryBuildStore({ clock })
  await store.ensureRepo('r')
  const append = async (event: Parameters<typeof store.appendRepo>[1]) =>
    store.appendRepo('r', event) as Promise<RepositoryEvent>
  await append({
    actor: DISPATCHER,
    type: 'dispatcher.forge-degraded',
    payload: {
      forge: 'github',
      message: 'primary limit',
      firstFailureAt: clock().toISOString(),
      resetAt: '2026-10-20T00:01:00.000Z',
    },
  })
  const attention = new RepositoryAttention()
  for (const event of await store.getRepoEvents('r')) attention.fold(event)
  clock.advance(60_000)
  expect(attention.pending(clock())).toEqual([])
  const start = await append({
    actor: DISPATCHER,
    type: 'dispatcher.tick-started',
    payload: { run: 'new-run', startedAt: clock().toISOString() },
  })
  attention.fold(start)
  attention.fold(
    await append({
      actor: DISPATCHER,
      type: 'dispatcher.forge-degraded',
      payload: {
        forge: 'github',
        message: 'secondary limit',
        firstFailureAt: '2026-10-20T00:00:00.000Z',
        resetAt: '2026-10-20T00:05:00.000Z',
      },
    }),
  )
  attention.fold(
    await append({
      actor: DISPATCHER,
      type: 'dispatcher.tick-failed',
      payload: { run: 'new-run', error: 'limited again' },
    }),
  )
  const restarted = new RepositoryAttention(attention.snapshot())
  expect(restarted.pending(clock()).map((x) => x.observation.type)).toEqual([
    'dispatcher.forge-persistent',
  ])
  restarted.fold(
    await append({
      actor: DISPATCHER,
      type: 'dispatcher.forge-recovered',
      payload: { forge: 'github' },
    }),
  )
  expect(restarted.pending(clock())).toEqual([])
})

test('a tick-failure episode spans one-tick runs until a tick completes or the failing run stops clean', async () => {
  const clock = manualClock('2026-10-20T00:00:00.000Z')
  const store = new MemoryBuildStore({ clock })
  await store.ensureRepo('r')
  const append = async (event: Parameters<typeof store.appendRepo>[1]) =>
    store.appendRepo('r', event) as Promise<RepositoryEvent>
  const attention = new RepositoryAttention()
  /** One hosted cron invocation whose single tick fails before it starts. */
  const failedRun = async (run: string) => {
    for (const event of [
      await append({
        actor: DISPATCHER,
        type: 'dispatcher.run-started',
        payload: { run, pid: 1, effectiveConfig: { kind: 'config', rev: 1 }, roleWarnings: [] },
      }),
      await append({
        actor: DISPATCHER,
        type: 'dispatcher.tick-failed',
        payload: { run, error: `hosted store is unavailable (${run})` },
      }),
      await append({
        actor: DISPATCHER,
        type: 'dispatcher.run-stopped',
        payload: { run, outcome: 'normal', exitCode: 1, error: 'hosted store is unavailable' },
      }),
    ])
      attention.fold(event)
  }
  await failedRun('run-1')
  const episodeSeq = (await store.getRepoEvents('r')).find(
    (event) => event.type === 'dispatcher.tick-failed',
  )!.seq
  for (const run of ['run-2', 'run-3']) {
    clock.advance(60_000)
    await failedRun(run)
  }
  expect(attention.pending(clock())).toEqual([])
  clock.advance(180_000)
  await failedRun('run-4')
  expect(attention.pending(clock())).toMatchObject([
    {
      identity: `tick:${episodeSeq}`,
      observation: {
        type: 'dispatcher.tick-failure-persistent',
        run: 'run-4',
        error: 'hosted store is unavailable (run-4)',
        firstFailure: '2026-10-20T00:00:00.000Z',
        episodeSeq,
      },
    },
  ])
  // The fold reads only the run of a completed tick.
  const completed = new RepositoryAttention(attention.snapshot())
  completed.fold({
    ...(await store.getRepoEvents('r')).at(-1)!,
    type: 'dispatcher.tick-completed',
    payload: { run: 'run-5' },
  } as RepositoryEvent)
  expect(completed.pending(clock())).toEqual([])
  // A clean or abnormal stop of the failing run ends its episode.
  for (const outcome of ['normal', 'abnormal'] as const) {
    const ended = new RepositoryAttention(attention.snapshot())
    ended.fold(
      await append({
        actor: DISPATCHER,
        type: 'dispatcher.run-stopped',
        payload: { run: 'run-4', outcome, exitCode: outcome === 'normal' ? 0 : 1 },
      }),
    )
    expect(ended.pending(clock())).toEqual([])
  }
})
