import { describe, expect, test } from 'bun:test'
import { MemoryBuildStore } from '../store/memory'
import { JANITOR_VISITS_ARTIFACT } from '../store/retention'
import type { Exec } from '../ports/workspace/git-worktree'
import type { Forge } from '../ports/types'
import {
  enterJanitorOperation,
  failJanitorVisit,
  JanitorPassMeter,
  JanitorVisitBuffer,
  JanitorVisitMeter,
  meterExec,
  meterForge,
  meterPort,
  meterStore,
  noteJanitorCall,
  unmeter,
  withJanitorVisit,
} from './janitor-meter'
import { formatJanitorPass, formatJanitorVisit, readJanitorVisitSamples } from './janitor-visits'

function manualClock(start = Date.parse('2026-12-02T10:00:00.000Z')) {
  let now = start
  return { now: () => now, advance: (ms: number) => (now += ms) }
}

const opOf = (sample: { operations: { op: string }[] }, op: string) =>
  sample.operations.find((entry) => entry.op === op) as
    | { op: string; ms: number; calls: Record<string, number>; changed?: true }
    | undefined

describe('janitor visit meter', () => {
  test('partitions visit time across operations and charges calls to the current one', async () => {
    const clock = manualClock()
    const pass = new JanitorPassMeter(clock.now)
    await pass.visit('a', async () => {
      clock.advance(1_000)
      noteJanitorCall('store')
      expect(enterJanitorOperation('PR check')).toBe('build read')
      clock.advance(4_000)
      noteJanitorCall('forge')
      noteJanitorCall('forge')
      enterJanitorOperation('target distance')
      clock.advance(2_000)
      noteJanitorCall('git')
      enterJanitorOperation('PR check')
      clock.advance(1_000)
    })
    const [sample] = pass.samples()
    expect(sample!.ms).toBe(8_000)
    expect(opOf(sample!, 'build read')).toEqual({
      op: 'build read',
      ms: 1_000,
      calls: { store: 1 },
    })
    expect(opOf(sample!, 'PR check')).toEqual({ op: 'PR check', ms: 5_000, calls: { forge: 2 } })
    expect(opOf(sample!, 'target distance')?.calls).toEqual({ git: 1 })
    expect(sample!.operations.reduce((sum, entry) => sum + entry.ms, 0)).toBe(sample!.ms)
  })

  test('notes outside a visit or after it closed are ignored; scopes do not mix', async () => {
    noteJanitorCall('store')
    expect(enterJanitorOperation('PR check')).toBeUndefined()
    const clock = manualClock()
    const a = new JanitorVisitMeter('a', clock.now)
    const b = new JanitorVisitMeter('b', clock.now)
    let release!: () => void
    const gate = new Promise<void>((resolve) => (release = resolve))
    const first = withJanitorVisit(a, async () => {
      await gate
      noteJanitorCall('forge')
    })
    let commit!: () => void
    await withJanitorVisit(b, async () => {
      commit = noteJanitorCall('store')
      release()
    })
    await first
    expect(opOf(a.finish(), 'build read')?.calls).toEqual({ forge: 1 })
    b.finish()
    commit()
    withJanitorVisit(b, () => noteJanitorCall('git'))
    expect(opOf(b.finish(), 'build read')).toEqual({
      op: 'build read',
      ms: 0,
      calls: { store: 1 },
    })
  })

  test('a committed append marks the issuing operation changed; a CAS miss or rejection does not', async () => {
    const clock = manualClock()
    let resolveLate!: (value: unknown) => void
    const target = {
      append: async () => ({ seq: 1 }),
      appendIfCurrent: async (seq: number) => (seq === 0 ? { seq: 1 } : null),
      appendRepo: async () => {
        throw new Error('down')
      },
      appendSlow: () => new Promise((resolve) => (resolveLate = resolve)),
      appendStreamParts: async () => ({ ok: true }),
      getBuild: async () => ({ slug: 'a' }),
    }
    const store = meterStore(target)
    const pass = new JanitorPassMeter(clock.now)
    await pass.visit('a', async () => {
      enterJanitorOperation('merge settlement')
      expect(await store.appendIfCurrent(1)).toBeNull()
      await expect(store.appendRepo()).rejects.toThrow('down')
      await store.appendStreamParts()
      await store.getBuild()
      enterJanitorOperation('target distance')
      const slow = store.appendSlow()
      enterJanitorOperation('PR check')
      resolveLate({ seq: 2 })
      expect(await slow).toEqual({ seq: 2 })
      expect(await store.append()).toEqual({ seq: 1 })
    })
    const [sample] = pass.samples()
    expect(opOf(sample!, 'merge settlement')).toEqual({
      op: 'merge settlement',
      ms: 0,
      calls: { store: 4 },
    })
    expect(opOf(sample!, 'target distance')?.changed).toBe(true)
    expect(opOf(sample!, 'PR check')?.changed).toBe(true)
  })

  test('the pass merges a build’s segments, excluding the gap, and aggregates per operation', async () => {
    const clock = manualClock()
    const pass = new JanitorPassMeter(clock.now)
    const store = meterStore({ append: async () => ({ seq: 1 }) })
    expect(pass.summary()).toBeUndefined()
    await pass.visit('node', async () => {
      enterJanitorOperation('receipt recovery')
      clock.advance(5_000)
      await store.append()
    })
    clock.advance(60_000)
    await pass.visit('leaf', async () => {
      clock.advance(1_000)
      enterJanitorOperation('PR check')
      clock.advance(3_000)
      failJanitorVisit()
    })
    await pass.visit('node', async () => {
      clock.advance(2_000)
    })
    let inFlight: ReturnType<JanitorPassMeter['summary']>
    await pass.visit('third', async () => {
      clock.advance(1_000)
      inFlight = pass.summary()
      expect(pass.summary()).toEqual(inFlight)
    })
    expect(inFlight!.visits).toBe(3)
    const summary = pass.summary()!
    expect(summary).toMatchObject({ visits: 3, ms: 12_000, failed: 1 })
    const node = pass.samples().find((sample) => sample.slug === 'node')!
    expect(node.ms).toBe(7_000)
    expect(node.at).toBe('2026-12-02T10:00:00.000Z')
    expect(opOf(node, 'receipt recovery')).toEqual({
      op: 'receipt recovery',
      ms: 5_000,
      calls: { store: 1 },
      changed: true,
    })
    expect(summary.operations.find((entry) => entry.op === 'build read')).toEqual({
      op: 'build read',
      ms: 4_000,
      visits: 3,
      changed: 0,
      calls: {},
    })
    expect(summary.operations.find((entry) => entry.op === 'receipt recovery')).toMatchObject({
      visits: 1,
      changed: 1,
    })
  })
})

describe('counting proxies', () => {
  class Port {
    #secret = 3
    calls = 0
    read() {
      this.calls++
      return this.#secret
    }
  }

  test('keep instanceof, private fields, late-patched methods and a single proxy', async () => {
    const raw = new Port()
    const port = meterPort(raw, 'provider')
    expect(port).toBeInstanceOf(Port)
    expect(meterPort(raw, 'provider')).toBe(port)
    expect(meterPort(port, 'provider')).toBe(port)
    expect(unmeter(port)).toBe(raw)
    const meter = new JanitorVisitMeter('a', manualClock().now)
    expect(withJanitorVisit(meter, () => port.read())).toBe(3)
    expect(port.read()).toBe(3)
    raw.read = () => 9
    expect(withJanitorVisit(meter, () => port.read())).toBe(9)
    expect(opOf(meter.finish(), 'build read')?.calls).toEqual({ provider: 2 })
  })

  test('the forge counts methods only without a request observer; capabilities and kernel exec count as git', async () => {
    const exec: Exec = async () => ({ stdout: '', stderr: '', code: 0 }) as never
    const plain = {
      name: 'plain',
      getPrState: async () => ({ state: 'open' }),
      withReadScope: <T>(work: () => T) => work(),
      rewrite: { snapshot: async () => {} },
      kernelExec: exec,
    } as unknown as Forge
    const observed = {
      ...plain,
      name: 'observed',
      observeRequests: () => () => {},
      rewrite: { snapshot: async () => {} },
    } as unknown as Forge
    const a = meterForge(plain)
    const b = meterForge(observed)
    expect(meterForge(a)).toBe(a)
    expect(a.rewrite).toBe(a.rewrite)
    const meter = new JanitorVisitMeter('a', manualClock().now)
    await withJanitorVisit(meter, async () => {
      await a.withReadScope!(() => a.getPrState('.', 1))
      await a.rewrite!.snapshot({} as never)
      await a.kernelExec!(['git', 'fetch'], {})
      await a.kernelExec!(['gh', 'api'], {})
      await b.getPrState('.', 1)
      await b.rewrite!.snapshot({} as never)
    })
    expect(opOf(meter.finish(), 'build read')?.calls).toEqual({ forge: 1, git: 3 })
  })

  test('meterExec counts only git commands and wraps once', async () => {
    const exec: Exec = async () => ({ stdout: '', stderr: '', code: 0 }) as never
    const metered = meterExec(exec)
    expect(meterExec(metered)).toBe(metered)
    expect(meterExec(exec)).toBe(metered)
    const meter = new JanitorVisitMeter('a', manualClock().now)
    await withJanitorVisit(meter, async () => {
      await metered(['/usr/bin/git', 'rev-parse', 'HEAD'], {})
      await metered(['ls'], {})
    })
    expect(opOf(meter.finish(), 'build read')?.calls).toEqual({ git: 1 })
  })
})

describe('visit buffer, formatting and reading', () => {
  const sample = (slug: string, at = '2026-12-02T10:00:00.000Z') => ({
    slug,
    at,
    ms: 31_200,
    operations: [
      {
        op: 'PR check' as const,
        ms: 18_400,
        calls: { forge: 6, store: 4 },
        changed: true as const,
      },
      { op: 'build read' as const, ms: 2_100, calls: { store: 2 } },
    ],
  })

  test('the buffer keeps the newest visit per build, at most 32 builds', () => {
    const buffer = new JanitorVisitBuffer()
    expect(buffer.take()).toBeUndefined()
    for (let i = 0; i < 40; i++) buffer.push([sample(`b${i}`)])
    buffer.push([sample('b39', '2026-12-02T11:00:00.000Z')])
    const taken = buffer.take()!
    expect(taken.builds).toHaveLength(32)
    expect(taken.builds[0]).toBe('b8')
    expect(taken.visits.at(-1)!.at).toBe('2026-12-02T11:00:00.000Z')
  })

  test('formatters render the documented lines', () => {
    expect(formatJanitorVisit(sample('a'))).toBe(
      '2026-12-02T10:00:00.000Z 31.2s — PR check 18.4s (forge 6, store 4; changed) · build read 2.1s (store 2)',
    )
    expect(
      formatJanitorPass({
        visits: 4,
        ms: 131_400,
        operations: [
          { op: 'target distance', ms: 40_100, visits: 3, changed: 0, calls: { git: 9 } },
          { op: 'PR check', ms: 62_000, visits: 4, changed: 1, calls: { forge: 18, store: 22 } },
        ],
      }),
    ).toBe(
      '4 visits 131.4s — PR check 62.0s ×4 (forge 18, store 22; changed 1) · target distance 40.1s ×3 (git 9)',
    )
  })

  test('reads the newest samples naming the build with one listing and bounded gets', async () => {
    const store = new MemoryBuildStore()
    await store.ensureRepo('r')
    const put = (content: string, builds: string[]) =>
      store.putRepoArtifact('r', { kind: JANITOR_VISITS_ARTIFACT, content, metadata: { builds } })
    for (let i = 0; i < 7; i++)
      await put(
        JSON.stringify({
          at: '2026-12-02T10:00:00.000Z',
          bounded: true,
          visits: [sample('a', `2026-12-02T10:0${i}:00.000Z`), sample('b')],
        }),
        ['a', 'b'],
      )
    await put('not json', ['a'])
    await put(JSON.stringify({ visits: 'wrong' }), ['a'])
    await put(JSON.stringify({ at: '2026-12-02T10:00:00.000Z', bounded: true, visits: [] }), ['c'])
    let listings = 0
    let gets = 0
    const counted = {
      listRepoArtifacts: (repo: string, kind?: string) => {
        listings++
        return store.listRepoArtifacts(repo, kind)
      },
      getRepoArtifact: (repo: string, kind: string, rev?: number) => {
        gets++
        return store.getRepoArtifact(repo, kind, rev)
      },
    }
    // The five newest deposits naming `a`: two invalid ones are skipped.
    const samples = (await readJanitorVisitSamples(counted, 'r', 'a'))!
    expect(samples.map((visit) => visit.at)).toEqual([
      '2026-12-02T10:06:00.000Z',
      '2026-12-02T10:05:00.000Z',
      '2026-12-02T10:04:00.000Z',
    ])
    expect(listings).toBe(1)
    expect(gets).toBe(5)
    expect(await readJanitorVisitSamples(counted, 'r', 'zzz')).toEqual([])
    expect(
      await readJanitorVisitSamples(
        {
          listRepoArtifacts: async () => {
            throw new Error('unknown kind')
          },
          getRepoArtifact: async () => null,
        },
        'r',
        'a',
      ),
    ).toBeUndefined()
  })
})
