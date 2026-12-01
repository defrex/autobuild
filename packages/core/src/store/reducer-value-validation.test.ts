import { expect, test } from 'bun:test'
import { repositoryReadFactsReducer } from '../kernel/read-facts'
import {
  diagnoseReducerValue,
  projectReducerValue,
  type ReducerValueCatalog,
  validateReducerValue,
} from './reducer-value-validation'

test('diagnostics locate nested, missing, unexpected and non-JSON fields without values', () => {
  const valid = () => repositoryReadFactsReducer.finish(repositoryReadFactsReducer.initial())
  expect(diagnoseReducerValue('repositoryReadFacts', valid())).toBeUndefined()
  for (const [mutate, path] of [
    [
      (value: Record<string, unknown>) => {
        value.settings = { intake: 'secret' }
      },
      '$.settings.intake',
    ],
    [
      (value: Record<string, unknown>) => {
        delete value.settings
      },
      '$.settings',
    ],
    [
      (value: Record<string, unknown>) => {
        value.extra = 'secret'
      },
      '$.extra',
    ],
    [
      (value: Record<string, unknown>) => {
        value.recentRuns = [NaN]
      },
      '$.recentRuns[0]',
    ],
  ] as const) {
    const value = valid() as unknown as Record<string, unknown>
    mutate(value)
    expect(validateReducerValue('repositoryReadFacts', value)).toBe(false)
    const failure = diagnoseReducerValue('repositoryReadFacts', value)
    expect(failure?.path).toBe(path)
    expect(JSON.stringify(failure)).not.toContain('secret')
  }
  expect(diagnoseReducerValue('missing', {})).toEqual({ path: '$', expected: 'known reducer' })
})

test('union diagnostics choose a nested branch deterministically', () => {
  const value = repositoryReadFactsReducer.finish(repositoryReadFactsReducer.initial())
  const event = {
    repo: 'repo',
    seq: 1,
    ts: '2026-10-20T19:00:00.000Z',
    actor: { kind: 'dispatcher' },
    type: 'dispatcher.ticket-source-degraded',
    payload: {
      source: 'linear',
      operation: 'ready-scan',
      cause: 'rate-limited',
      message: 'private',
      resetAt: 42,
    },
  }
  const broken = {
    ...value,
    attention: {
      ...value.attention,
      sources: [
        [
          'linear',
          {
            event,
            deadline: 42,
            dependencyLimited: false,
            requiresRetry: true,
            retryObserved: false,
          },
        ],
      ],
    },
  }
  const first = diagnoseReducerValue('repositoryReadFacts', broken)
  expect(first?.path).toContain('.event.payload.resetAt')
  expect(first).toEqual(diagnoseReducerValue('repositoryReadFacts', broken))
  expect(JSON.stringify(first)).not.toContain('private')
})

test('projection drops unknown properties and keeps every field the shape knows', () => {
  const valid = repositoryReadFactsReducer.finish(repositoryReadFactsReducer.initial())
  expect(projectReducerValue('repositoryReadFacts', valid)).toEqual({ value: valid })
  const newer = {
    ...structuredClone(valid),
    added: { secret: true },
    settings: { ...valid.settings, addedNested: 'secret' },
  }
  const projected = projectReducerValue('repositoryReadFacts', newer)
  expect(projected).toEqual({ value: valid })
  expect(validateReducerValue('repositoryReadFacts', (projected as { value: unknown }).value)).toBe(
    true,
  )
})

test('projection still fails for missing fields, unknown variants and unknown reducers', () => {
  const valid = () =>
    repositoryReadFactsReducer.finish(repositoryReadFactsReducer.initial()) as unknown as Record<
      string,
      unknown
    >
  const missing = valid()
  delete missing.settings
  expect(projectReducerValue('repositoryReadFacts', missing)).toMatchObject({ path: '$.settings' })
  const variant = valid()
  variant.settings = { intake: 'secret' }
  const failure = projectReducerValue('repositoryReadFacts', variant)
  expect(failure).toMatchObject({ path: '$.settings.intake' })
  expect(JSON.stringify(failure)).not.toContain('secret')
  expect(projectReducerValue('missing', {})).toEqual({ path: '$', expected: 'known reducer' })
})

test('projection onto a union picks the member that drops the fewest properties', () => {
  const catalog: ReducerValueCatalog = {
    roots: { pick: { value: 'u' } },
    schemas: {
      u: { kind: 'union', items: ['small', 'large'] },
      small: { kind: 'object', props: { a: { type: 'n', optional: false } } },
      large: {
        kind: 'object',
        props: { a: { type: 'n', optional: false }, b: { type: 'n', optional: false } },
      },
      n: { kind: 'number' },
    },
  }
  expect(projectReducerValue('pick', { a: 1, b: 2, c: 3 }, catalog)).toEqual({
    value: { a: 1, b: 2 },
  })
  expect(projectReducerValue('pick', { a: 1, c: 3 }, catalog)).toEqual({ value: { a: 1 } })
})

/** The projection before the discriminant pre-filter and linear recursion:
 * every member tried, every subtree revalidated. The reference for equivalence. */
function referenceProjection(catalog: ReducerValueCatalog, name: string, value: unknown) {
  type Result =
    | { value: unknown; dropped: number }
    | { path: string; depth: number; expected: string }
  const fail = (result: Result) => 'path' in result
  const key = (path: string, k: string) =>
    /^[A-Za-z_$][\w$]*$/.test(k) ? `${path}.${k}` : `${path}[${JSON.stringify(k)}]`
  const root = catalog.roots[name]!.value
  const valid = (id: string, input: unknown) => {
    const shape = catalog.schemas[id]!
    if (shape.kind === 'literal') return input === shape.value
    if (shape.kind === 'undefined') return input === undefined
    return typeof input === shape.kind
  }
  function project(id: string, input: unknown, path: string, depth: number): Result {
    const shape = catalog.schemas[id]!
    if (
      shape.kind !== 'union' &&
      shape.kind !== 'array' &&
      shape.kind !== 'object' &&
      valid(id, input)
    )
      return { value: input, dropped: 0 }
    const failure = {
      path,
      depth,
      expected: shape.kind === 'literal' ? JSON.stringify(shape.value) : shape.kind,
    }
    if (shape.kind === 'union') {
      let best: Result | undefined
      for (const item of shape.items as string[]) {
        const next = project(item, input, path, depth)
        if (!fail(next)) {
          if (
            !best ||
            fail(best) ||
            (next as { dropped: number }).dropped < (best as { dropped: number }).dropped
          )
            best = next
        } else if (
          !best ||
          (fail(best) && (next as { depth: number }).depth > (best as { depth: number }).depth)
        )
          best = next
      }
      return best ?? failure
    }
    if (shape.kind === 'array' && Array.isArray(input)) {
      const items: unknown[] = []
      let dropped = 0
      for (let i = 0; i < input.length; i++) {
        const next = project(shape.items as string, input[i], `${path}[${i}]`, depth + 1)
        if (fail(next)) return next
        items.push((next as { value: unknown }).value)
        dropped += (next as { dropped: number }).dropped
      }
      return { value: items, dropped }
    }
    if (
      shape.kind === 'object' &&
      input !== null &&
      typeof input === 'object' &&
      !Array.isArray(input)
    ) {
      const record = input as Record<string, unknown>
      const out: Record<string, unknown> = {}
      let dropped = 0
      for (const [k, prop] of Object.entries(shape.props!)) {
        if (!(k in record) && prop.optional) continue
        const next = project(prop.type, record[k], key(path, k), depth + 1)
        if (fail(next)) return next
        if (k in record) out[k] = (next as { value: unknown }).value
        dropped += (next as { dropped: number }).dropped
      }
      for (const k of Object.keys(record).sort()) {
        if (Object.hasOwn(shape.props!, k)) continue
        if (!shape.index) {
          dropped++
          continue
        }
        const next = project(shape.index, record[k], key(path, k), depth + 1)
        if (fail(next)) return next
        out[k] = (next as { value: unknown }).value
        dropped += (next as { dropped: number }).dropped
      }
      return { value: out, dropped }
    }
    return failure
  }
  const result = project(root, value, '$', 0)
  return 'path' in result
    ? { path: result.path, expected: result.expected }
    : { value: result.value }
}

test('the union pre-filter keeps projection results and failure diagnostics unchanged', () => {
  const lit = (value: string) => ({ kind: 'literal', value })
  const obj = (props: Record<string, [string, boolean]>, index?: string) => ({
    kind: 'object',
    props: Object.fromEntries(
      Object.entries(props).map(([k, [type, optional]]) => [k, { type, optional }]),
    ),
    ...(index ? { index } : {}),
  })
  const catalog: ReducerValueCatalog = {
    roots: { root: { value: 'list' } },
    schemas: {
      list: { kind: 'array', items: 'item' },
      item: { kind: 'union', items: ['a', 'b', 'loose', 'state', 'none'] },
      a: obj({ type: ['ta', false], n: ['num', false], at: ['ab', true] }),
      b: obj({ type: ['tb', false], s: ['str', false] }, 'num'),
      // An optional discriminant never excludes a member.
      loose: obj({ type: ['ta-or-none', true], m: ['num', false] }),
      state: { kind: 'union', items: ['one', 'two'] },
      ab: { kind: 'union', items: ['ta', 'tb', 'none'] },
      'ta-or-none': { kind: 'union', items: ['ta', 'none'] },
      ta: lit('a'),
      tb: lit('b'),
      one: lit('one'),
      two: lit('two'),
      none: { kind: 'undefined' },
      num: { kind: 'number' },
      str: { kind: 'string' },
    },
  }
  const values: unknown[] = [
    { type: 'a', n: 1 },
    { type: 'a', n: 1, extra: true },
    { type: 'a', n: 'x' },
    { type: 'a', n: 1, at: 'c' },
    { type: 'b', s: 'x', k: 2 },
    { type: 'b', s: 'x', k: 'bad' },
    { type: 'c', n: 1 },
    { n: 1 },
    { m: 1, extra: 1 },
    { type: 'a', m: 1 },
    'one',
    'three',
    undefined,
    null,
    [1],
  ]
  for (const item of values)
    for (const value of [[item], [{ type: 'a', n: 1 }, item]])
      expect(projectReducerValue('root', value, catalog)).toEqual(
        referenceProjection(catalog, 'root', value),
      )
})
