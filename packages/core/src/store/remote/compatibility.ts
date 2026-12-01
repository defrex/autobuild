import semver from 'semver'
import { z } from 'zod'
import { AUTOBUILD_VERSION, REMOTE_STORE_PROTOCOL_VERSION } from './version'
import {
  CURRENT_REDUCER_VALUES,
  projectReducerValue,
  propEntries,
  unionCandidates,
  projectsOnto,
  type ReducerValueCatalog,
} from '../reducer-value-validation'
import { RELEASED_VALUE_POLICY_BY_SITE, type ReleasedValuePolicy } from './released-value-policy'
import {
  RELEASED_CLIENTS,
  releaseLine,
  supportedPublishedLines,
  CLIENT_POLICY_FLOOR,
  CLIENT_SUPPORT_POLICY,
  type ReleasedClient,
} from './released-clients'
import { RELEASED_REDUCER_VALUES } from './released-reducer-values'

/** Stable releases only: prefixes, whitespace, prereleases and build suffixes are not identities. */
export function stableVersion(value: unknown): semver.SemVer | undefined {
  if (typeof value !== 'string' || !/^\d+\.\d+\.\d+$/.test(value)) return undefined
  const parsed = semver.parse(value)
  return parsed && parsed.version === value ? parsed : undefined
}

/** Canonical release identities exclude build metadata, prefixes and whitespace. */
export function releaseVersion(value: unknown): semver.SemVer | undefined {
  if (typeof value !== 'string' || !/^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/.test(value))
    return undefined
  const parsed = semver.parse(value)
  return parsed && parsed.version === value ? parsed : undefined
}

/** Capability history, independent of admission: the audit signal arrived in 0.14. */
export function clientSupportsIntegrationAuditPending(version: unknown): boolean {
  const parsed = releaseVersion(version)
  return parsed !== undefined && (parsed.major > 0 || parsed.minor >= 14)
}

const stableVersionSchema = z.string().refine((value) => stableVersion(value) !== undefined)
export const supportedClientRangeSchema = z
  .strictObject({
    minVersion: stableVersionSchema,
    maxVersionExclusive: stableVersionSchema,
  })
  .refine((range) => semver.lt(range.minVersion, range.maxVersionExclusive))
export type SupportedClientRange = z.infer<typeof supportedClientRangeSchema>

/** Capture time per decision, so retirement takes effect without a redeploy. */
export function supportedClientRange(
  serviceVersion = AUTOBUILD_VERSION,
  now = Date.now(),
  releases: readonly ReleasedClient[] = RELEASED_CLIENTS,
): SupportedClientRange {
  const version = releaseVersion(serviceVersion)
  if (!version) throw new Error('service must have a canonical release version')
  const lines = supportedPublishedLines(serviceVersion, now, releases)
  return {
    minVersion:
      lines[0] ??
      (semver.lt(releaseLine(serviceVersion), CLIENT_POLICY_FLOOR)
        ? CLIENT_POLICY_FLOOR
        : releaseLine(serviceVersion)),
    maxVersionExclusive: `${version.major}.${version.minor + 1}.0`,
  }
}

export function classifyClient(
  version: unknown,
  range: SupportedClientRange,
): 'supported' | 'older' | 'newer' | 'invalid' {
  const parsed = releaseVersion(version)
  if (!parsed) return 'invalid'
  if (semver.lt(`${parsed.major}.${parsed.minor}.0`, range.minVersion)) return 'older'
  if (semver.gte(`${parsed.major}.${parsed.minor}.0`, range.maxVersionExclusive)) return 'newer'
  return 'supported'
}

export function formatClientRange(range: SupportedClientRange): string {
  return `>=${range.minVersion} <${range.maxVersionExclusive}`
}

export function compatibilityAdvice(
  client: unknown,
  serviceVersion: string,
  range: SupportedClientRange,
): string | undefined {
  const classification = classifyClient(client, range)
  const description = `service Autobuild ${serviceVersion} supports clients ${formatClientRange(range)}`
  if (classification === 'supported') return undefined
  if (classification === 'newer') {
    const version = releaseVersion(client)!
    return `${description}; upgrade the service to at least ${version.major}.${version.minor}.0 before upgrading projects (service first)`
  }
  if (classification === 'older')
    return `${description}; upgrade the project's Autobuild into ${formatClientRange(range)}`
  return `${description}; supply a canonical Autobuild client version`
}

/** Retain these wire identities and handlers until their lines leave the window.
 * Historical lines require explicit entries; the service's own line uses its
 * runtime and published protocol identities. Unknown historical protocols fail closed. */
export const RELEASE_LINE_PROTOCOLS: Readonly<Record<string, string>> = Object.fromEntries(
  RELEASED_CLIENTS.filter(
    (entry) => entry.protocol && semver.gte(releaseLine(entry.version), CLIENT_POLICY_FLOOR),
  ).map((entry) => [releaseLine(entry.version).split('.').slice(0, 2).join('.'), entry.protocol!]),
)

export function clientIdentityError(
  client: string | null,
  protocol: string | null,
  serviceVersion = AUTOBUILD_VERSION,
  serviceProtocol = REMOTE_STORE_PROTOCOL_VERSION,
  now = Date.now(),
  releases: readonly ReleasedClient[] = RELEASED_CLIENTS,
): string | undefined {
  const range = supportedClientRange(serviceVersion, now, releases)
  const service = releaseVersion(serviceVersion)!
  const advice = compatibilityAdvice(client, serviceVersion, range)
  const parsed = releaseVersion(client)
  const publishedProtocol =
    parsed &&
    releases.find((entry) => releaseLine(entry.version) === releaseLine(parsed.version))?.protocol
  const sameLine = parsed && parsed.major === service.major && parsed.minor === service.minor
  const admittedProtocol =
    protocol !== null &&
    (protocol === publishedProtocol || (sameLine && protocol === serviceProtocol))
  if (
    parsed &&
    semver.gte(releaseLine(parsed.version), CLIENT_POLICY_FLOOR) &&
    !advice &&
    admittedProtocol
  )
    return undefined
  return `remote store version mismatch: client Autobuild ${client ?? '(missing)'} protocol ${protocol ?? '(missing)'}; server Autobuild ${serviceVersion} protocol ${serviceProtocol}; ${advice ?? `supported clients ${formatClientRange(range)}; unsupported protocol identity`}; ${CLIENT_SUPPORT_POLICY}`
}

/** Public health never echoes an identity that admission would reject. */
export function healthIdentity(
  client: string | null,
  protocol: string | null,
  serviceVersion = AUTOBUILD_VERSION,
  serviceProtocol = REMOTE_STORE_PROTOCOL_VERSION,
) {
  const sameLine = releaseVersion(client) && releaseLine(client!) === releaseLine(serviceVersion)
  const published = RELEASED_CLIENTS.find(
    (entry) => releaseLine(entry.version) === releaseLine(serviceVersion),
  )?.protocol
  return {
    autobuildVersion: serviceVersion,
    protocolVersion:
      sameLine && !clientIdentityError(client, protocol, serviceVersion, serviceProtocol)
        ? protocol!
        : (published ?? serviceProtocol),
    supportedClientRange: supportedClientRange(serviceVersion),
  }
}

/** A successful server answer cannot be represented by this client's reducer.
 * Terminal for every reader: retrying cannot make the value representable. */
export class ReducerValueIncompatibilityError extends Error {
  override readonly name = 'ReducerValueIncompatibilityError'
  constructor(
    readonly reducer: string,
    readonly scope: import('../snapshots').ReducerValueScope,
    readonly clientVersion: number,
    readonly serverVersion: number | undefined,
    readonly reason: string,
  ) {
    super(
      `incompatible reducer ${reducer}: client version ${clientVersion}, server version ${serverVersion ?? '(unavailable)'}; ${reason}; Autobuild ${AUTOBUILD_VERSION} cannot represent the server's answer — align this client with the service: upgrade the service first, then this project's @defrex/autobuild, or run the CLI that matches the service`,
    )
  }
}

/** Answer a published client as its release can read: project the canonical
 * value onto the release's frozen shape and stamp the version it expects.
 * Widened literals at sites declared in the released-value policy are rewritten
 * to an older equivalent or, when optional and descriptive, omitted. Any other
 * value the release cannot represent is returned unchanged, so the client
 * raises its typed incompatibility error rather than misreading it. */
export function reducerValueForClient<T extends { version: number; value: unknown }>(
  client: {
    version: string | null
    projects: boolean
    catalogIdentity?: string | null
  },
  reducer: string,
  answer: T,
  releases = RELEASED_CLIENTS,
): T {
  // Source clients retain the package version between releases. Their catalog
  // can require fields absent from that version's published contract.
  if (
    client.projects &&
    client.catalogIdentity &&
    !releases.some((entry) => entry.catalogIdentity === client.catalogIdentity)
  )
    return answer
  const { version: release } = client
  if (release === null) return answer
  const published = releases.find((entry) =>
    client.catalogIdentity
      ? entry.catalogIdentity === client.catalogIdentity
      : entry.version === release,
  )
  if (!published?.contract) return answer
  const catalog = RELEASED_REDUCER_VALUES[published.contract]
  if (!catalog) return answer
  if (!Object.hasOwn(catalog.versions, reducer)) return answer
  const projected = projectReleasedValue(reducer, answer.value, catalog)
  if ('path' in projected) return answer
  return {
    ...answer,
    version: catalog.versions[reducer]!,
    value: (projected as { value: unknown }).value,
  }
}

const eventTypeIndexes = new WeakMap<ReducerValueCatalog, Map<string, string[]>>()
/** Object schemas of `catalog` keyed by their required literal `type`. Built
 * once per (static) catalog, so the lookup is bounded. */
function eventTypeIndex(catalog: ReducerValueCatalog): Map<string, string[]> {
  let index = eventTypeIndexes.get(catalog)
  if (index) return index
  index = new Map()
  for (const [id, shape] of Object.entries(catalog.schemas)) {
    const type = shape.kind === 'object' ? shape.props?.type : undefined
    const literal = type && !type.optional ? catalog.schemas[type.type] : undefined
    if (literal?.kind !== 'literal' || typeof literal.value !== 'string') continue
    index.set(literal.value, [...(index.get(literal.value) ?? []), id])
  }
  eventTypeIndexes.set(catalog, index)
  return index
}

/** The catalog-directed walk covers nested build state without reading history.
 *
 * - Declared policy sites rewrite or omit widened literals (see
 *   `released-value-policy.ts`); refuse sites and undeclared values stay as
 *   they are, so the answer goes back unchanged.
 * - An optional `lastEvent` the release cannot represent is omitted when its
 *   type is unknown to the release, or when it is a well-formed event under the
 *   server's own catalog whose payload carries values the release predates. A
 *   malformed display event is left in place, so the answer goes back
 *   unchanged and the client raises its typed error.
 * - `seenTypes` keeps the members the release knows.
 *
 * Exported for the coverage sweep; servers call `reducerValueForClient`. */
export function projectReleasedValue(
  name: string,
  value: unknown,
  catalog: ReducerValueCatalog,
  policy: ReadonlyMap<string, ReleasedValuePolicy> = RELEASED_VALUE_POLICY_BY_SITE,
  current: ReducerValueCatalog = CURRENT_REDUCER_VALUES,
) {
  const root = catalog.roots[name]
  if (!root) return { path: '$', expected: 'known reducer' }
  const schemas = catalog.schemas
  const OMIT = Symbol('omit')
  /** A declared older equivalent for a string the release cannot represent. */
  function downgrade(path: string, input: unknown, type: string, optional: boolean): unknown {
    if (typeof input !== 'string') return input
    const entry = policy.get(`${name}:${path}`)
    if (!entry || entry.kind === 'refuse' || projectsOnto(catalog, type, input)) return input
    if (entry.kind === 'map') {
      const target = entry.map[input]
      return target !== undefined && projectsOnto(catalog, type, target) ? target : input
    }
    return optional && entry.values.includes(input) ? OMIT : input
  }
  function adapt(id: string, input: unknown, path: string): unknown {
    const shape = schemas[id]!
    if (shape.kind === 'union') {
      const members = unionCandidates(schemas, shape, input)
      // Sole possible member: the root projection decides, exactly as a
      // failed per-member check would have left the input unchanged.
      if (members.length === 1) return adapt(members[0]!, input, path)
      for (const member of members) {
        const candidate = adapt(member, input, path)
        if (projectsOnto(catalog, member, candidate)) return candidate
      }
      return input
    }
    if (shape.kind === 'array' && Array.isArray(input)) {
      const items = shape.items as string
      const out: unknown[] = []
      for (const item of input) {
        const next = downgrade(`${path}[]`, item, items, true)
        if (next !== OMIT) out.push(adapt(items, next, `${path}[]`))
      }
      return out
    }
    if (shape.kind !== 'object' || !input || typeof input !== 'object' || Array.isArray(input))
      return input
    const out = { ...input } as Record<string, unknown>
    for (const [key, prop] of propEntries(shape)) {
      if (!(key in out)) continue
      const at = `${path}.${key}`
      if (key === 'lastEvent' && prop.optional) {
        const event = out[key]
        const adapted = adapt(prop.type, event, at)
        if (
          !projectsOnto(catalog, prop.type, adapted) &&
          event &&
          typeof event === 'object' &&
          'type' in event &&
          typeof event.type === 'string' &&
          (!knowsType(prop.type, event.type) || wellFormed(event.type, event))
        )
          delete out[key]
        else out[key] = adapted
        continue
      }
      // seenTypes is the set of event types this reader can act on, rather
      // than an event history. Retain its known members; compatibility facts
      // and sequence/progress remain the server's canonical answer.
      if (key === 'seenTypes' && Array.isArray(out[key])) {
        const array = schemas[prop.type]!
        if (array.kind === 'array') {
          out[key] = (out[key] as unknown[]).filter(
            (type) =>
              typeof type !== 'string' || projectsOnto(catalog, array.items as string, type),
          )
          continue
        }
      }
      const next = downgrade(at, out[key], prop.type, prop.optional)
      if (next === OMIT) delete out[key]
      else out[key] = adapt(prop.type, next, at)
    }
    if (shape.index)
      for (const key of Object.keys(out))
        if (!Object.hasOwn(shape.props ?? {}, key))
          out[key] = adapt(shape.index, out[key], `${path}[*]`)
    return out
  }
  /** Whether some variant of the release's slot declares this event type. */
  function knowsType(id: string, type: string): boolean {
    const variant = schemas[id]!
    if (variant.kind === 'union')
      return (variant.items as string[]).some((item) => knowsType(item, type))
    const discriminant = variant.props?.type
    return discriminant !== undefined && projectsOnto(catalog, discriminant.type, type)
  }
  /** Well formed under the server's own catalog as a variant of its type. */
  function wellFormed(type: string, event: object): boolean {
    return (eventTypeIndex(current).get(type) ?? []).some((id) => projectsOnto(current, id, event))
  }
  return projectReducerValue(name, adapt(root.value, value, '$'), catalog)
}
