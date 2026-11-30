import { describe, expect, test } from 'bun:test'
import type { SQL } from 'bun'
import {
  createPostgresPoolRegistry,
  DEFAULT_POSTGRES_POOL_MAX,
  isPostgresSaturationError,
  resolvePostgresPoolMax,
} from './pool'

interface FakePool {
  sql: SQL
  url: string
  max: number
  calls: unknown[][]
  closes: number
}

function fakeRegistry() {
  const opened: FakePool[] = []
  const registry = createPostgresPoolRegistry((url, { max }) => {
    const pool: FakePool = { url, max, calls: [], closes: 0, sql: undefined as unknown as SQL }
    const fn = Object.assign(
      (...args: unknown[]) => {
        pool.calls.push(['query', ...args])
        return Promise.resolve([{ ok: true }])
      },
      {
        begin: (body: (tx: unknown) => unknown) => {
          pool.calls.push(['begin'])
          return Promise.resolve(body(fn))
        },
        unsafe: (text: string) => {
          pool.calls.push(['unsafe', text])
          return Promise.resolve([])
        },
        close: () => {
          pool.closes += 1
          return Promise.resolve()
        },
      },
    )
    pool.sql = fn as unknown as SQL
    opened.push(pool)
    return pool.sql
  })
  return { registry, opened }
}

describe('shared Postgres pool registry', () => {
  test('one capped pool per URL, shared by every lease, forwarding queries', async () => {
    const { registry, opened } = fakeRegistry()
    const a = registry.acquire('postgres://one', {})
    const b = registry.acquire('postgres://one', { AB_POSTGRES_POOL_MAX: '9' })
    const c = registry.acquire('postgres://two', { AB_POSTGRES_POOL_MAX: '3' })
    expect(opened.map((pool) => [pool.url, pool.max])).toEqual([
      ['postgres://one', DEFAULT_POSTGRES_POOL_MAX],
      ['postgres://two', 3],
    ])
    expect(registry.stats().pools.map((pool) => pool.leases)).toEqual([2, 1])

    await a`SELECT ${1}`
    await b.begin(async (tx) => tx`SELECT 2`)
    await b.unsafe('SELECT 3')
    expect(opened[0]!.calls.map((call) => call[0])).toEqual(['query', 'begin', 'query', 'unsafe'])
    await c.close()
  })

  test('closing a lease releases only that lease; the last release closes the pool', async () => {
    const { registry, opened } = fakeRegistry()
    const a = registry.acquire('postgres://one', {})
    const b = registry.acquire('postgres://one', {})
    await a.close()
    await a.close()
    expect(opened[0]!.closes).toBe(0)
    expect(registry.stats().pools[0]!.leases).toBe(1)
    await b`SELECT 1`
    await b.end()
    expect(opened[0]!.closes).toBe(1)
    expect(registry.stats().pools).toEqual([])

    const again = registry.acquire('postgres://one', {})
    expect(registry.stats().opens).toBe(2)
    await again.close()
  })

  test('closeAll closes pools despite outstanding leases and is idempotent', async () => {
    const { registry, opened } = fakeRegistry()
    const lease = registry.acquire('postgres://one', {})
    registry.acquire('postgres://two', {})
    await registry.closeAll()
    await registry.closeAll()
    await lease.close()
    expect(opened.map((pool) => pool.closes)).toEqual([1, 1])
    expect(registry.stats().pools).toEqual([])
  })

  test('the cap is a positive integer from AB_POSTGRES_POOL_MAX', () => {
    expect(resolvePostgresPoolMax({})).toBe(5)
    expect(resolvePostgresPoolMax({ AB_POSTGRES_POOL_MAX: ' ' })).toBe(5)
    expect(resolvePostgresPoolMax({ AB_POSTGRES_POOL_MAX: '3' })).toBe(3)
    for (const value of ['0', '-1', 'abc', '1.5']) {
      expect(() => resolvePostgresPoolMax({ AB_POSTGRES_POOL_MAX: value })).toThrow(
        'AB_POSTGRES_POOL_MAX must be a positive integer',
      )
    }
  })
})

describe('Postgres saturation classification', () => {
  const bun53300 = Object.assign(
    new Error('remaining connection slots are reserved for roles with the SUPERUSER attribute'),
    { name: 'PostgresError', code: 'ERR_POSTGRES_SERVER_ERROR', errno: '53300' },
  )

  test('recognizes Bun, pg and pool-acquisition saturation, directly or as a cause', () => {
    expect(isPostgresSaturationError(bun53300)).toBe(true)
    expect(isPostgresSaturationError(Object.assign(new Error('x'), { code: '53300' }))).toBe(true)
    expect(
      isPostgresSaturationError(
        Object.assign(new Error('timeout'), { code: 'ERR_POSTGRES_CONNECTION_TIMEOUT' }),
      ),
    ).toBe(true)
    expect(isPostgresSaturationError(new Error('wrapped', { cause: bun53300 }))).toBe(true)
    expect(isPostgresSaturationError(new Error('sorry, too many clients already'))).toBe(true)
  })

  test('leaves other failures alone and terminates on cyclic causes', () => {
    const cyclic: Error & { cause?: unknown } = new Error('loop')
    cyclic.cause = cyclic
    for (const error of [
      Object.assign(new Error('duplicate'), { errno: '23505' }),
      new Error('boom'),
      undefined,
      'remaining connection slots are reserved',
      cyclic,
    ]) {
      expect(isPostgresSaturationError(error)).toBe(false)
    }
  })
})
