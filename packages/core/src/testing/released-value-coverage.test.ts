import { expect, test } from 'bun:test'
import type { ReducerValueCatalog } from '../store/reducer-value-validation'
import { projectReleasedValue } from '../store/remote/compatibility'
import { policyBySite, type ReleasedValuePolicy } from '../store/remote/released-value-policy'
import { populatedSamples, siteOf, sweepReleasedValues } from './released-value-coverage'

const lit = (value: string) => ({ kind: 'literal', value })
const obj = (props: Record<string, [string, boolean]>, index?: string) => ({
  kind: 'object',
  props: Object.fromEntries(
    Object.entries(props).map(([key, [type, optional]]) => [key, { type, optional }]),
  ),
  ...(index ? { index } : {}),
})
/** A canonical catalog and an older release: the release predates the `new`
 * event, the `failed` state and the `m2` mode. */
function catalogs(): { current: ReducerValueCatalog; release: ReducerValueCatalog } {
  const shared = {
    evA: obj({ type: ['ta', false] }),
    evNew: obj({ type: ['tnew', false] }),
    ta: lit('a'),
    tnew: lit('new'),
    items: { kind: 'array', items: 'item' },
    item: obj({ state: ['state', false] }),
    tags: obj({}, 'mode'),
    m1: lit('m1'),
    m2: lit('m2'),
    live: lit('live'),
    stopped: lit('stopped'),
    failed: lit('failed'),
    note: { kind: 'union', items: ['str', 'none'] },
    c1: lit('c1'),
    c2: lit('c2'),
    str: { kind: 'string' },
    none: { kind: 'undefined' },
    tree: obj({ children: ['trees', true] }),
    trees: { kind: 'array', items: 'tree' },
    root: obj({
      event: ['ev', false],
      items: ['items', false],
      tags: ['tags', false],
      note: ['note', true],
      tree: ['tree', true],
      cause: ['cause', true],
    }),
  }
  return {
    current: {
      roots: { r: { value: 'root' } },
      schemas: {
        ...shared,
        ev: { kind: 'union', items: ['evA', 'evNew'] },
        state: { kind: 'union', items: ['live', 'stopped', 'failed'] },
        mode: { kind: 'union', items: ['m1', 'm2'] },
        cause: { kind: 'union', items: ['c2', 'c1', 'none'] },
      },
    },
    release: {
      roots: { r: { value: 'root' } },
      schemas: {
        ...shared,
        ev: { kind: 'union', items: ['evA'] },
        state: { kind: 'union', items: ['live', 'stopped'] },
        mode: { kind: 'union', items: ['m1'] },
        cause: { kind: 'union', items: ['c1', 'none'] },
      },
    },
  }
}

test('populated samples place every variant, keep the base fully populated and terminate on cycles', () => {
  const { current } = catalogs()
  const samples = populatedSamples(current, 'root') as Record<string, unknown>[]
  const text = JSON.stringify(samples)
  for (const variant of ['"a"', '"new"', '"live"', '"stopped"', '"failed"', '"m1"', '"m2"'])
    expect(text).toContain(variant)
  // Every state appears as an array element, every mode as a record entry.
  for (const state of ['live', 'stopped', 'failed'])
    expect(
      samples.some((sample) => JSON.stringify(sample.items) === `[{"state":"${state}"}]`),
    ).toBe(true)
  expect(samples.some((sample) => JSON.stringify(sample.tags) === '{"k0":"m2"}')).toBe(true)
  expect(Object.keys(samples[0]!).sort()).toEqual([
    'cause',
    'event',
    'items',
    'note',
    'tags',
    'tree',
  ])
  expect(samples[0]!.tree).toEqual({ children: [] })
})

test('diagnostic paths normalize to policy sites', () => {
  const { current } = catalogs()
  expect(siteOf(current, 'r', '$.items[3].state')).toBe('$.items[].state')
  expect(siteOf(current, 'r', '$.tags.k0')).toBe('$.tags[*]')
  expect(siteOf(current, 'r', '$.tags["a b"]')).toBe('$.tags[*]')
  expect(siteOf(current, 'r', '$.event.type')).toBe('$.event.type')
})

test('the sweep applies declared maps, repairs refuse sites and reports undeclared widened literals behind them', () => {
  const { current, release } = catalogs()
  const policy: ReleasedValuePolicy[] = [
    { kind: 'map', sites: ['r:$.items[].state'], map: { failed: 'stopped' }, reason: 'test' },
    { kind: 'refuse', sites: ['r:$.event'], reason: 'test' },
    { kind: 'omit', sites: ['r:$.cause'], values: ['c2'], reason: 'test' },
  ]
  const sweep = (declared: ReleasedValuePolicy[]) =>
    sweepReleasedValues({
      current,
      contract: release,
      release: '0.1.0',
      reducers: ['r'],
      policy: declared,
      serve: (reducer, value) => {
        const result = projectReleasedValue(
          reducer,
          value,
          release,
          policyBySite(declared),
          current,
        )
        return 'path' in result ? value : result.value
      },
    })
  const declared = sweep(policy)
  // The only sample carrying `m2` also carries the refused `new` event first:
  // without the repair, the refuse site would mask the undeclared record entry.
  expect(declared.failures).toEqual(['r $.tags[*] "m1" 0.1.0'])
  expect([...declared.exercised].sort()).toEqual(['r:$.cause', 'r:$.event', 'r:$.items[].state'])
  expect(sweep([]).failures).toEqual([
    'r $.cause "c1" 0.1.0',
    'r $.event.type "a" 0.1.0',
    'r $.items[].state "live" 0.1.0',
  ])
})
