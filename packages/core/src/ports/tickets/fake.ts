import { validateTicketTree } from './tree'
import { fileRequestedIds } from './requested-id'
import { ticketRevision, checkTicketRevision } from './revision'
/**
 * In-memory TicketSource for seam tests (SPEC §3.2, §13). Mirrors the policy
 * shape of the real adapters: initiation (listReady/get/claim/create),
 * pre-build grooming writes (update/blockers), and outward projections
 * (comment/transition), all journaled where seam tests need exact evidence.
 */
import type {
  DependencyState,
  Ticket,
  TicketCreateOptions,
  TicketDraft,
  TicketListing,
  TicketSearchPage,
  TicketSearchQuery,
  TicketSource,
  TicketUpdate,
  TicketMutation,
} from '../types'
import { validateTicketUpdate } from './update'
import { normalizeIssueLinks } from './issue-links'
import { pageSearch } from './search'

function cloneTicket(ticket: Ticket, doneState: string): Ticket {
  return {
    kind: ticket.kind ?? 'work',
    ...(ticket.target !== undefined ? { target: ticket.target } : {}),
    revision: ticketRevision(ticket),
    ref: { ...ticket.ref },
    ...(ticket.creationKey !== undefined ? { creationKey: ticket.creationKey } : {}),
    title: ticket.title,
    body: ticket.body,
    state: ticket.state,
    resolved: ticket.state === doneState,
    labels: [...ticket.labels],
    ...(ticket.blockedBy !== undefined ? { blockedBy: [...ticket.blockedBy] } : {}),
    ...(ticket.issueLinks?.length
      ? { issueLinks: ticket.issueLinks.map((link) => ({ ...link })) }
      : {}),
    ...(ticket.priority !== undefined && ticket.priority !== 'normal'
      ? { priority: ticket.priority }
      : {}),
  }
}

export class FakeTicketSource implements TicketSource {
  readonly requestedIds = fileRequestedIds
  readonly name = 'fake'
  readonly integrationTree = true
  readonly issueLinks = true
  readonly priority = true

  async listAll(): Promise<TicketListing> {
    return {
      tickets: [...this.tickets.values()].map((ticket) => cloneTicket(ticket, this.doneState)),
      diagnostics: [],
    }
  }

  /** Journal of every projection sent outward (§13), in call order. */
  readonly comments: Array<{ id: string; body: string }> = []
  readonly transitions: Array<{ id: string; state: string }> = []
  /** Every accepted grooming write, including idempotent blocker retries. */
  readonly updates: Array<{ id: string; patch: TicketUpdate }> = []
  readonly blockerAdds: Array<{ id: string; blockerId: string }> = []
  readonly blockerRemovals: Array<{ id: string; blockerId: string }> = []
  /** Ids claimed, in call order — lets tests assert a blocked ticket was
   * never claimed (§12: gating precedes claim-before-launch). */
  readonly claims: string[] = []
  /** Every `dependencyStates` request, in call order — lets tests assert a
   * dependency-free ticket costs zero port calls. */
  readonly dependencyQueries: string[][] = []

  private readonly tickets = new Map<string, Ticket>()
  private readonly claimed = new Set<string>()
  private readonly idempotency = new Map<string, string>()
  private readonly createState: string
  private readonly doneState: string
  private nextId = 1

  constructor(
    seed: Ticket[] = [],
    opts: {
      /** State assigned by create — proposals land in Triage (SPEC §12). */
      createState?: string
      /** State this fake treats as resolved for dependencies (§13: the
       * adapter owns what "complete" means). */
      doneState?: string
    } = {},
  ) {
    this.doneState = opts.doneState ?? 'Done'
    for (const ticket of seed) {
      this.tickets.set(ticket.ref.id, cloneTicket(ticket, this.doneState))
      if (ticket.creationKey !== undefined) {
        this.idempotency.set(ticket.creationKey, ticket.ref.id)
      }
    }
    this.createState = opts.createState ?? 'Triage'
  }

  /** Seed a ticket after construction — lets a test make one become Ready
   * mid-run, which is how "a single pass does not claim tickets that arrive
   * after its initial selection" (§12) gets a real oracle rather than a
   * vacuous one. */
  add(ticket: Ticket): void {
    this.tickets.set(ticket.ref.id, cloneTicket(ticket, this.doneState))
  }

  /** Delete a ticket from the source, as a tracker deletion would. */
  remove(id: string): void {
    this.tickets.delete(id)
  }

  async listReady(criteria: {
    labels?: string[]
    state?: string
    assignee?: string
  }): Promise<TicketListing> {
    const labels = criteria.labels ?? []
    return {
      tickets: [...this.tickets.values()]
        .filter(
          (ticket) =>
            (criteria.state === undefined || ticket.state === criteria.state) &&
            labels.every((label) => ticket.labels.includes(label)),
        )
        .map((ticket) => cloneTicket(ticket, this.doneState)),
      diagnostics: [],
    }
  }

  async search(query: TicketSearchQuery): Promise<TicketSearchPage> {
    return pageSearch(
      this.name,
      [...this.tickets.values()].map((ticket) => cloneTicket(ticket, this.doneState)),
      query,
    )
  }

  async get(id: string): Promise<Ticket | null> {
    const ticket = this.tickets.get(id)
    return ticket ? cloneTicket(ticket, this.doneState) : null
  }

  /** Claim-before-launch: true once per nonterminal lifecycle stay. A later
   * explicit transition releases the fake claim, but the configured terminal
   * state remains unclaimable and cannot be used as an implicit reopen. */
  async claim(id: string): Promise<boolean> {
    this.claims.push(id)
    const ticket = this.tickets.get(id)
    if (!ticket || ticket.state === this.doneState || this.claimed.has(id)) return false
    this.claimed.add(id)
    ticket.state = 'Doing'
    return true
  }

  async comment(id: string, body: string): Promise<void> {
    this.require(id, 'comment')
    this.comments.push({ id, body })
  }

  async transition(id: string, state: string): Promise<void> {
    const ticket = this.require(id, 'transition')
    ticket.state = state
    this.claimed.delete(id)
    this.transitions.push({ id, state })
  }

  async create(draft: TicketDraft, opts: TicketCreateOptions = {}): Promise<Ticket> {
    if (opts.idempotencyKey !== undefined) {
      const adopted = this.idempotency.get(opts.idempotencyKey)
      if (adopted !== undefined) return cloneTicket(this.require(adopted, 'create'), this.doneState)
    }
    const id = opts.requestedId ?? `fake-${this.nextId++}`
    if (this.tickets.has(id)) throw new Error(`requested ticket id already occupied: ${id}`)
    const canonicalTarget = await validateTicketTree(this, id, draft)
    // Graph reads yield: recheck adoption and occupancy before the in-memory write.
    if (opts.idempotencyKey !== undefined) {
      const adopted = this.idempotency.get(opts.idempotencyKey)
      if (adopted !== undefined) return cloneTicket(this.require(adopted, 'create'), this.doneState)
    }
    if (this.tickets.has(id)) throw new Error(`requested ticket id already occupied: ${id}`)
    const ticket: Ticket = {
      kind: draft.kind ?? 'work',
      ...(canonicalTarget != null ? { target: canonicalTarget } : {}),
      revision: 'pending',
      ref: { source: this.name, id, title: draft.title },
      ...(opts.idempotencyKey !== undefined ? { creationKey: opts.idempotencyKey } : {}),
      title: draft.title,
      body: draft.body,
      state: opts.state ?? this.createState,
      resolved: (opts.state ?? this.createState) === this.doneState,
      labels: [...(draft.labels ?? [])],
      // Recorded verbatim, never discarded — the same contract the real
      // adapters owe (§13).
      ...(draft.blockedBy !== undefined && draft.blockedBy.length > 0
        ? { blockedBy: [...draft.blockedBy] }
        : {}),
      ...(draft.issueLinks?.length ? { issueLinks: normalizeIssueLinks(draft.issueLinks) } : {}),
      ...(draft.priority !== undefined && draft.priority !== 'normal'
        ? { priority: draft.priority }
        : {}),
    }
    this.tickets.set(id, ticket)
    if (opts.idempotencyKey !== undefined) {
      this.idempotency.set(opts.idempotencyKey, id)
    }
    return cloneTicket(ticket, this.doneState)
  }

  async mutateIfRevision(id: string, expected: string, mutation: TicketMutation): Promise<void> {
    const ticket = this.require(id, 'revision-checked write')
    checkTicketRevision(cloneTicket(ticket, this.doneState), expected)
    if (mutation.kind === 'update') await this.applyUpdate(id, mutation.patch, expected)
    else if (mutation.kind === 'transition') await this.transition(id, mutation.state)
    else {
      for (const blocker of mutation.ids) {
        this.require(blocker, 'blocker')
        if (mutation.operation === 'block' && blocker === id)
          throw new Error(`ticket "${id}" cannot block itself`)
      }
      // No await between validation and in-memory batch application.
      const blockers = new Set(ticket.blockedBy ?? [])
      for (const blocker of mutation.ids) {
        if (mutation.operation === 'block') blockers.add(blocker)
        else blockers.delete(blocker)
      }
      ticket.blockedBy = [...blockers]
    }
  }

  async update(id: string, patch: TicketUpdate): Promise<void> {
    await this.applyUpdate(id, patch)
  }

  private async applyUpdate(id: string, patch: TicketUpdate, expected?: string): Promise<void> {
    const validated = validateTicketUpdate(patch)
    const canonicalTarget = await validateTicketTree(this, id, validated)
    const ticket = this.require(id, 'update')
    if (expected !== undefined) checkTicketRevision(cloneTicket(ticket, this.doneState), expected)
    if (validated.kind !== undefined) ticket.kind = validated.kind
    if (canonicalTarget === null) delete ticket.target
    else if (canonicalTarget !== undefined) ticket.target = canonicalTarget

    if (validated.title !== undefined) {
      ticket.title = validated.title
      ticket.ref.title = validated.title
    }
    if (validated.body !== undefined) ticket.body = validated.body
    if (validated.labels !== undefined) ticket.labels = [...validated.labels]
    if (validated.issueLinks?.length) ticket.issueLinks = validated.issueLinks
    else if (validated.issueLinks !== undefined) delete ticket.issueLinks
    if (validated.priority === 'normal') delete ticket.priority
    else if (validated.priority !== undefined) ticket.priority = validated.priority

    this.updates.push({ id, patch: cloneUpdate(validated) })
  }

  async addBlocker(id: string, blockerId: string): Promise<void> {
    const ticket = this.require(id, 'addBlocker')
    if (id === blockerId) {
      throw new Error(`fake ticket source: ticket "${id}" cannot block itself`)
    }
    this.require(blockerId, 'addBlocker')

    this.blockerAdds.push({ id, blockerId })
    if (ticket.blockedBy?.includes(blockerId)) return
    ticket.blockedBy = [...(ticket.blockedBy ?? []), blockerId]
  }

  async removeBlocker(id: string, blockerId: string): Promise<void> {
    const ticket = this.require(id, 'removeBlocker')
    this.blockerRemovals.push({ id, blockerId })

    const remaining = (ticket.blockedBy ?? []).filter((candidate) => candidate !== blockerId)
    if (remaining.length === 0) delete ticket.blockedBy
    else ticket.blockedBy = remaining
  }

  /** Resolution is this fake's own lifecycle: `doneState` and nothing else. */
  async dependencyStates(ids: string[]): Promise<DependencyState[]> {
    this.dependencyQueries.push([...ids])
    return ids.map((id) => {
      const ticket = this.tickets.get(id)
      if (!ticket) return { id, exists: false, resolved: false, blockedBy: [] }
      return {
        id,
        exists: true,
        resolved: ticket.state === this.doneState,
        state: ticket.state,
        blockedBy: [...(ticket.blockedBy ?? [])],
      }
    })
  }

  private require(id: string, operation: string): Ticket {
    const ticket = this.tickets.get(id)
    if (!ticket) {
      throw new Error(`fake ticket source: ${operation} on unknown ticket "${id}"`)
    }
    return ticket
  }
}

function cloneUpdate(patch: TicketUpdate): TicketUpdate {
  return {
    ...(patch.kind !== undefined ? { kind: patch.kind } : {}),
    ...(patch.target !== undefined ? { target: patch.target } : {}),
    ...(patch.title !== undefined ? { title: patch.title } : {}),
    ...(patch.body !== undefined ? { body: patch.body } : {}),
    ...(patch.labels !== undefined ? { labels: [...patch.labels] } : {}),
    ...(patch.issueLinks !== undefined
      ? { issueLinks: patch.issueLinks.map((link) => ({ ...link })) }
      : {}),
    ...(patch.priority !== undefined ? { priority: patch.priority } : {}),
  }
}
