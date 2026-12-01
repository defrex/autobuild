import type { JsonValue } from './reducer-values'
import shapes from './reducer-value-shapes.json'
import { REDUCER_REVISIONS } from '../kernel/reducer-revisions'

export type ReducerValueShape = Shape
type Shape = {
  kind: string
  value?: unknown
  items?: string | string[]
  props?: Record<string, { type: string; optional: boolean }>
  index?: string
}
/** Names the value contract a projecting client reads: its shapes and the
 * reducer versions it expects. The versions derive from the revision ledger, so
 * a fold-only revision changes this identity even though no shape changes: a
 * source client whose versions moved past a release never claims that release's
 * frozen catalog and so is never answered at the release's older versions. */
export const REDUCER_VALUE_CONTRACT_IDENTITY = new Bun.CryptoHasher('sha256')
  .update(JSON.stringify(shapes))
  .update(JSON.stringify(Object.keys(REDUCER_REVISIONS).sort()))
  .digest('hex')
const schemas: Record<string, Shape> = shapes.schemas

/** This build's own generated catalog: the canonical shape the server serves. */
export const CURRENT_REDUCER_VALUES: ReducerValueCatalog = shapes

/** A finished-value shape catalog: this build's generated one, or a frozen
 * catalog from a published release line. */
export interface ReducerValueCatalog {
  roots: Record<string, { value: string }>
  schemas: Record<string, Shape>
}

/** Generated structural shapes include nested event payload unions, records,
 * optional fields and literal discriminants. No accumulator is trusted merely
 * because finish() happens to accept it. */
export function validateAccumulator(name: string, value: unknown): boolean {
  if (!Object.hasOwn(shapes.roots, name)) return false
  const root = (shapes.roots as Record<string, { acc: string }>)[name]
  return root !== undefined && matches(root.acc, value)
}
export function validateReducerValue(name: string, value: unknown): boolean {
  if (!Object.hasOwn(shapes.roots, name)) return false
  const root = (shapes.roots as Record<string, { value: string }>)[name]
  return root !== undefined && matches(root.value, value)
}
function json(value: unknown, seen = new Set<object>()): boolean {
  if (value === null || typeof value === 'string' || typeof value === 'boolean') return true
  if (typeof value === 'number') return Number.isFinite(value)
  if (typeof value === 'object' && value !== null) {
    if (seen.has(value)) return false
    seen.add(value)
  }
  if (Array.isArray(value)) return value.every((item) => json(item, new Set(seen)))
  return (
    typeof value === 'object' &&
    Object.getPrototypeOf(value) === Object.prototype &&
    Object.values(value).every((item) => json(item, new Set(seen)))
  )
}
function matches(id: string, value: unknown, table = schemas): boolean {
  const shape = table[id]!
  switch (shape.kind) {
    case 'json':
      return json(value)
    case 'undefined':
      return value === undefined
    case 'literal':
      return value === shape.value
    case 'number':
      return typeof value === 'number' && Number.isFinite(value)
    case 'string':
      return typeof value === 'string'
    case 'boolean':
      return typeof value === 'boolean'
    case 'union':
      return unionCandidates(table, shape, value).some((item) => matches(item, value, table))
    case 'array':
      return (
        Array.isArray(value) && value.every((item) => matches(shape.items as string, item, table))
      )
    case 'object': {
      if (
        value === null ||
        typeof value !== 'object' ||
        Array.isArray(value) ||
        Object.getPrototypeOf(value) !== Object.prototype
      )
        return false
      const record = value as Record<string, unknown>
      for (const [key, prop] of propEntries(shape)) {
        if (!(key in record) && prop.optional) continue
        if (!matches(prop.type, record[key], table)) return false
      }
      return Object.keys(record).every(
        (key) =>
          Object.hasOwn(shape.props!, key) ||
          (shape.index !== undefined && matches(shape.index, record[key], table)),
      )
    }
    default:
      return false
  }
}

/** True only when union member `id` provably cannot accept `value`: a differing
 * literal, `undefined` against a defined value, a non-object against an object,
 * or an object whose required literal `type`/`t` discriminant the value lacks or
 * contradicts. A cheap filter before the full structural trial; it never
 * excludes a member that could succeed. */
export function discriminantMismatch(
  table: Record<string, Shape>,
  id: string,
  value: unknown,
): boolean {
  const shape = table[id]!
  switch (shape.kind) {
    case 'literal':
      return value !== shape.value
    case 'undefined':
      return value !== undefined
    case 'object': {
      if (
        value === null ||
        typeof value !== 'object' ||
        Array.isArray(value) ||
        Object.getPrototypeOf(value) !== Object.prototype
      )
        return true
      for (const [key, literal] of discriminants(table, shape))
        if (!(key in value) || (value as Record<string, unknown>)[key] !== literal) return true
      return false
    }
    default:
      return false
  }
}

/** What `discriminantMismatch` can observe about a value, as a cache key. */
function discriminantKey(value: unknown): string | undefined {
  if (value === null || typeof value !== 'object')
    return typeof value === 'string' || typeof value === 'number' || typeof value === 'boolean'
      ? `${typeof value}:${value}`
      : typeof value === 'undefined'
        ? 'undefined'
        : undefined
  if (Array.isArray(value) || Object.getPrototypeOf(value) !== Object.prototype) return 'other'
  const record = value as Record<string, unknown>
  const part = (key: string) => {
    if (!(key in record)) return '-'
    const item = record[key]
    return typeof item === 'string' ? JSON.stringify(item) : undefined
  }
  const type = part('type')
  const t = part('t')
  return type === undefined || t === undefined ? undefined : `object:${type}:${t}`
}
const unionCandidateCache = new WeakMap<Shape, Map<string, string[]>>()
/** Union members not excluded by `discriminantMismatch`, in declaration order,
 * cached per union shape and discriminant key. */
export function unionCandidates(
  table: Record<string, Shape>,
  shape: Shape,
  value: unknown,
): readonly string[] {
  const items = shape.items as string[]
  const key = discriminantKey(value)
  if (key === undefined) return items.filter((item) => !discriminantMismatch(table, item, value))
  let cache = unionCandidateCache.get(shape)
  if (!cache) {
    cache = new Map()
    unionCandidateCache.set(shape, cache)
  }
  let found = cache.get(key)
  if (!found) {
    found = items.filter((item) => !discriminantMismatch(table, item, value))
    if (cache.size < 256) cache.set(key, found)
  }
  return found
}

const discriminantCache = new WeakMap<Shape, readonly (readonly [string, unknown])[]>()
/** An object shape's required literal `type`/`t` props, computed once per shape. */
function discriminants(table: Record<string, Shape>, shape: Shape) {
  let found = discriminantCache.get(shape)
  if (found) return found
  found = (['type', 't'] as const).flatMap((key) => {
    const prop = shape.props?.[key]
    const literal = prop && !prop.optional ? table[prop.type] : undefined
    return literal?.kind === 'literal' ? [[key, literal.value] as const] : []
  })
  discriminantCache.set(shape, found)
  return found
}
const propEntryCache = new WeakMap<
  Shape,
  readonly [string, { type: string; optional: boolean }][]
>()
/** Declared properties of an object shape, computed once per (immutable) shape. */
export function propEntries(shape: Shape) {
  let entries = propEntryCache.get(shape)
  if (!entries) {
    entries = Object.entries(shape.props ?? {})
    propEntryCache.set(shape, entries)
  }
  return entries
}

export interface ValidationFailure {
  path: string
  expected: string
}

/** Stable structural diagnostics only: persisted values never enter error text. */
export function diagnoseReducerValue(name: string, value: unknown): ValidationFailure | undefined {
  const root = Object.hasOwn(shapes.roots, name)
    ? (shapes.roots as Record<string, { value: string }>)[name]
    : undefined
  if (!root) return { path: '$', expected: 'known reducer' }
  const failure = diagnose(root.value, value, '$', 0)
  return failure ? { path: failure.path, expected: failure.expected } : undefined
}
function property(path: string, key: string): string {
  return /^[A-Za-z_$][\w$]*$/.test(key) ? `${path}.${key}` : `${path}[${JSON.stringify(key)}]`
}
type Diagnostic = ValidationFailure & { depth: number }
function diagnoseJson(
  value: unknown,
  path: string,
  depth: number,
  seen = new Set<object>(),
): Diagnostic | undefined {
  if (
    value === null ||
    typeof value === 'string' ||
    typeof value === 'boolean' ||
    (typeof value === 'number' && Number.isFinite(value))
  )
    return undefined
  if (typeof value !== 'object' || seen.has(value)) return { path, expected: 'json', depth }
  seen.add(value)
  if (Array.isArray(value)) {
    for (let i = 0; i < value.length; i++) {
      const failure = diagnoseJson(value[i], `${path}[${i}]`, depth + 1, new Set(seen))
      if (failure) return failure
    }
  } else if (Object.getPrototypeOf(value) === Object.prototype) {
    for (const key of Object.keys(value).sort()) {
      const failure = diagnoseJson(
        (value as Record<string, unknown>)[key],
        property(path, key),
        depth + 1,
        new Set(seen),
      )
      if (failure) return failure
    }
  } else return { path, expected: 'json', depth }
  return undefined
}
function diagnose(id: string, value: unknown, path: string, depth: number): Diagnostic | undefined {
  if (matches(id, value)) return undefined
  const shape = schemas[id]!
  const failure = {
    path,
    depth,
    expected: shape.kind === 'literal' ? JSON.stringify(shape.value) : shape.kind,
  }
  if (shape.kind === 'json') return diagnoseJson(value, path, depth)
  if (shape.kind === 'union') {
    return (shape.items as string[])
      .map((item) => diagnose(item, value, path, depth)!)
      .reduce((best, next) => (next.depth > best.depth ? next : best))
  }
  if (shape.kind === 'array' && Array.isArray(value)) {
    for (let i = 0; i < value.length; i++) {
      const found = diagnose(shape.items as string, value[i], `${path}[${i}]`, depth + 1)
      if (found) return found
    }
  }
  if (
    shape.kind === 'object' &&
    value !== null &&
    typeof value === 'object' &&
    Object.getPrototypeOf(value) === Object.prototype
  ) {
    const record = value as Record<string, unknown>
    for (const [key, prop] of propEntries(shape)) {
      if (!(key in record) && prop.optional) continue
      const found = diagnose(prop.type, record[key], property(path, key), depth + 1)
      if (found) return found
    }
    for (const key of Object.keys(record).sort()) {
      if (Object.hasOwn(shape.props!, key)) continue
      if (!shape.index)
        return {
          path: property(path, key),
          expected: 'no additional property',
          depth: depth + 1,
        }
      const found = diagnose(shape.index, record[key], property(path, key), depth + 1)
      if (found) return found
    }
  }
  return failure
}

type Projected = { value: unknown; dropped: number }
/** A diagnostic location, rendered only when a projection fails. */
type At = { up: At; key: string | number } | null
function render(at: At): string {
  return at === null
    ? '$'
    : typeof at.key === 'number'
      ? `${render(at.up)}[${at.key}]`
      : property(render(at.up), at.key)
}
/** `shape` names the expected kind; it is rendered only for the reported failure. */
type Unprojectable = { at: At; depth: number; shape: Shape }
const expected = (shape: Shape) =>
  shape.kind === 'literal' ? JSON.stringify(shape.value) : shape.kind
type Projection = Projected | Unprojectable
// Plugin consumers may compile without strict narrowing; `in` guards narrow everywhere.
const failed = (result: Projection): result is Unprojectable => 'at' in result

/** Project a value onto a catalog's shape, dropping object properties the shape
 * does not know. Additive server fields then reach older readers as the value
 * they were built for, while a missing field or unknown variant still fails.
 * Among union members, the one dropping the fewest properties wins.
 *
 * A projection that drops nothing is exactly a match, and returns the input
 * itself; composites recurse once instead of revalidating every subtree at each
 * level, so the cost stays linear in the value's size. */
function project(
  table: Record<string, Shape>,
  id: string,
  value: unknown,
  at: At,
  depth: number,
): Projection {
  const shape = table[id]!
  const composite = shape.kind === 'union' || shape.kind === 'array' || shape.kind === 'object'
  if (!composite && matches(id, value, table)) return { value, dropped: 0 }
  const failure = (): Unprojectable => ({ at, depth, shape })
  if (shape.kind === 'union') {
    // Members that provably cannot succeed are skipped; when nothing succeeds,
    // the unfiltered trial reproduces the deepest-failure diagnostic exactly.
    const items = shape.items as string[]
    const candidates = unionCandidates(table, shape, value)
    const best = projectUnion(table, candidates, value, at, depth)
    if (best && !failed(best)) return best
    return projectUnion(table, items, value, at, depth) ?? failure()
  }
  if (shape.kind === 'array' && Array.isArray(value)) {
    const items: unknown[] = []
    let dropped = 0
    for (let i = 0; i < value.length; i++) {
      const next = project(table, shape.items as string, value[i], { up: at, key: i }, depth + 1)
      if (failed(next)) return next
      items.push(next.value)
      dropped += next.dropped
    }
    return { value: dropped ? items : value, dropped }
  }
  if (
    shape.kind === 'object' &&
    value !== null &&
    typeof value === 'object' &&
    Object.getPrototypeOf(value) === Object.prototype
  ) {
    const record = value as Record<string, unknown>
    const out: Record<string, unknown> = {}
    let dropped = 0
    for (const [key, prop] of propEntries(shape)) {
      if (!(key in record) && prop.optional) continue
      const next = project(table, prop.type, record[key], { up: at, key }, depth + 1)
      if (failed(next)) return next
      if (key in record) out[key] = next.value
      dropped += next.dropped
    }
    const extra = Object.keys(record).filter((key) => !Object.hasOwn(shape.props!, key))
    if (extra.length > 1) extra.sort()
    for (const key of extra) {
      if (!shape.index) {
        dropped += 1
        continue
      }
      const next = project(table, shape.index, record[key], { up: at, key }, depth + 1)
      if (failed(next)) return next
      out[key] = next.value
      dropped += next.dropped
    }
    return { value: dropped ? out : value, dropped }
  }
  return failure()
}

function projectUnion(
  table: Record<string, Shape>,
  items: readonly string[],
  value: unknown,
  at: At,
  depth: number,
): Projection | undefined {
  let best: Projection | undefined
  for (const item of items) {
    const next = project(table, item, value, at, depth)
    if (!failed(next)) {
      if (!best || failed(best) || next.dropped < best.dropped) best = next
    } else if (!best || (failed(best) && next.depth > best.depth)) best = next
  }
  return best
}

/** Whether schema `id` of `catalog` can represent `value` after projection. */
export function projectsOnto(catalog: ReducerValueCatalog, id: string, value: unknown): boolean {
  return !failed(project(catalog.schemas, id, value, null, 0))
}

/** The reader-side contract for a server's canonical answer: the value as this
 * reader's shape can represent it, or a structural diagnostic. Reducer versions
 * are cache identities, not compatibility gates. */
export function projectReducerValue(
  name: string,
  value: unknown,
  catalog: ReducerValueCatalog = shapes,
): { value: unknown } | ValidationFailure {
  const root = Object.hasOwn(catalog.roots, name) ? catalog.roots[name] : undefined
  if (!root) return { path: '$', expected: 'known reducer' }
  const result = project(catalog.schemas, root.value, value, null, 0)
  return failed(result)
    ? { path: render(result.at), expected: expected(result.shape) }
    : { value: result.value }
}

/** Existing optional object fields keep their ordinary JSON omission semantics.
 * Collections, functions, nonfinite numbers and undefined array entries cannot
 * silently become a different public contract during JSON serialization. */
export function encodeReducerValue(value: unknown): JsonValue {
  if (value === null || typeof value === 'string' || typeof value === 'boolean')
    return value as JsonValue
  if (typeof value === 'number' && Number.isFinite(value)) return value
  if (Array.isArray(value)) return value.map(encodeReducerValue)
  if (
    value !== null &&
    typeof value === 'object' &&
    Object.getPrototypeOf(value) === Object.prototype
  )
    return Object.fromEntries(
      Object.entries(value)
        .filter(([, item]) => item !== undefined)
        .map(([key, item]) => [key, encodeReducerValue(item)]),
    )
  throw new Error('reducer finished value is not plain JSON')
}
