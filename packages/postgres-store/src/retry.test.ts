import { describe, expect, test } from 'bun:test'
import { SQL } from 'bun'
import { attemptExec, isPlanChangeError, PlanInvalidations, statementKey } from './retry'

describe('isPlanChangeError', () => {
  test('accepts a 0A000 cached-plan result-type error', () => {
    const error = new SQL.PostgresError('cached plan must not change result type', {
      code: 'ERR_POSTGRES_SERVER_ERROR',
      errno: '0A000',
      file: 'plancache.c',
      routine: 'RevalidateCachedQuery',
    })
    expect(isPlanChangeError(error)).toBe(true)
  })

  test('rejects the same errno with an unrelated message', () => {
    const error = new SQL.PostgresError('feature not supported', {
      code: 'ERR_POSTGRES_SERVER_ERROR',
      errno: '0A000',
    })
    expect(isPlanChangeError(error)).toBe(false)
  })

  test('rejects other PostgreSQL errnos', () => {
    for (const errno of ['42P01', '26000', '23505']) {
      const error = new SQL.PostgresError('some other failure', {
        code: 'ERR_POSTGRES_SERVER_ERROR',
        errno,
      })
      expect(isPlanChangeError(error)).toBe(false)
    }
  })

  test('rejects plain errors and non-objects', () => {
    expect(isPlanChangeError(new Error('cached plan must not change result type'))).toBe(false)
    expect(isPlanChangeError('cached plan must not change result type')).toBe(false)
    expect(isPlanChangeError(null)).toBe(false)
    expect(isPlanChangeError(undefined)).toBe(false)
  })
})

describe('PlanInvalidations', () => {
  test('starts unpoisoned and hands out a fresh marker per invalidation', () => {
    const plans = new PlanInvalidations()
    expect(plans.markerFor('SELECT * FROM builds')).toBe('')
    const first = plans.invalidate('SELECT * FROM builds')
    expect(first).toMatch(/^ \/\*ab-plan-retry-s\d+-\d+\*\/$/)
    // Memoized: later executions of the same text skip the poisoned plan.
    expect(plans.markerFor('SELECT * FROM builds')).toBe(first)
    // A second invalidation of the same text (the next migration) yields a
    // different, never-before-prepared marker.
    const second = plans.invalidate('SELECT * FROM builds')
    expect(second).not.toBe(first)
    expect(plans.markerFor('SELECT * FROM builds')).toBe(second)
    // Other texts are unaffected.
    expect(plans.markerFor('SELECT * FROM streams')).toBe('')
  })

  test('markers from different store instances never collide', () => {
    const a = new PlanInvalidations().invalidate('SELECT 1')
    const b = new PlanInvalidations().invalidate('SELECT 1')
    // Two stores sharing a pool must not reuse each other's prepared
    // statement names: a stale variant poisoned by a later migration would
    // otherwise fail the fresh store's retry.
    expect(a).not.toBe(b)
  })
})

describe('attemptExec', () => {
  interface Call {
    strings: TemplateStringsArray
    values: unknown[]
  }

  const recordingConn = () => {
    const calls: Call[] = []
    const unsafeCalls: { text: string; params?: unknown[] }[] = []
    const arrayCalls: { values: unknown[]; type: unknown }[] = []
    const conn = ((strings: TemplateStringsArray, ...values: unknown[]) => {
      calls.push({ strings, values })
      return Promise.resolve([])
    }) as unknown as SQL
    ;(conn as { unsafe: unknown }).unsafe = (text: string, params?: unknown[]) => {
      unsafeCalls.push({ text, params })
      return Promise.resolve([])
    }
    ;(conn as { array: unknown }).array = (values: unknown[], type?: unknown) => {
      arrayCalls.push({ values, type })
      return { values, arrayType: type }
    }
    return { conn, calls, unsafeCalls, arrayCalls }
  }

  test('unpoisoned texts forward the template array untouched', async () => {
    const { conn, calls } = recordingConn()
    const { exec } = attemptExec(conn, new PlanInvalidations())
    await exec`SELECT * FROM builds WHERE slug = ${'x'}`
    expect(calls).toHaveLength(1)
    expect(calls[0]?.values).toEqual(['x'])
    // Identity, not equality: the original template object goes through
    // byte-identically, preserving Bun's prepared-statement behavior.
    expect(calls[0]?.strings[0]).toBe('SELECT * FROM builds WHERE slug = ')
    expect(calls[0]?.strings.raw?.[0]).toBe('SELECT * FROM builds WHERE slug = ')
  })

  test('poisoned texts carry the memoized marker on the last raw part, preserving raw', async () => {
    const { conn, calls } = recordingConn()
    const plans = new PlanInvalidations()
    const statement = (exec: ReturnType<typeof attemptExec>['exec']) =>
      exec`SELECT * FROM builds WHERE slug = ${'x'}`
    await statement(attemptExec(conn, plans).exec)
    expect(calls).toHaveLength(1)
    const marker = plans.invalidate(statementKey(calls[0]!.strings))

    // The next execution skips the poisoned plan: same values, marked text.
    await statement(attemptExec(conn, plans).exec)
    expect(calls).toHaveLength(2)
    const strings = calls[1]!.strings
    expect(Array.isArray(strings)).toBe(true)
    const descriptor = Object.getOwnPropertyDescriptor(strings, 'raw')
    expect(descriptor).toBeDefined()
    expect(descriptor!.enumerable).toBe(false)
    expect(strings.raw).toBe(strings)
    expect(strings[strings.length - 1]).toBe(marker)
    expect(strings.raw[strings.raw.length - 1]).toBe(marker)
    expect(strings[0]).toBe('SELECT * FROM builds WHERE slug = ')
    expect(calls[1]?.values).toEqual(['x'])
  })

  test('exec.array forwards to the target and passes the built parameter through untouched', async () => {
    const { conn, calls, arrayCalls } = recordingConn()
    const { exec } = attemptExec(conn, new PlanInvalidations())

    const built = exec.array(['a', 'b'], 'text')
    expect(arrayCalls).toEqual([{ values: ['a', 'b'], type: 'text' }])

    // The built parameter flows into the tagged template as an ordinary
    // value — the `array` path adds no marking of its own (it builds a
    // parameter, not a statement), so the template's raw parts go through
    // untouched.
    const { exec: exec2 } = attemptExec(conn, new PlanInvalidations())
    await exec2`SELECT * FROM ab_tickets WHERE labels @> ${built}`
    expect(calls).toHaveLength(1)
    expect(calls[0]?.values).toEqual([built])
    expect(calls[0]?.strings?.raw?.[0]).toBe('SELECT * FROM ab_tickets WHERE labels @> ')
  })

  test('unsafe text gains the marker only once poisoned; params pass through', async () => {
    const { conn, unsafeCalls } = recordingConn()
    const plans = new PlanInvalidations()
    await attemptExec(conn, plans).exec.unsafe('SELECT * FROM t WHERE repo = $1', ['acme'])
    expect(unsafeCalls[0]).toEqual({ text: 'SELECT * FROM t WHERE repo = $1', params: ['acme'] })

    plans.invalidate('SELECT * FROM t WHERE repo = $1')
    await attemptExec(conn, plans).exec.unsafe('SELECT * FROM t WHERE repo = $1', ['acme'])
    expect(unsafeCalls[1]?.text).toMatch(
      /^SELECT \* FROM t WHERE repo = \$1 \/\*ab-plan-retry-s\d+-\d+\*\/$/,
    )
    expect(unsafeCalls[1]?.params).toEqual(['acme'])
  })

  test('inFlight attributes the failing statement and clears after success', async () => {
    const boom = new SQL.PostgresError('cached plan must not change result type', {
      code: 'ERR_POSTGRES_SERVER_ERROR',
      errno: '0A000',
    })
    const gate = new Promise<never>(() => {})
    let mode: 'gate' | 'boom' | 'ok' = 'ok'
    const conn = (() => {
      if (mode === 'gate') return gate
      if (mode === 'boom') return Promise.reject(boom)
      return Promise.resolve([])
    }) as unknown as SQL
    ;(conn as { unsafe: unknown }).unsafe = () => Promise.resolve([])
    const attempt = attemptExec(conn, new PlanInvalidations())

    // In flight while the statement is pending.
    mode = 'gate'
    void attempt.exec`SELECT * FROM builds`
    expect(attempt.inFlight).toBe('SELECT * FROM builds')

    // Still attributed after a rejection — that is what the runner's catch
    // reads to decide which text to invalidate.
    mode = 'boom'
    await attempt.exec`SELECT * FROM streams`.catch(() => {})
    expect(attempt.inFlight).toBe('SELECT * FROM streams')

    // Cleared once a statement resolves cleanly.
    mode = 'ok'
    await attempt.exec`SELECT 1`
    expect(attempt.inFlight).toBeNull()
  })

  test('retry mode freshly mints and memoizes a marker for every statement', async () => {
    const { conn, calls } = recordingConn()
    const plans = new PlanInvalidations()
    // Poison two texts before the retry (earlier migrations' variants, all
    // themselves stale now); a third text was never poisoned at all.
    const stale = plans.invalidate('SELECT * FROM builds')
    plans.invalidate('SELECT * FROM sessions')

    const retry = attemptExec(conn, plans, true)
    await retry.exec`SELECT * FROM builds`
    await retry.exec`SELECT * FROM streams`
    await retry.exec`SELECT * FROM sessions`

    expect(calls).toHaveLength(3)
    for (const { strings } of calls) {
      expect(Array.isArray(strings)).toBe(true)
      const descriptor = Object.getOwnPropertyDescriptor(strings, 'raw')
      expect(descriptor).toBeDefined()
      expect(descriptor!.enumerable).toBe(false)
      expect(strings.raw).toBe(strings)
      const key = statementKey(strings).replace(/ \/\*ab-plan-retry-s\d+-\d+\*\/$/, '')
      expect(strings[strings.length - 1]).toBe(key + plans.markerFor(key))
      expect(strings.raw[strings.raw.length - 1]).toBe(strings[strings.length - 1])
    }
    // No memoized marker is reused — each was minted before the migration
    // that triggered this retry, so its plan is poisoned too; fresh
    // variants are minted and memoized instead.
    expect(String(calls[0]?.strings?.raw?.[0])).toBe(
      `SELECT * FROM builds${plans.markerFor('SELECT * FROM builds')}`,
    )
    expect(plans.markerFor('SELECT * FROM builds')).not.toBe(stale)
    expect(String(calls[1]?.strings?.raw?.[0])).toBe(
      `SELECT * FROM streams${plans.markerFor('SELECT * FROM streams')}`,
    )
    // Every fresh variant is memoized, so later normal-path executions skip
    // the poisoned plans entirely.
    for (const text of [
      'SELECT * FROM builds',
      'SELECT * FROM streams',
      'SELECT * FROM sessions',
    ]) {
      expect(plans.markerFor(text)).toMatch(/^ \/\*ab-plan-retry-s\d+-\d+\*\/$/)
    }
  })

  test('retry mode marks unsafe texts the same way', async () => {
    const { conn, unsafeCalls } = recordingConn()
    const plans = new PlanInvalidations()
    await attemptExec(conn, plans, true).exec.unsafe('SELECT * FROM streams WHERE id = $1', [
      'st_x',
    ])
    expect(unsafeCalls[0]?.text).toBe(
      `SELECT * FROM streams WHERE id = $1${plans.markerFor('SELECT * FROM streams WHERE id = $1')}`,
    )
  })

  test('outside retry mode a memoized marker is reused, never re-minted', async () => {
    const { conn, calls } = recordingConn()
    const plans = new PlanInvalidations()
    const marker = plans.invalidate('SELECT * FROM builds')
    await attemptExec(conn, plans).exec`SELECT * FROM builds`
    expect(plans.markerFor('SELECT * FROM builds')).toBe(marker)
    expect(String(calls[0]?.strings?.raw?.[0])).toBe(`SELECT * FROM builds${marker}`)
  })
})

test('hosted retries reacquire generation per transaction attempt; reads never acquire it', async () => {
  const { AsyncLocalStorage } = await import('node:async_hooks')
  const outsideRequest = AsyncLocalStorage.snapshot()
  const { PlanRetryRunner } = await import('./retry')
  const { withHostedProjectContext, rememberProjectGeneration } = await import('./request-context')
  const { admitHostedRequest } = await import('./project-lifecycle')
  let boundaries = 0
  let attempts = 0
  let poisoned = true
  const pool = (() => {
    throw new Error('pool query forbidden')
  }) as unknown as SQL
  pool.begin = (async (body: (tx: SQL) => Promise<unknown>) => {
    attempts++
    const tx = (async (parts: TemplateStringsArray) => {
      const text = parts.join('')
      if (/FROM project_generations/.test(text)) {
        boundaries++
        return [{ generation: 'g' }]
      }
      if (poisoned) {
        poisoned = false
        throw new SQL.PostgresError('cached plan must not change result type', {
          code: 'ERR_POSTGRES_SERVER_ERROR',
          errno: '0A000',
        })
      }
      return []
    }) as unknown as SQL
    // Simulate a transaction pool that dispatches outside the caller's ALS.
    return outsideRequest(() => body(tx))
  }) as SQL['begin']
  const runner = new PlanRetryRunner()
  await withHostedProjectContext(async () => {
    rememberProjectGeneration('repo', 'g')
    await runner.tx(pool, async (q) => {
      await q`UPDATE data SET value = 1`
    })
    expect(attempts).toBe(2)
    expect(boundaries).toBe(2)
    await runner.run(pool, async (q) => {
      await q`SELECT value FROM data`
    })
    expect(boundaries).toBe(2)
  })
  // A helper reusing the same raw transaction identity cannot multiply checks.
  await pool.begin(async (tx) => {
    await withHostedProjectContext(async () => {
      rememberProjectGeneration('repo', 'g')
      await admitHostedRequest(tx as SQL)
      await admitHostedRequest(tx as SQL)
    })
  })
  expect(boundaries).toBe(3)
})

test('ticket listings and the triage count have a fixed statement budget regardless of cardinality', async () => {
  const { ticketListReadBudget } = await import('@defrex/autobuild/testing')
  const { PostgresTicketSource } = await import('./tickets')
  const { PlanRetryRunner } = await import('./retry')
  const lifecycle = { triage: 'Inbox', ready: 'Ready', doing: 'Doing', done: 'Done' }
  // The ready listing orders urgent first inside its one listing statement.
  let urgentOrdered = 0
  await ticketListReadBudget(
    (size, targets) => {
      let statements = 0
      const execute = async (query: string): Promise<Record<string, unknown>[]> => {
        statements++
        if (query.includes('SELECT name FROM ab_ticket_states'))
          return Object.values(lifecycle).map((name) => ({ name }))
        if (query.includes('SELECT s.name'))
          return Object.values(lifecycle).map((name) => ({ name, about: null, tickets: size }))
        if (query.includes('count(*)::text AS total')) return [{ total: String(size) }]
        // The bounded triage count reads only the maintained per-state totals.
        if (query.includes('FROM ab_ticket_state_counts'))
          return [{ state: 'Inbox', tickets: size }]
        if (
          query.includes('AS blockers') &&
          /ORDER BY (?:CASE priority .* END, )?created_at/.test(query)
        ) {
          if (
            query.includes(
              "ORDER BY CASE priority WHEN 'urgent' THEN 0 WHEN 'high' THEN 1 WHEN 'normal' THEN 2 ELSE 3 END, created_at, id",
            )
          )
            urgentOrdered++
          return Array.from({ length: size }, (_, i) => ({
            id: `storage-${i}`,
            readable_id: `AUT-${i + 1}`,
            revision: '1',
            title: String(i),
            body: 'Body',
            state: 'Ready',
            labels: [],
            blockers: [],
            // Text form exercises the driver's unparsed jsonb path.
            issue_links: i % 2 === 0 ? '[{"issue":1,"intent":"closes"}]' : '[]',
            priority: i % 3 === 0 ? 'urgent' : 'normal',
            target_id: targets === 'none' ? null : `target-${targets === 'shared' ? 0 : i}`,
            ...(query.includes('AS target_readable_id')
              ? {
                  target_readable_id:
                    targets === 'none' ? null : `AUT-${1000 + (targets === 'shared' ? 0 : i)}`,
                }
              : {}),
          }))
        }
        throw new Error(`Unexpected listing statement: ${query}`)
      }
      const q = Object.assign((parts: TemplateStringsArray) => execute(parts.join('?')), {
        unsafe: (query: string) => execute(query),
        array: (values: unknown[]) => values,
      }) as unknown as import('./retry').Exec
      class RecordingRunner extends PlanRetryRunner {
        override tx<T>(_pool: SQL, body: (q: import('./retry').Exec) => Promise<T>): Promise<T> {
          return body(q)
        }
      }
      return {
        source: new PostgresTicketSource(
          {} as SQL,
          { repo: 'budget', teamKey: 'AUT', lifecycle },
          lifecycle,
          new RecordingRunner(),
        ),
        reset: () => {
          statements = 0
        },
        statements: () => statements,
      }
    },
    { triageState: 'Inbox' },
  )
  expect(urgentOrdered).toBeGreaterThan(0)
})

test('placement synchronization has a fixed idle query budget across fresh adapters and long journals', async () => {
  const { PlanRetryRunner } = await import('./retry')
  const { PostgresBuildStore } = await import('./store')
  const { MemoryBlobStore } = await import('@defrex/autobuild/plugin-sdk')
  const { resolveReducerValue } = await import('@defrex/autobuild/store-adapter')
  const repo = 'https://github.com/acme/placement-budget'
  const { identity, reducer } = resolveReducerValue(
    { kind: 'repo', repo },
    { reducer: 'dispatchPlacement' },
  )
  const totals: number[] = []
  for (const length of [100, 100_000]) {
    let statements = 0
    const q = (async (parts: TemplateStringsArray) => {
      statements++
      const query = parts.join('?')
      if (query.includes('FROM project_generations'))
        return [{ generation: 'g', registration: '1' }]
      if (query.includes('INSERT INTO repo_streams')) return []
      if (query.includes('FROM repo_streams')) return [{}]
      if (query.includes('COALESCE(MAX(seq),0)')) return [{ seq: length }]
      if (query.includes('FROM reducer_snapshots'))
        return [
          {
            version: reducer.version,
            cursor: length,
            state: { identity, acc: { placement: { hosted: false } } },
          },
        ]
      // Any event-row read, project enumeration, or idle publication is a failure.
      throw new Error(`Unexpected placement query: ${query}`)
    }) as unknown as import('./retry').Exec
    class RecordingRunner extends PlanRetryRunner {
      override tx<T>(_pool: SQL, body: (q: import('./retry').Exec) => Promise<T>): Promise<T> {
        return body(q)
      }
    }
    for (let i = 0; i < 5; i++) {
      const fresh = new PostgresBuildStore(q as unknown as SQL, { blobs: new MemoryBlobStore() })
      Reflect.set(fresh, 'retry', new RecordingRunner())
      expect(await fresh.syncDispatchPlacement(repo, { hosted: false })).toEqual({
        status: 'known',
        placement: { hosted: false },
      })
    }
    expect(statements).toBeLessThanOrEqual(40)
    totals.push(statements)
  }
  expect(totals[0]).toBe(totals[1])
})
