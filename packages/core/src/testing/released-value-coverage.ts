/** Populated-value coverage for released reducer contracts (test-only).
 *
 * `populatedSamples` generates, from a finished-value catalog, a sparse set of
 * values that together place every union member at every site, including as a
 * nested array element and record entry. `sweepReleasedValues` puts each sample
 * through the server's released-client adaptation and the release's own reader
 * projection, and reports every failure that the released-value policy does not
 * declare. Not exported from the package barrel. */
import {
  projectReducerValue,
  projectsOnto,
  type ReducerValueCatalog,
} from '../store/reducer-value-validation'
import { projectReleasedValue } from '../store/remote/compatibility'
import { policyBySite, type ReleasedValuePolicy } from '../store/remote/released-value-policy'

const sampleCaches = new WeakMap<ReducerValueCatalog, Map<string, unknown[]>>()
const IN_PROGRESS: unknown[] = []
const size = (value: unknown) => (value === undefined ? 0 : JSON.stringify(value).length)

/** Memoized sparse packed samples of schema `id`. Every union member reachable
 * from `id` appears in some sample; element 0 (the base) keeps every optional
 * property and gives every array one element. A cycle yields no samples. */
export function populatedSamples(catalog: ReducerValueCatalog, id: string): unknown[] {
  let cache = sampleCaches.get(catalog)
  if (!cache) {
    cache = new Map()
    sampleCaches.set(catalog, cache)
  }
  const cached = cache.get(id)
  if (cached) return cached
  cache.set(id, IN_PROGRESS)
  const samples = generate(catalog, id)
  cache.set(id, samples)
  return samples
}

function generate(catalog: ReducerValueCatalog, id: string): unknown[] {
  const shape = catalog.schemas[id]!
  switch (shape.kind) {
    case 'literal':
      return [shape.value]
    case 'string':
      return ['x']
    case 'number':
      return [1]
    case 'boolean':
      return [true]
    case 'json':
      return [{}]
    case 'undefined':
      return [undefined]
    case 'union': {
      const items = shape.items as string[]
      const defined = items.filter((item) => catalog.schemas[item]!.kind !== 'undefined')
      const samples = defined.flatMap((item) => populatedSamples(catalog, item))
      return defined.length < items.length ? [...samples, undefined] : samples
    }
    case 'array': {
      const items = populatedSamples(catalog, shape.items as string)
      return items.length ? items.map((item) => [item]) : [[]]
    }
    case 'object': {
      const props = Object.entries(shape.props ?? {}).map(([key, prop]) => ({
        key,
        optional: prop.optional,
        samples: populatedSamples(catalog, prop.type),
      }))
      if (shape.index)
        props.push({ key: 'k0', optional: true, samples: populatedSamples(catalog, shape.index) })
      if (props.some((prop) => !prop.optional && !prop.samples.length)) return []
      const smallest = props.map((prop) =>
        prop.samples.reduce<unknown>(
          (best, next) => (size(next) < size(best) ? next : best),
          prop.samples[0],
        ),
      )
      const width = Math.max(1, ...props.map((prop) => prop.samples.length))
      const out: unknown[] = []
      for (let i = 0; i < width; i++) {
        const value: Record<string, unknown> = {}
        props.forEach((prop, p) => {
          if (i < prop.samples.length) value[prop.key] = prop.samples[i]
          else if (!prop.optional) value[prop.key] = smallest[p]
        })
        out.push(value)
      }
      return out
    }
    default:
      return []
  }
}

type Segment = { kind: 'prop'; key: string } | { kind: 'index'; at: number }
function segments(concrete: string): Segment[] {
  if (!concrete.startsWith('$')) throw new Error(`not a diagnostic path: ${concrete}`)
  const out: Segment[] = []
  const pattern = /\.([A-Za-z_$][\w$]*)|\[(\d+)\]|\[("(?:[^"\\]|\\.)*")\]/y
  pattern.lastIndex = 1
  while (pattern.lastIndex < concrete.length) {
    const match = pattern.exec(concrete)
    if (!match) throw new Error(`not a diagnostic path: ${concrete}`)
    if (match[1] !== undefined) out.push({ kind: 'prop', key: match[1] })
    else if (match[2] !== undefined) out.push({ kind: 'index', at: Number(match[2]) })
    else out.push({ kind: 'prop', key: JSON.parse(match[3]!) as string })
  }
  return out
}

function expand(catalog: ReducerValueCatalog, ids: Iterable<string>): string[] {
  const out = new Set<string>()
  const visit = (id: string) => {
    const shape = catalog.schemas[id]!
    if (shape.kind === 'union') for (const item of shape.items as string[]) visit(item)
    else out.add(id)
  }
  for (const id of ids) visit(id)
  return [...out]
}

/** Normalize a diagnostic path (`$.a[3].b["k"]`) to the policy site form,
 * using the catalog to tell record keys (`[*]`) from properties (`.prop`). */
export function siteOf(catalog: ReducerValueCatalog, reducer: string, concrete: string): string {
  let ids = [catalog.roots[reducer]!.value]
  let site = '$'
  for (const segment of segments(concrete)) {
    const members = expand(catalog, ids)
    if (segment.kind === 'index') {
      site += '[]'
      ids = members.flatMap((id) => {
        const shape = catalog.schemas[id]!
        return shape.kind === 'array' ? [shape.items as string] : []
      })
      continue
    }
    const declared = members.flatMap((id) => {
      const prop = catalog.schemas[id]!.props?.[segment.key]
      return prop ? [prop.type] : []
    })
    if (declared.length) {
      site += `.${segment.key}`
      ids = declared
    } else {
      site += '[*]'
      ids = members.flatMap((id) => {
        const index = catalog.schemas[id]!.index
        return index ? [index] : []
      })
    }
  }
  return site
}

/** A copy of `value` with the subtree at the diagnostic path replaced. */
export function replaceAt(value: unknown, concrete: string, replacement: unknown): unknown {
  const walk = (input: unknown, rest: Segment[]): unknown => {
    if (!rest.length) return replacement
    const [head, ...tail] = rest
    if (head!.kind === 'index') {
      const array = [...(input as unknown[])]
      array[head!.at] = walk(array[head!.at], tail)
      return array
    }
    const record = { ...(input as Record<string, unknown>) }
    record[head!.key] = walk(record[head!.key], tail)
    return record
  }
  return walk(value, segments(concrete))
}

/** The declared schema ids at a diagnostic path, narrowing unions on the way
 * by the value actually present so an event slot resolves to its variant. */
function slotTypes(
  catalog: ReducerValueCatalog,
  reducer: string,
  value: unknown,
  concrete: string,
): string[] {
  let ids = [catalog.roots[reducer]!.value]
  let at = value
  for (const segment of segments(concrete)) {
    const members = expand(catalog, ids).filter((id) => projectsShape(catalog, id, at))
    if (segment.kind === 'index') {
      ids = members.flatMap((id) => {
        const shape = catalog.schemas[id]!
        return shape.kind === 'array' ? [shape.items as string] : []
      })
      at = (at as unknown[] | undefined)?.[segment.at]
      continue
    }
    ids = members.flatMap((id) => {
      const shape = catalog.schemas[id]!
      const prop = shape.props?.[segment.key]
      return prop ? [prop.type] : shape.index ? [shape.index] : []
    })
    at = (at as Record<string, unknown> | undefined)?.[segment.key]
  }
  return ids
}
/** Structural kind agreement, used only to narrow unions while walking. */
function projectsShape(catalog: ReducerValueCatalog, id: string, value: unknown): boolean {
  const shape = catalog.schemas[id]!
  if (shape.kind === 'array') return Array.isArray(value)
  if (shape.kind !== 'object') return false
  if (!value || typeof value !== 'object' || Array.isArray(value)) return false
  for (const key of ['type', 't']) {
    const prop = shape.props?.[key]
    const literal = prop && !prop.optional ? catalog.schemas[prop.type] : undefined
    if (literal?.kind === 'literal' && (value as Record<string, unknown>)[key] !== literal.value)
      return false
  }
  return true
}

function siteMatcher(site: string): RegExp {
  const [, path] = /^[^:]+:(.*)$/.exec(site)!
  const source = path!.replace(/\$|\.[A-Za-z_$][\w$]*|\[\]|\[\*\]/g, (part) => {
    if (part === '$') return '\\$'
    if (part === '[]') return '\\[\\d+\\]'
    if (part === '[*]') return '(?:\\.[A-Za-z_$][\\w$]*|\\["(?:[^"\\\\]|\\\\.)*"\\])'
    return `\\.${part.slice(1).replace(/\$/g, '\\$')}`
  })
  return new RegExp(`^${source}$`)
}

export interface ReleasedValueSweep {
  /** Unique `reducer site expected release` lines. */
  failures: string[]
  /** Policy sites that fired (map, omit) or were repaired (refuse). */
  exercised: Set<string>
  /** Samples generated per reducer. */
  samples: Map<string, number>
}

export type ReleasedValueCheck =
  | { sample: unknown; served: unknown; repaired: string[] }
  | { failure: string; repaired: string[] }

/** Serve one canonical value to a release through `serve` (the server's
 * released-client adaptation) and the release's reader projection. A failure
 * under a declared refuse site is repaired, by replacing that slot with a value
 * the release can represent, and the value is checked again so later sites are
 * not masked. Any other failure is returned as `site expected`. */
export function releasedValueChecker(input: {
  current: ReducerValueCatalog
  contract: ReducerValueCatalog
  policy: readonly ReleasedValuePolicy[]
  serve: (reducer: string, value: unknown) => unknown
  maxRepairs?: number
}): (reducer: string, sample: unknown) => ReleasedValueCheck {
  const { current, contract, policy, serve } = input
  const maxRepairs = input.maxRepairs ?? 8
  const bySite = policyBySite(policy)
  const replacements = new Map<string, unknown>()
  const refuses = policy.flatMap((entry) =>
    entry.kind === 'refuse'
      ? entry.sites.map((site) => ({ site, pattern: siteMatcher(site) }))
      : [],
  )
  return (reducer, sample) => {
    const own = refuses.filter(({ site }) => site.startsWith(`${reducer}:`))
    const repaired: string[] = []
    for (let repairs = 0; ; repairs++) {
      // The server's own walk names the site it refused: a refused answer
      // goes back unchanged, so the reader's diagnostic can land anywhere.
      // A repaired sample is re-checked with that walk alone, and goes
      // through the real serving path once it no longer fails there.
      let failure = repairs
        ? projectReleasedValue(reducer, sample, contract, bySite, current)
        : undefined
      if (!failure || !('path' in failure)) {
        const served = serve(reducer, sample)
        const result = projectReducerValue(reducer, served, contract)
        if (!('path' in result)) return { sample, served, repaired }
        const refused = projectReleasedValue(reducer, sample, contract, bySite, current)
        failure = 'path' in refused ? refused : result
      }
      const concrete = failure.path
      const refuse = refuseFor(concrete, own)
      if (!refuse || repairs >= maxRepairs)
        return {
          failure: `${siteOf(contract, reducer, concrete)} ${failure.expected}${refuse ? ' (repairs exhausted)' : ''}`,
          repaired,
        }
      repaired.push(refuse.site)
      const slots = slotTypes(current, reducer, sample, refuse.concrete)
      const releaseSlots = slotTypes(contract, reducer, sample, refuse.concrete)
      const key = `${slots.join(',')}|${releaseSlots.join(',')}`
      if (!replacements.has(key))
        replacements.set(
          key,
          slots
            .flatMap((id) => populatedSamples(current, id))
            .find((candidate) => releaseSlots.some((id) => projectsOnto(contract, id, candidate))),
        )
      const replacement = replacements.get(key)
      if (replacement === undefined) return { failure: `${refuse.site} irreparable`, repaired }
      sample = replaceAt(sample, refuse.concrete, replacement)
    }
  }
}

/** Check every populated sample of each reducer against one release contract
 * (see `releasedValueChecker`), and record which policy sites fired. */
export function sweepReleasedValues(input: {
  current: ReducerValueCatalog
  contract: ReducerValueCatalog
  release: string
  reducers: readonly string[]
  policy: readonly ReleasedValuePolicy[]
  serve: (reducer: string, value: unknown) => unknown
  maxRepairs?: number
}): ReleasedValueSweep {
  const { current, release, policy } = input
  const check = releasedValueChecker(input)
  const failures = new Set<string>()
  const exercised = new Set<string>()
  const samples = new Map<string, number>()
  const changes = policy.flatMap((entry) =>
    entry.kind === 'refuse'
      ? []
      : entry.sites.map((site) => ({ site, entry, pattern: siteMatcher(site) })),
  )
  for (const reducer of input.reducers) {
    const own = changes.filter(({ site }) => site.startsWith(`${reducer}:`))
    const generated = populatedSamples(current, current.roots[reducer]!.value)
    samples.set(reducer, generated.length)
    for (const sample of generated) {
      const result = check(reducer, sample)
      for (const site of result.repaired) exercised.add(site)
      if ('failure' in result) failures.add(`${reducer} ${result.failure} ${release}`)
      else if (own.length) observeChanges(result.sample, result.served, '$', own, exercised)
    }
  }
  return { failures: [...failures].sort(), exercised, samples }
}

/** The concrete path of a policy site inside a populated sample: array
 * elements at index 0 and record entries at key `k0`. */
export function sampleSitePath(site: string): string {
  return site
    .replace(/^[^:]+:/, '')
    .replace(/\[\]/g, '[0]')
    .replace(/\[\*\]/g, '.k0')
}

/** The value at a diagnostic path, or undefined where the path is absent. */
export function valueAt(value: unknown, concrete: string): unknown {
  let at = value
  for (const segment of segments(concrete)) {
    if (at === null || typeof at !== 'object') return undefined
    at =
      segment.kind === 'index'
        ? (at as unknown[])[segment.at]
        : (at as Record<string, unknown>)[segment.key]
  }
  return at
}

/** The longest declared refuse site that is a prefix of the failing path. */
function refuseFor(
  concrete: string,
  refuses: readonly { site: string; pattern: RegExp }[],
): { site: string; concrete: string } | undefined {
  const parts = segments(concrete)
  for (let length = parts.length; length >= 0; length--) {
    const prefix = render(parts.slice(0, length))
    const found = refuses.find(({ pattern }) => pattern.test(prefix))
    if (found) return { site: found.site, concrete: prefix }
  }
  return undefined
}
function render(parts: Segment[]): string {
  return (
    '$' +
    parts
      .map((part) =>
        part.kind === 'index'
          ? `[${part.at}]`
          : /^[A-Za-z_$][\w$]*$/.test(part.key)
            ? `.${part.key}`
            : `[${JSON.stringify(part.key)}]`,
      )
      .join('')
  )
}

/** Walk input and served value together, recording map and omit sites that
 * changed a value. */
function observeChanges(
  input: unknown,
  served: unknown,
  path: string,
  changes: readonly { site: string; entry: ReleasedValuePolicy; pattern: RegExp }[],
  exercised: Set<string>,
): void {
  if (Array.isArray(input) && Array.isArray(served)) {
    input.forEach((item, i) => {
      const at = `${path}[${i}]`
      if (i < served.length) observeChanges(item, served[i], at, changes, exercised)
      check(at, item, i < served.length ? served[i] : OMITTED)
    })
    return
  }
  if (!input || typeof input !== 'object' || !served || typeof served !== 'object') return
  const out = served as Record<string, unknown>
  for (const [key, value] of Object.entries(input)) {
    const at = /^[A-Za-z_$][\w$]*$/.test(key) ? `${path}.${key}` : `${path}[${JSON.stringify(key)}]`
    if (key in out) observeChanges(value, out[key], at, changes, exercised)
    check(at, value, key in out ? out[key] : OMITTED)
  }
  function check(at: string, before: unknown, after: unknown) {
    if (typeof before !== 'string' || before === after) return
    for (const { site, entry, pattern } of changes) {
      if (!pattern.test(at)) continue
      if (entry.kind === 'map' && entry.map[before] === after) exercised.add(site)
      if (entry.kind === 'omit' && after === OMITTED && entry.values.includes(before))
        exercised.add(site)
    }
  }
}
const OMITTED = Symbol('omitted')
