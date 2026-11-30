import type {
  Ticket,
  TicketCriteria,
  TicketDraft,
  TicketMutation,
  TicketPriority,
  TicketSearchHit,
  TicketSource,
  TicketUpdate,
} from '../types'
import { checkTicketRevision, TicketRevisionConflict } from './revision'
import { priorityRank } from './priority'

/** Every priority label starts with this prefix. */
export const PRIORITY_LABEL_PREFIX = 'priority:'

/** The labels a source without native priority stores levels as. `normal`
 * has none: it is the absence of every priority label. */
export const PRIORITY_LABELS: Readonly<Record<Exclude<TicketPriority, 'normal'>, string>> = {
  urgent: 'priority:urgent',
  high: 'priority:high',
  low: 'priority:low',
}

/** The label a level is stored as; `undefined` for `normal`. */
export function priorityLabel(level: TicketPriority): string | undefined {
  return level === 'normal' ? undefined : PRIORITY_LABELS[level]
}

function labelLevel(name: string): Exclude<TicketPriority, 'normal'> | undefined {
  const lower = name.toLowerCase()
  for (const [level, label] of Object.entries(PRIORITY_LABELS))
    if (label === lower) return level as Exclude<TicketPriority, 'normal'>
  return undefined
}

/** Exact, case-insensitive match against the three priority labels. */
export function isPriorityLabel(name: string): boolean {
  return labelLevel(name) !== undefined
}

/** The highest level among the labels; `undefined` when none is a priority
 * label. */
export function labelPriority(labels: readonly string[]): TicketPriority | undefined {
  let best: TicketPriority | undefined
  for (const name of labels) {
    const level = labelLevel(name)
    if (level !== undefined && (best === undefined || priorityRank(level) < priorityRank(best)))
      best = level
  }
  return best
}

/** The level read from labels, moved out of `labels` into `priority`. */
function fromLabels<T extends { labels: string[]; priority?: TicketPriority }>(value: T): T {
  const { priority: _raw, ...rest } = value
  const labels: readonly string[] = value.labels ?? []
  const level = labelPriority(labels)
  if (level === undefined) return 'priority' in value ? (rest as T) : value
  return { ...rest, labels: labels.filter((name) => !isPriorityLabel(name)), priority: level } as T
}

function refusePriorityLabels(source: string, labels: readonly string[] | undefined, use: string) {
  const named = (labels ?? []).filter(isPriorityLabel)
  if (named.length > 0)
    throw new Error(
      `${named.map((name) => `"${name}"`).join(', ')} ${named.length === 1 ? 'is' : 'are'} how the ${source} ticket source stores ticket priority; ${use} — nothing was written`,
    )
}

function refuseCriteria(source: string, criteria: { labels?: string[] } | undefined): void {
  refusePriorityLabels(source, criteria?.labels, 'it cannot filter tickets or gate readiness')
}

function refuseWriteLabels(source: string, labels: readonly string[] | undefined): void {
  refusePriorityLabels(source, labels, 'set priority with --priority instead')
}

function sameLabels(a: readonly string[], b: readonly string[]): boolean {
  const left = new Set(a.map((name) => name.toLowerCase()))
  const right = new Set(b.map((name) => name.toLowerCase()))
  return left.size === right.size && [...left].every((name) => right.has(name))
}

/**
 * The raw patch for a facade patch: the full label set rebuilt from the
 * current raw labels. Visible labels come from the patch or the current
 * ticket; priority labels are exactly the named level's, or the current ones
 * untouched. `null` means the write changes nothing.
 */
function rawPatch(
  current: Ticket,
  patch: TicketUpdate,
  kindLabel: string | undefined,
): TicketUpdate | null {
  const { priority, ...rest } = patch
  let visible = patch.labels ?? current.labels.filter((name) => !isPriorityLabel(name))
  // Only a source recording kind as a label keeps that label in step with a
  // kind change written beside priority; every other label is preserved.
  if (kindLabel !== undefined && patch.labels === undefined && patch.kind !== undefined) {
    visible = visible.filter((name) => name !== kindLabel)
    if (patch.kind === 'node') visible.push(kindLabel)
  }
  const kept =
    priority === undefined
      ? current.labels.filter(isPriorityLabel)
      : [priorityLabel(priority)].filter((name): name is string => name !== undefined)
  const labels = [...visible, ...kept]
  const others = Object.keys(rest).filter((key) => key !== 'labels')
  if (others.length === 0 && sameLabels(labels, current.labels)) return null
  return { ...rest, labels }
}

const REVISION_RETRIES = 2

/**
 * The label fallback for a source without native priority: levels other
 * than `normal` are stored as exactly one `priority:<level>` label. Reads
 * map the labels a read already returned, so they cost no extra request;
 * priority labels are reported as `priority`, never among `labels`, and the
 * highest wins when several are present. A write naming priority or labels
 * reads the raw ticket once and rebuilds its complete label set, so a
 * labels replacement keeps priority and a priority write keeps every other
 * label. Listing criteria and written labels that name a priority label are
 * refused before any request.
 */
export function priorityLabelSource(source: TicketSource): TicketSource {
  const name = source.name
  async function current(id: string): Promise<Ticket> {
    const ticket = await source.get(id)
    if (!ticket) throw new Error(`${name} ticket source: unknown ticket "${id}"`)
    return ticket
  }
  async function guarded(id: string, revision: string, patch: TicketUpdate): Promise<void> {
    const raw = await current(id)
    checkTicketRevision(raw, revision)
    const write = rawPatch(raw, patch, source.kindLabel)
    if (write === null) return
    await source.mutateIfRevision!(id, revision, { kind: 'update', patch: write })
  }
  async function update(id: string, patch: TicketUpdate): Promise<void> {
    if (patch.priority === undefined && patch.labels === undefined) return source.update(id, patch)
    refuseWriteLabels(name, patch.labels)
    if (!source.mutateIfRevision) {
      const write = rawPatch(await current(id), patch, source.kindLabel)
      if (write !== null) await source.update(id, write)
      return
    }
    for (let attempt = 0; ; attempt++) {
      const raw = await current(id)
      try {
        return await guarded(id, raw.revision, patch)
      } catch (error) {
        if (!(error instanceof TicketRevisionConflict) || attempt >= REVISION_RETRIES) throw error
      }
    }
  }
  const facade = Object.create(source) as TicketSource
  return new Proxy(facade, {
    get(_facade, property) {
      if (property === 'priority') return true
      const value = Reflect.get(source, property, source)
      if (typeof value !== 'function') return value
      if (property === 'get')
        return async (id: string) => {
          const ticket = await source.get(id)
          return ticket ? fromLabels(ticket) : null
        }
      if (property === 'listReady' || property === 'listPage')
        return async (criteria: TicketCriteria, ...args: unknown[]) => {
          refuseCriteria(name, criteria)
          const listing = await value.call(source, criteria, ...args)
          return { ...listing, tickets: listing.tickets.map(fromLabels) }
        }
      if (property === 'listAll' || property === 'listTargeting')
        return async (...args: unknown[]) => {
          const listing = await value.apply(source, args)
          return { ...listing, tickets: listing.tickets.map(fromLabels) }
        }
      if (property === 'readExportSnapshot')
        return async (...args: unknown[]) =>
          ((await value.apply(source, args)) as Ticket[]).map(fromLabels)
      if (property === 'search')
        return async (query: { labels?: string[] }) => {
          refuseCriteria(name, query)
          const page = await value.call(source, query)
          return { ...page, tickets: page.tickets.map((hit: TicketSearchHit) => fromLabels(hit)) }
        }
      if (property === 'create')
        return async (draft: TicketDraft, ...args: unknown[]) => {
          refuseWriteLabels(name, draft.labels)
          const { priority, ...rest } = draft
          const label = priority === undefined ? undefined : priorityLabel(priority)
          const write: TicketDraft =
            label === undefined ? rest : { ...rest, labels: [...(rest.labels ?? []), label] }
          return fromLabels(await value.call(source, write, ...args))
        }
      if (property === 'update') return update
      if (property === 'mutateIfRevision')
        return async (id: string, revision: string, mutation: TicketMutation) => {
          if (
            mutation.kind !== 'update' ||
            (mutation.patch.priority === undefined && mutation.patch.labels === undefined)
          )
            return value.call(source, id, revision, mutation)
          if (!revision.trim()) throw new Error('expected revision must be nonblank')
          refuseWriteLabels(name, mutation.patch.labels)
          return guarded(id, revision, mutation.patch)
        }
      return value.bind(source)
    },
  })
}
