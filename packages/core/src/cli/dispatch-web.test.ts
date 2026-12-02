import { expect, test } from 'bun:test'
import { DISPATCHER } from '../events/envelope'
import { MemoryBuildStore } from '../store/memory'
import { FakeRefreshScheduler } from '../testing/refresh-scheduler'
import { OverviewFrameSource } from '../web/overview-source'
import { readOnlyStore } from '../web/read-only'
import { WebPortInUseError, webServerUrl, type WebServerStarter } from '../web/server'
import { DISPATCH_LAUNCH_CONTEXT_ENV } from './dispatch-launch-contract'
import { SUCCESSOR_BIND_ATTEMPTS, startDispatchWeb } from './dispatch-web'
import { parseWebRuntimeRecord, type WebRuntimePort } from './web-runtime'

const successorEnv = {
  [DISPATCH_LAUNCH_CONTEXT_ENV]: JSON.stringify({
    version: 1,
    run: 'successor',
    lineage: 'lineage',
    originalInstall: '/install',
    runtimeRoot: '/runtime',
    checkout: '/checkout',
    predecessor: 'predecessor',
  }),
}

function harness(busyAttempts: number) {
  const calls = { binds: 0, stops: 0, sleeps: 0 }
  const start: WebServerStarter = async (opts) => {
    calls.binds++
    if (calls.binds <= busyAttempts)
      throw new WebPortInUseError(opts.hostname, opts.port, 'ab dispatch')
    return {
      url: webServerUrl(opts.hostname, 4100),
      port: 4100,
      stop: async () => {
        calls.stops++
      },
    }
  }
  const out: string[] = []
  const err: string[] = []
  const base = {
    repo: '/checkout',
    stdout: (line: string) => out.push(line),
    stderr: (line: string) => err.push(line),
    start,
    sleep: async () => {
      calls.sleeps++
    },
  }
  return { calls, out, err, base }
}

test('a first generation announces once and fails on a taken port', async () => {
  const ok = harness(0)
  const web = await startDispatchWeb({
    ...ok.base,
    scheduler: new FakeRefreshScheduler(),
    options: { port: 0, json: true },
    env: {},
  })
  expect(ok.out).toEqual([JSON.stringify({ url: 'http://127.0.0.1:4100/' })])
  web!.hub.subscribe(() => {})
  await Promise.all([web!.close(), web!.close()])
  expect(ok.calls.stops).toBe(1)
  expect(web!.hub.subscribers).toBe(0)

  const widened = harness(0)
  await startDispatchWeb({
    ...widened.base,
    options: { port: 0, host: '0.0.0.0', json: false },
    env: {},
  })
  expect(widened.out).toEqual(['ab dispatch: serving /checkout at http://127.0.0.1:4100/'])
  expect(widened.err.join('\n')).toContain('ab dispatch: --host 0.0.0.0 serves beyond loopback')

  const busy = harness(1)
  await expect(
    startDispatchWeb({ ...busy.base, options: { port: 4100, json: false }, env: {} }),
  ).rejects.toThrow('ab dispatch: port 4100 is already in use')
  expect(busy.calls.sleeps).toBe(0)
})

test('a successor waits for the pinned port, stays silent, and gives up with one warning', async () => {
  const freed = harness(3)
  const web = await startDispatchWeb({
    ...freed.base,
    options: { port: 4100, json: true },
    env: successorEnv,
  })
  expect(web?.url).toBe('http://127.0.0.1:4100/')
  expect(freed.calls.binds).toBe(4)
  expect(freed.out).toEqual([])

  const held = harness(Number.POSITIVE_INFINITY)
  expect(
    await startDispatchWeb({
      ...held.base,
      options: { port: 4100, json: true },
      env: successorEnv,
    }),
  ).toBeUndefined()
  expect(held.calls.binds).toBe(SUCCESSOR_BIND_ATTEMPTS)
  expect(held.err).toHaveLength(1)
  expect(held.err[0]).toStartWith('ab dispatch: web UI unavailable after handoff:')
})

async function configuredStore() {
  const store = new MemoryBuildStore()
  await store.ensureRepo('/checkout')
  const config = await store.putRepoArtifact('/checkout', {
    kind: 'config',
    content: JSON.stringify({
      capacity: 2,
      roles: { default: { runtime: 'claude' } },
      tickets: { source: 'file', readyState: 'ready' },
    }),
  })
  await store.appendRepo('/checkout', {
    actor: DISPATCHER,
    type: 'dispatcher.run-started',
    payload: {
      run: 'run-1',
      pid: 1,
      roleWarnings: [],
      effectiveConfig: { kind: config.kind, rev: config.revision },
    },
  })
  let reads = 0
  const counted = new Proxy(store, {
    get(target, key, receiver) {
      const value = Reflect.get(target, key, receiver)
      if (typeof value !== 'function') return value
      return (...args: unknown[]) => {
        reads++
        return Reflect.apply(value, target, args)
      }
    },
  })
  return { store, counted, reads: () => reads }
}

test('the overview reads the attached store only while a browser is connected', async () => {
  const ok = harness(0)
  let analytics: (() => unknown) | undefined
  const start: WebServerStarter = async (opts) => {
    analytics = opts.analytics
    return ok.base.start(opts)
  }
  const time = new FakeRefreshScheduler()
  const clock = () => new Date(1000)
  const web = (await startDispatchWeb({
    ...ok.base,
    start,
    scheduler: time,
    clock,
    options: { port: 0, json: true },
    env: {},
  }))!
  const { store, counted, reads } = await configuredStore()
  const expected = JSON.stringify(
    (await new OverviewFrameSource(readOnlyStore(store), '/checkout', { clock }).read()).frame,
  )

  // A browser connected before the store opens gets no frame and causes no read.
  const early: string[] = []
  const leaveEarly = web.hub.subscribe((json) => early.push(json))
  await time.advance(10_000)
  expect(early).toEqual([])
  expect(analytics!()).toBeUndefined()
  web.attachStore(counted)
  expect(analytics!()).toBeDefined()
  await time.advance(1_000)
  await web.hub.join()
  expect(early).toEqual([expected])
  expect(JSON.parse(early[0]!).overview).toBeDefined()
  leaveEarly()

  // No browser: no read and no timer, however long it idles.
  const idle = reads()
  await time.advance(60_000)
  expect(reads()).toBe(idle)
  expect(time.tasks.size).toBe(0)

  // A new browser gets the same frame `ab web` serves; leaving stops reads.
  const received: string[] = []
  const leave = web.hub.subscribe((json) => received.push(json))
  await web.hub.join()
  expect(received).toEqual([expected])
  expect(reads()).toBeGreaterThan(idle)
  leave()
  const left = reads()
  await time.advance(60_000)
  expect(reads()).toBe(left)

  // Closed: analytics answer 503 and a late subscriber reads nothing.
  await web.close()
  expect(analytics!()).toBeUndefined()
  web.hub.subscribe(() => {})
  await time.advance(60_000)
  expect(reads()).toBe(left)
  expect(time.tasks.size).toBe(0)
})

/** One shared in-memory state directory; each port is one serving process. */
function runtimeFiles() {
  const files = new Map<string, string>()
  const port = (pid: number): WebRuntimePort => ({
    pid,
    now: () => new Date('2026-12-02T16:00:00.000Z'),
    mkdir: () => {},
    write: (path, text) => void files.set(path, text),
    rename: (from, to) => {
      files.set(to, files.get(from)!)
      files.delete(from)
    },
    remove: (path) => {
      if (!files.delete(path)) throw Object.assign(new Error('ENOENT'), { code: 'ENOENT' })
    },
    list: () => [],
    read: (path) => files.get(path)!,
    alive: () => true,
  })
  return { files, port }
}

test('a checkout dispatcher publishes its runtime record and a successor replaces it', async () => {
  const { files, port } = runtimeFiles()
  const record = { localStateRoot: '/checkout/.autobuild', kind: 'dispatch' as const }
  const first = harness(0)
  const predecessor = (await startDispatchWeb({
    ...first.base,
    options: { port: 0, json: true },
    env: {},
    record,
    runtime: port(100),
  }))!
  expect(parseWebRuntimeRecord(files.get('/checkout/.autobuild/web/100.json')!, 100)).toEqual({
    url: 'http://127.0.0.1:4100/',
    host: '127.0.0.1',
    port: 4100,
    pid: 100,
    launcherPid: null,
    kind: 'dispatch',
    repo: '/checkout',
    startedAt: '2026-12-02T16:00:00.000Z',
  })

  // The successor binds the pinned port once it is free; its own record never
  // disturbs the predecessor's, which only the predecessor's close removes.
  const launched = JSON.parse(successorEnv[DISPATCH_LAUNCH_CONTEXT_ENV]) as object
  const next = harness(2)
  const successor = (await startDispatchWeb({
    ...next.base,
    options: { port: 4100, json: true },
    env: {
      [DISPATCH_LAUNCH_CONTEXT_ENV]: JSON.stringify({ ...launched, launcherPid: 4242 }),
    },
    record,
    runtime: port(200),
  }))!
  expect(files.has('/checkout/.autobuild/web/100.json')).toBe(true)
  expect(parseWebRuntimeRecord(files.get('/checkout/.autobuild/web/200.json')!, 200)).toMatchObject(
    { pid: 200, launcherPid: 4242, port: 4100 },
  )
  await Promise.all([predecessor.close(), predecessor.close()])
  expect([...files.keys()]).toEqual(['/checkout/.autobuild/web/200.json'])
  await successor.close()
  expect(files.size).toBe(0)
  expect(first.err.concat(next.err)).toEqual([])

  // No record option (origin mode), or a successor that never binds: nothing written.
  await (await startDispatchWeb({
    ...harness(0).base,
    options: { port: 0, json: true },
    env: {},
    runtime: port(300),
  }))!.close()
  expect(
    await startDispatchWeb({
      ...harness(Number.POSITIVE_INFINITY).base,
      options: { port: 4100, json: true },
      env: successorEnv,
      record,
      runtime: port(400),
    }),
  ).toBeUndefined()
  expect(files.size).toBe(0)
})
