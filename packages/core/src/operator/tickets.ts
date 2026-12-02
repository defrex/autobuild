import {
  currentTicketRef,
  readTicketMigrations,
  resolveTicketRef,
} from '../kernel/ticket-migrations'
import { updateTicketTarget } from '../kernel/node-parent'
import { normalizeIssueLinks, type IssueLinkInput } from '../ports/tickets/issue-links'
import { byPriority, namedPriority } from '../ports/tickets/priority'
import { creationAssignees } from '../ports/tickets/assignees'
import { creationLabels } from '../ports/tickets/labels'
import type { IssueLink, TicketSearchPage } from '../ports/types'
import { searchTickets } from '../ports/tickets/search'
import {
  matchesPageCriteria,
  orderCompleted,
  usesCompletionCriteria,
} from '../ports/tickets/completion'
import {
  projectTicketTree,
  compatibleTicketSource,
  type TicketTreeEntry,
} from '../ports/tickets/tree'
import { readBuildFacts } from '../store/reduced-reads'
import { samplePinnedAssets, preparePinnedAssets } from '../store/ticket-assets'
import type { TicketRef } from '../ontology'
import type { Config } from '../config/schema'
import {
  TicketOperationError,
  changeBlockers,
  createTicket,
  moveTicket,
  moveTicketToRole,
  requireTicket,
  updateTicket,
} from '../ports/tickets/operations'
import type {
  DependencyState,
  Ticket,
  TicketSource,
  TicketUpdate,
  TicketPage,
  TicketPageCriteria,
  TicketPageListing,
} from '../ports/types'
import type { BuildStore } from '../store/types'
import { ticketLifecycle, type TicketMoveRole } from '../ports/tickets/lifecycle'
import { effectiveConfig } from './query'
import { listOperatorTicketAssets, type OperatorTicketAsset } from './ticket-asset-list'

export interface OperatorTicketContext {
  repo: string
  tickets: Config['tickets']
  baseBranch?: string
  teamKey: string
  claimedState?: string
  createState?: string
}

export interface OperatorTicketBackend {
  supportsNodeRetarget?(context: OperatorTicketContext): Promise<boolean>

  contextFor?(repo: string): Promise<OperatorTicketContext>
  sourceFor(context: OperatorTicketContext): TicketSource | Promise<TicketSource>
  statesFor(context: OperatorTicketContext, source: TicketSource): string[] | Promise<string[]>
}

export interface OperatorTicketQueue<T = Ticket> {
  states: string[]
  /** Full tickets, or summaries without `body`/`comments` when `summary`. */
  tickets: T[]
  diagnostics: string[]
  /** The filters actually applied, including a defaulted state. */
  criteria: {
    state?: string
    labels?: string[]
    excludeLabels?: string[]
    since?: string
    until?: string
  }
  /** Effective repository lifecycle names; clients must not invent provider states. */
  triageState: string
  readyState: string
  doneState: string
  /** Tickets matching the criteria before `page` sliced them. */
  total: number
}

/** A window over a listing. `oldest` (default) is dispatch order: urgent first,
 * then the source's order; `newest` is newest filed first, regardless of urgency;
 * `completed` is most recently completed first, then the rest newest filed first. */
export type OperatorTicketPage = TicketPage

export interface OperatorTicketBuild {
  slug: string
  status: string
  updatedAt: string
  link: string
}

export interface OperatorTicketDetail {
  ticket: Ticket
  blockers: DependencyState[]
  build: OperatorTicketBuild | null
}

/** `tickets.get` and the ticket detail route: the detail plus the ticket's
 * current assets, listed as `ab ticket show --json` lists them. */
export type OperatorTicketView = OperatorTicketDetail & { assets: OperatorTicketAsset[] }

function contextFor(config: Config, repo: string): OperatorTicketContext {
  const tickets = config.tickets
  return {
    repo,
    baseBranch: config.baseBranch,
    tickets,
    teamKey: tickets.teamKey ?? '',
    ...(tickets.claimedState !== undefined ? { claimedState: tickets.claimedState } : {}),
    ...(tickets.createState !== undefined ? { createState: tickets.createState } : {}),
  }
}

export async function openOperatorTickets(opts: {
  store: BuildStore
  repo: string
  backend: OperatorTicketBackend
}): Promise<{ context: OperatorTicketContext; source: TicketSource }> {
  const context = opts.backend.contextFor
    ? await opts.backend.contextFor(opts.repo)
    : contextFor((await effectiveConfig(opts.store, opts.repo)).config, opts.repo)
  return { context, source: compatibleTicketSource(await opts.backend.sourceFor(context)) }
}

/** Lazily open a repository's operator tickets once for a build control:
 * node merge completeness needs the source and the configured rejected role,
 * and only the land path reaches either. */
export function operatorControlTickets(opts: {
  store: BuildStore
  repo: string
  backend: OperatorTicketBackend | undefined
}): {
  ticketSource: () => Promise<TicketSource>
  rejectedState: () => Promise<string | undefined>
} {
  let opened: ReturnType<typeof openOperatorTickets> | undefined
  const tickets = () => {
    const backend = opts.backend
    if (!backend) throw new Error('ticket source unavailable')
    opened ??= openOperatorTickets({ store: opts.store, repo: opts.repo, backend })
    return opened
  }
  return {
    ticketSource: async () => (await tickets()).source,
    rejectedState: async () => ticketLifecycle((await tickets()).context.tickets).rejected,
  }
}

/** Text search over the configured source in every state unless `state` is
 * given. A source without search refuses with `TicketSearchUnsupported`
 * before any ticket read; nothing falls back to a listing. */
export async function searchOperatorTickets(opts: {
  store: BuildStore
  repo: string
  backend: OperatorTicketBackend
  query: string
  state?: string
  labels?: string[]
  limit?: number
  cursor?: string
}): Promise<TicketSearchPage> {
  const { source } = await openOperatorTickets(opts)
  const page = await searchTickets(source, {
    text: opts.query,
    ...(opts.state !== undefined ? { state: opts.state } : {}),
    ...(opts.labels !== undefined ? { labels: opts.labels } : {}),
    ...(opts.limit !== undefined ? { limit: opts.limit } : {}),
    ...(opts.cursor !== undefined ? { cursor: opts.cursor } : {}),
  })
  // Operator outputs name every hit's priority, `normal` included.
  return { ...page, tickets: page.tickets.map(namedPriority) }
}

/** `tickets.list` with `summary`: a ticket without its body and comments. */
export type OperatorTicketSummary = Omit<Ticket, 'body' | 'comments'>

export interface OperatorTicketListOptions {
  store: BuildStore
  repo: string
  backend: OperatorTicketBackend
  state?: string
  labels?: string[]
  /** Omit tickets carrying any of these labels. */
  excludeLabels?: string[]
  /** Half-open completion range over `resolvedAt`; either bound defaults the
   * state to the effective done state. */
  since?: string
  until?: string
  /** Omit every item's `body` and `comments`. */
  summary?: boolean
  page?: OperatorTicketPage
}

export async function listOperatorTickets(
  opts: OperatorTicketListOptions & { summary: true },
): Promise<OperatorTicketQueue<OperatorTicketSummary>>
export async function listOperatorTickets(
  opts: OperatorTicketListOptions & { summary?: false | undefined },
): Promise<OperatorTicketQueue>
export async function listOperatorTickets(
  opts: OperatorTicketListOptions,
): Promise<OperatorTicketQueue<Ticket | OperatorTicketSummary>>
export async function listOperatorTickets(
  opts: OperatorTicketListOptions,
): Promise<OperatorTicketQueue<Ticket | OperatorTicketSummary>> {
  const { context, source } = await openOperatorTickets(opts)
  const lifecycle = ticketLifecycle(context.tickets)
  const triageState = lifecycle.triage
  const readyState = context.tickets.readyState
  const ranged = opts.since !== undefined || opts.until !== undefined
  // The operator surface is a grooming queue. Unlike the CLI's ticket list,
  // labels narrow the default state instead of replacing its lifecycle gate.
  // A completion range only matches completed tickets, so it defaults to done.
  const criteria: TicketPageCriteria = {
    state: opts.state ?? (ranged ? lifecycle.done : triageState),
    ...(opts.labels !== undefined ? { labels: opts.labels } : {}),
    // An empty exclusion is no criterion: omitting it keeps the request
    // within what a service predating completion criteria accepts.
    ...(opts.excludeLabels?.length ? { excludeLabels: opts.excludeLabels } : {}),
    ...(opts.since !== undefined ? { since: new Date(opts.since).toISOString() } : {}),
    ...(opts.until !== undefined ? { until: new Date(opts.until).toISOString() } : {}),
  }
  const completion = usesCompletionCriteria(criteria, opts.page)
  const nativePage =
    opts.page !== undefined &&
    source.listPage !== undefined &&
    (!completion || source.completionPaging === true)
  // A native refusal (TicketCompletionRangeTooBroad) propagates: falling back
  // would perform the unbounded read the cap exists to prevent.
  const [listing, states] = await Promise.all([
    nativePage
      ? source.listPage!(criteria, opts.page!)
      : source.listReady({
          state: criteria.state,
          ...(criteria.labels !== undefined ? { labels: criteria.labels } : {}),
        }),
    opts.backend.statesFor(context, source),
  ])
  let tickets: Ticket[]
  let total: number
  if (nativePage) {
    // Native pages arrive filtered and ordered.
    tickets = listing.tickets
    total = (listing as TicketPageListing).total
  } else {
    // The fallback matches a native page: listReady is in the source's filing
    // order, so reversing it is newest filed first.
    const matching = completion
      ? listing.tickets.filter((ticket) => matchesPageCriteria(ticket, criteria))
      : listing.tickets
    const ordered =
      opts.page?.order === 'completed'
        ? orderCompleted(matching)
        : opts.page?.order === 'newest'
          ? [...matching].reverse()
          : byPriority(matching)
    const offset = opts.page?.offset ?? 0
    tickets = opts.page ? ordered.slice(offset, offset + opts.page.limit) : ordered
    total = matching.length
  }
  const titled = await withTargetTitles(source, tickets, listing.tickets)
  return {
    states,
    tickets: titled.map((ticket) => {
      const named = namedPriority(ticket)
      if (!opts.summary) return named
      const { body: _body, comments: _comments, ...summary } = named
      return summary
    }),
    diagnostics: listing.diagnostics,
    criteria: {
      state: criteria.state,
      ...(criteria.labels !== undefined ? { labels: criteria.labels } : {}),
      ...(criteria.excludeLabels !== undefined ? { excludeLabels: criteria.excludeLabels } : {}),
      ...(criteria.since !== undefined ? { since: criteria.since } : {}),
      ...(criteria.until !== undefined ? { until: criteria.until } : {}),
    },
    triageState,
    readyState,
    doneState: lifecycle.done,
    total,
  }
}

/** Fill `targetTitle` for children whose source did not answer it: first
 * from tickets already in hand, then one `get` per remaining distinct parent,
 * bounded by the page. A failed or absent parent leaves the title absent. */
async function withTargetTitles(
  source: TicketSource,
  tickets: Ticket[],
  inHand: readonly Ticket[],
): Promise<Ticket[]> {
  const missing = tickets.filter(
    (ticket) => ticket.target !== undefined && ticket.targetTitle === undefined,
  )
  if (!missing.length) return tickets
  const titles = new Map<string, string>()
  for (const ticket of [...inHand, ...tickets])
    titles.set(ticket.ref.id, ticket.ref.title ?? ticket.title)
  const unknown = [...new Set(missing.map((ticket) => ticket.target!))].filter(
    (id) => !titles.has(id),
  )
  await Promise.all(
    unknown.map(async (id) => {
      try {
        const parent = await source.get(id)
        if (parent) titles.set(id, parent.ref.title ?? parent.title)
      } catch {
        /* the title is optional; the listing stands without it */
      }
    }),
  )
  return tickets.map((ticket) => {
    if (ticket.target === undefined || ticket.targetTitle !== undefined) return ticket
    const title = titles.get(ticket.target)
    return title === undefined ? ticket : { ...ticket, targetTitle: title }
  })
}

async function matchingBuild(
  store: BuildStore,
  repo: string,
  id: string,
  source: TicketSource,
  configuredSource: string,
): Promise<OperatorTicketBuild | null> {
  const candidates = await store.listBuildsForRepo(repo)
  if (!candidates.length) return null
  const migrations = await readTicketMigrations(store, repo)
  const normalized = []
  for (const record of candidates) {
    if (!record.ticket) continue
    try {
      const ref = resolveTicketRef(
        migrations,
        record.ticket,
        source.name === 'database' && configuredSource === 'hosted' ? 'hosted' : source.name,
        record.slug,
      )
      normalized.push({ record, ref })
    } catch {
      /* unrelated historical source has no current ticket association */
    }
  }
  const matches = normalized.filter(({ ref }) => ref.id === id).map(({ record }) => record)
  if (!matches.length && source.name === 'hosted') {
    // Readable refs already identify tickets; only legacy local-store refs need aliases.
    const aliases = new Map<string, string | null>()
    try {
      for (const { record, ref } of normalized) {
        if (!/^ticket-[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(ref.id))
          continue
        if (!aliases.has(ref.id)) aliases.set(ref.id, (await source.get(ref.id))?.ref.id ?? null)
        if (aliases.get(ref.id) === id) matches.push(record)
      }
    } catch {
      /* optional alias association must not undo a successful mutation */
    }
  }
  const projected = await Promise.all(
    matches.map(async (record) => ({
      record,
      state: (await readBuildFacts(store, record.slug)).value.state,
    })),
  )
  projected.sort((a, b) => {
    const aActive = a.state.status !== 'done' && a.state.status !== 'aborted'
    const bActive = b.state.status !== 'done' && b.state.status !== 'aborted'
    if (aActive !== bActive) return aActive ? -1 : 1
    return b.record.updatedAt.localeCompare(a.record.updatedAt)
  })
  const found = projected[0]
  return found
    ? {
        slug: found.record.slug,
        status: found.state.status,
        updatedAt: found.record.updatedAt,
        link: `#build-${encodeURIComponent(found.record.slug)}`,
      }
    : null
}

export async function getOperatorTicket(opts: {
  store: BuildStore
  repo: string
  backend: OperatorTicketBackend
  id: string
}): Promise<OperatorTicketView> {
  const { source, context } = await openOperatorTickets(opts)
  const ticket = await requireTicket(source, opts.id)
  const blockers = await source.dependencyStates(ticket.blockedBy ?? [])
  return {
    ticket: namedPriority(ticket),
    blockers,
    build: await matchingBuild(
      opts.store,
      opts.repo,
      ticket.ref.id,
      source,
      context.tickets.source,
    ),
    // Keyed by the id as given, as `ab ticket show` keys it.
    assets: await listOperatorTicketAssets(opts.store, source, opts.repo, opts.id),
  }
}

type OperatorTicketPatch = Omit<TicketUpdate, 'issueLinks'> & { issueLinks?: IssueLinkInput[] }

/** Operator inputs may omit intent; the port carries an explicit `closes` default. */
function issueLinkDefaults<T extends { issueLinks?: IssueLinkInput[] }>(
  input: T,
): Omit<T, 'issueLinks'> & { issueLinks?: IssueLink[] } {
  const { issueLinks, ...rest } = input
  return issueLinks === undefined ? rest : { ...rest, issueLinks: normalizeIssueLinks(issueLinks) }
}

export async function mutateOperatorTicket(opts: {
  store: BuildStore
  repo: string
  backend: OperatorTicketBackend
  operation:
    | {
        kind: 'create'
        ticketKind?: import('../ports/types').TicketKind
        target?: string | null
        title: string
        body: string
        labels?: string[]
        state?: string
        blockedBy?: string[]
        issueLinks?: IssueLinkInput[]
        priority?: import('../ports/types').TicketPriority
        assignees?: string[]
      }
    | {
        kind: 'update'
        id: string
        patch: OperatorTicketPatch
        expectedRevision?: string
      }
    | ({ kind: 'move'; id: string; expectedRevision?: string } & (
        | { state: string; role?: undefined }
        | { role: TicketMoveRole; state?: undefined }
      ))
    | { kind: 'block' | 'unblock'; id: string; blockerIds: string[]; expectedRevision?: string }
}): Promise<OperatorTicketDetail> {
  const { source, context } = await openOperatorTickets(opts)
  const operation = opts.operation
  if (operation.kind === 'update') await requireTicket(source, operation.id)
  const ticket =
    operation.kind === 'create'
      ? await createTicket(
          source,
          issueLinkDefaults({
            ...operation,
            kind: operation.ticketKind,
            assignees: creationAssignees(context.tickets, operation.assignees),
            labels: creationLabels(context.tickets, operation.labels),
          }),
        )
      : operation.kind === 'update'
        ? (await (operation.patch.target === undefined
            ? updateTicket(
                source,
                operation.id,
                issueLinkDefaults(operation.patch),
                true,
                operation.expectedRevision,
              )
            : updateTicketTarget(
                {
                  store: opts.store,
                  repo: opts.repo,
                  source,
                  configuredSource: context.tickets.source,
                  root:
                    context.baseBranch ??
                    (
                      await effectiveConfig(opts.store, opts.repo)
                    ).config.baseBranch,
                  supportsRetarget: async () => {
                    if (opts.backend.supportsNodeRetarget)
                      return opts.backend.supportsNodeRetarget(context)
                    const config = (await effectiveConfig(opts.store, opts.repo)).config
                    return config.forge === 'github' || config.forge === 'local-git'
                  },
                },
                operation.id,
                issueLinkDefaults(operation.patch),
                operation.expectedRevision,
              )))!
        : operation.kind === 'move'
          ? operation.role !== undefined
            ? await moveTicketToRole(
                source,
                context.tickets,
                operation.id,
                operation.role,
                operation.expectedRevision,
              )
            : await moveTicket(source, operation.id, operation.state, operation.expectedRevision)
          : await changeBlockers(
              source,
              operation.id,
              operation.blockerIds,
              operation.kind,
              operation.expectedRevision,
            )
  const blockers = await source.dependencyStates(ticket.blockedBy ?? [])
  return {
    ticket: namedPriority(ticket),
    blockers,
    build: await matchingBuild(
      opts.store,
      opts.repo,
      ticket.ref.id,
      source,
      context.tickets.source,
    ),
  }
}

export async function prepareOperatorTicketAssets(opts: {
  store: BuildStore
  repo: string
  backend?: OperatorTicketBackend
  ref: TicketRef
}) {
  if (!opts.backend) {
    if (opts.ref.source !== 'hosted') return samplePinnedAssets(opts.store, opts.repo, opts.ref.id)
    throw new Error('ticket operator backend is not configured')
  }
  const { context, source } = await openOperatorTickets({ ...opts, backend: opts.backend })
  const ref = await currentTicketRef(opts.store, opts.repo, context.tickets.source, opts.ref)
  return preparePinnedAssets(source, opts.store, opts.repo, ref.id)
}

export async function listOperatorTicketStates(opts: {
  store: BuildStore
  repo: string
  backend: OperatorTicketBackend
}) {
  const { source } = await openOperatorTickets(opts)
  if (!source.listStates)
    throw new TicketOperationError('refusal', `state discovery is not supported by ${source.name}`)
  return source.listStates()
}

export async function createOperatorTicketState(opts: {
  store: BuildStore
  repo: string
  backend: OperatorTicketBackend
  name: string
  about?: string
}) {
  const { source } = await openOperatorTickets(opts)
  if (!source.addState)
    throw new TicketOperationError('refusal', `state creation is not supported by ${source.name}`)
  try {
    return await source.addState(opts.name, opts.about === undefined ? {} : { about: opts.about })
  } catch (error) {
    throw new TicketOperationError(
      'refusal',
      error instanceof Error ? error.message : String(error),
    )
  }
}

/** Exhaustive source tree, including resolved tickets and listing diagnostics. */
export async function readTicketTree(source: TicketSource, root: string) {
  source = compatibleTicketSource(source)
  if (!source.listAll)
    throw new Error(
      `${source.name} cannot enumerate all tickets; use a source with listAll support`,
    )
  const listing = await source.listAll()
  const tree = projectTicketTree(listing.tickets, root)
  // Tree outputs name every ticket's priority, `normal` included.
  return { ...tree, children: namedTree(tree.children), diagnostics: listing.diagnostics }
}

function namedTree(entries: TicketTreeEntry[]): TicketTreeEntry[] {
  return entries.map((entry) => ({
    ...entry,
    ticket: namedPriority(entry.ticket),
    children: namedTree(entry.children),
  }))
}

export async function getOperatorTicketTree(opts: {
  store: BuildStore
  repo: string
  backend: OperatorTicketBackend
}) {
  const { context, source } = await openOperatorTickets(opts)
  if (!context.baseBranch) throw new Error('Repository base branch unavailable')
  return readTicketTree(source, context.baseBranch)
}
