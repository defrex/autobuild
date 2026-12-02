import { AccessError } from '@defrex/autobuild-postgres-store/organizations'
import { z } from 'zod'
import type { TicketGrantStore } from '@defrex/autobuild-postgres-store/ticket-grants'
import { normalizeProjectRepository } from '@defrex/autobuild-postgres-store/projects'
import { OperatorQueryError } from '@defrex/autobuild/operator'
import {
  createMachineAuth,
  MachineAuthError,
  requireMachineAccess,
  type MachineAuth,
  type MachinePrincipal,
  requireProject,
} from './machine-auth'
import { systemClock, type Clock, type TicketSource } from '@defrex/autobuild/plugin-sdk'
import {
  clientIdentityError,
  releaseVersion,
  AUTOBUILD_VERSION_HEADER,
  REMOTE_STORE_PROTOCOL_VERSION_HEADER,
  type ErrorBody,
  type ErrorKind,
} from '@defrex/autobuild/remote-store'
import {
  hostedTicketRequestSchemas,
  TICKET_REVISIONS_HEADER,
  TICKET_REVISIONS_CAPABILITY,
  TicketRevisionConflict,
  TicketRevisionUnsupported,
  mutateTicketIfRevision,
  hostedTicketPolicySchema,
  type HostedTicketPolicy,
  TICKET_TREE_HEADER,
  TICKET_TREE_CAPABILITY,
  TICKET_COMMENTS_HEADER,
  TICKET_COMMENTS_CAPABILITY,
  TICKET_ISSUE_LINKS_HEADER,
  TICKET_ISSUE_LINKS_CAPABILITY,
  TICKET_PRIORITY_HEADER,
  TICKET_PRIORITY_CAPABILITY,
  TICKET_DEPENDENCY_STATE_HEADER,
  TICKET_DEPENDENCY_STATE_CAPABILITY,
  TICKET_POLICY_ROLES_HEADER,
  TICKET_POLICY_ROLES_CAPABILITY,
  TICKET_POLICY_CREATE_LABELS_HEADER,
  TICKET_POLICY_CREATE_LABELS_CAPABILITY,
  TICKET_TARGETING_HEADER,
  TICKET_TARGETING_CAPABILITY,
  TICKET_PAGING_HEADER,
  TICKET_PAGING_CAPABILITY,
  TICKET_SEARCH_HEADER,
  TICKET_SEARCH_CAPABILITY,
  TICKET_COMPLETION_HEADER,
  TICKET_COMPLETION_CAPABILITY,
  TicketCompletionRangeTooBroad,
  usesCompletionCriteria,
  searchTickets,
  TicketSearchCursorInvalid,
  TicketSearchUnsupported,
  projectTicketPolicy,
  TicketIssueLinksUnsupported,
  refuseUnsupportedIssueLinks,
  TicketPriorityUnsupported,
  refuseUnsupportedPriority,
  ticketPriority,
  byPriority,
  TICKET_PRIORITY_LEVELS_HEADER,
  TICKET_PRIORITY_LEVELS_CAPABILITY,
  type HostedTicketContext,
  type HostedTicketOperation,
} from '@defrex/autobuild/hosted-tickets'

export interface TicketServerOptions {
  secret: string
  auth?: MachineAuth
  /** Sees the principal a ticket grant authenticates as; `auth` principals
   * are its own concern. Diagnostic only. */
  observePrincipal?: (req: Request, principal: MachinePrincipal) => void
  sourceFor(
    context: HostedTicketContext,
    principal: MachinePrincipal,
  ): TicketSource | Promise<TicketSource>
  statesFor?: (
    context: HostedTicketContext,
    principal: MachinePrincipal,
    source: TicketSource,
  ) => Promise<string[]>
  grants?: TicketGrantStore
  policy?: {
    get(repo: string): Promise<HostedTicketPolicy | null>
    /** `retain-roles` keeps saved roles a publisher predating them omits, and
     * `retainCreateLabels` a saved `createLabels`; `kept` reports a publish
     * left unchanged rather than erase a role. */
    put(
      repo: string,
      policy: HostedTicketPolicy,
      writer: string,
      options: { mode: 'replace' | 'retain-roles'; retainCreateLabels: boolean },
    ): Promise<{ kept?: string[] } | void>
  }
  /** Receives operator-facing notices, such as a kept legacy policy publish. */
  diagnostic?: (message: string) => void
  clock?: Clock
  /** Observes unexpected source failures without changing their wire response. */
  onInternalError?: (error: unknown, request: Request) => unknown | Promise<unknown>
}

class TicketRequestError extends Error {
  constructor(
    readonly status: number,
    readonly kind: ErrorKind,
    message: string,
  ) {
    super(message)
  }
}

function json(status: number, body: unknown): Response {
  return Response.json(body, { status })
}

function searchUnsupported(error = 'ticket source does not support search'): Response {
  return json(409, {
    kind: 'conflict',
    error,
    code: 'search-unsupported',
  })
}

function failure(status: number, kind: ErrorKind, error: string): Response {
  return json(status, { error, kind } satisfies ErrorBody)
}

/** HTTP face of the TicketSource port. Authentication deliberately runs before
 * JSON parsing and source construction, so denied callers cannot probe either. */
export function createTicketServer(options: TicketServerOptions): {
  fetch(req: Request): Promise<Response>
} {
  const clock = options.clock ?? systemClock

  function identify(req: Request): void {
    const autobuild = req.headers.get(AUTOBUILD_VERSION_HEADER)
    const protocol = req.headers.get(REMOTE_STORE_PROTOCOL_VERSION_HEADER)
    const mismatch = clientIdentityError(autobuild, protocol)
    if (mismatch !== undefined) {
      throw new TicketRequestError(409, 'conflict', mismatch)
    }
  }

  const auth =
    options.auth ??
    createMachineAuth({
      secret: options.secret,
      clock,
      credentials: { authenticate: async () => null },
      projects: { has: async () => false, list: async () => [] },
    })
  async function authenticate(req: Request): Promise<MachinePrincipal> {
    const token = /^Bearer\s+(.+)$/i.exec(req.headers.get('authorization') ?? '')?.[1]
    if (token?.startsWith('abt_')) {
      const grant = await options.grants?.authenticate(token, clock())
      if (!grant) throw new MachineAuthError(401, 'ticket grant expired or revoked')
      const principal: MachinePrincipal = {
        kind: 'ticket-grant',
        repo: grant.repo,
        user: 'ticket-grant',
        grant,
      }
      options.observePrincipal?.(req, principal)
      return principal
    }
    return auth.authenticate(req)
  }
  async function authorize(
    req: Request,
    operation: HostedTicketOperation,
  ): Promise<MachinePrincipal> {
    const principal = await authenticate(req)
    // `list-page` and `search` are operator reads: neither read list names them.
    if (principal.kind === 'ticket-grant') {
      const read = ['get', 'list-ready', 'list-targeting', 'dependency-states', 'states'].includes(
        operation,
      )
      if (read || (principal.grant.kind === 'runner' && operation === 'create')) return principal
      throw new MachineAuthError(403, 'ticket grant cannot perform this operation')
    }
    requireMachineAccess(principal)
    if (principal.kind !== 'delegated') return principal
    const kind = principal.delegation.kind
    const read =
      operation === 'get' ||
      operation === 'list-ready' ||
      operation === 'list-targeting' ||
      operation === 'dependency-states' ||
      operation === 'states'
    if (
      ((kind === 'harvest-runner' || kind === 'harvest-phase') && read) ||
      (kind === 'harvest-runner' && operation === 'create')
    )
      return principal
    throw new MachineAuthError(
      403,
      `delegated ${kind} credential cannot perform ticket operation ${operation}`,
    )
  }

  async function body(req: Request): Promise<unknown> {
    try {
      return await req.json()
    } catch {
      throw new TicketRequestError(400, 'validation', 'request body is not valid JSON')
    }
  }

  async function route(
    req: Request,
    operation: HostedTicketOperation,
    principal: MachinePrincipal,
  ): Promise<Response> {
    const raw = await body(req)
    const parsed = hostedTicketRequestSchemas[operation].safeParse(raw)
    if (!parsed.success) {
      throw new TicketRequestError(
        400,
        'validation',
        `invalid request body: ${parsed.error.message}`,
      )
    }
    const context = { ...parsed.data.context }
    if (context.repo !== undefined) {
      try {
        context.repo = normalizeProjectRepository(context.repo)
      } catch {
        throw new TicketRequestError(
          400,
          'validation',
          'context.repo must name a normalized repository origin',
        )
      }
      requireProject(principal, context.repo)
    }
    if (
      operation === 'create' &&
      (principal.kind === 'ticket-grant' || principal.kind === 'delegated') &&
      hostedTicketRequestSchemas.create.parse(raw).input.options?.requestedId !== undefined
    ) {
      throw new MachineAuthError(403, 'only project or owner authority may request a ticket id')
    }
    const source = await options.sourceFor(context, principal)

    // Both v0.9 and v0.10 use strict ticket decoders without resolution fields.
    // Project only the ticket boundary; current domain values remain authoritative.
    const client = releaseVersion(req.headers.get(AUTOBUILD_VERSION_HEADER))!
    // Released clients decode priority strictly as urgent or normal: they read
    // high and low as normal. Without the priority header, no field at all.
    const levels =
      req.headers.get(TICKET_PRIORITY_LEVELS_HEADER) === TICKET_PRIORITY_LEVELS_CAPABILITY
    const projectedPriority = (value: { priority?: unknown }) => {
      const level = ticketPriority(value)
      return levels ? level : level === 'urgent' ? level : 'normal'
    }
    const ticketResponse = (ticket: Awaited<ReturnType<TicketSource['get']>>) => {
      if (ticket === null) return ticket
      const {
        kind: _kind,
        target: _target,
        revision: _revision,
        comments: _comments,
        issueLinks: _issueLinks,
        priority: _priority,
        resolvedAt: _resolvedAt,
        targetTitle: _targetTitle,
        ...base
      } = ticket
      const completion = req.headers.get(TICKET_COMPLETION_HEADER) === TICKET_COMPLETION_CAPABILITY
      // Capabilities are independent: released strict decoders receive neither field.
      const projected = {
        ...base,
        ...(req.headers.get(TICKET_TREE_HEADER) === TICKET_TREE_CAPABILITY
          ? {
              kind: ticket.kind ?? 'work',
              ...(ticket.target === undefined ? {} : { target: ticket.target }),
              ...(completion && ticket.target !== undefined && ticket.targetTitle !== undefined
                ? { targetTitle: ticket.targetTitle }
                : {}),
            }
          : {}),
        ...(completion && ticket.resolved && ticket.resolvedAt !== undefined
          ? { resolvedAt: ticket.resolvedAt }
          : {}),
        ...(req.headers.get(TICKET_REVISIONS_HEADER) === TICKET_REVISIONS_CAPABILITY
          ? { revision: ticket.revision }
          : {}),
        ...(req.headers.get(TICKET_COMMENTS_HEADER) === TICKET_COMMENTS_CAPABILITY &&
        ticket.comments !== undefined
          ? { comments: ticket.comments }
          : {}),
        ...(req.headers.get(TICKET_ISSUE_LINKS_HEADER) === TICKET_ISSUE_LINKS_CAPABILITY &&
        ticket.issueLinks?.length
          ? { issueLinks: ticket.issueLinks }
          : {}),
        ...(levels || req.headers.get(TICKET_PRIORITY_HEADER) === TICKET_PRIORITY_CAPABILITY
          ? { priority: projectedPriority(ticket) }
          : {}),
      }
      if (client.major !== 0 || client.minor > 10) return projected
      const { resolved: _resolved, blockersResolved: _blockersResolved, ...legacy } = projected
      return legacy
    }

    // Parse again through the operation-specific schema to preserve precise
    // inference in each branch while keeping the shared pre-source validation.
    switch (operation) {
      case 'add-state': {
        const request = hostedTicketRequestSchemas['add-state'].parse(raw)
        if (!source.addState)
          throw new TicketRequestError(
            409,
            'conflict',
            'ticket source does not support state creation',
          )
        return json(
          200,
          await source.addState(
            request.input.name,
            request.input.about === undefined ? {} : { about: request.input.about },
          ),
        )
      }
      case 'mutate-if-revision': {
        const { input } = hostedTicketRequestSchemas['mutate-if-revision'].parse(raw)
        if (input.mutation.kind === 'update') {
          refuseUnsupportedIssueLinks(source, input.mutation.patch)
          refuseUnsupportedPriority(source, input.mutation.patch)
        }
        await mutateTicketIfRevision(source, input.id, input.expectedRevision, input.mutation)
        return json(200, { ok: true })
      }
      case 'states': {
        if (source.listStates) return json(200, await source.listStates())
        const names = options.statesFor ? await options.statesFor(context, principal, source) : []
        const listing = await source.listReady({})
        return json(
          200,
          names.map((name) => ({
            name,
            tickets: listing.tickets.filter((ticket) => ticket.state === name).length,
          })),
        )
      }
      case 'state-counts': {
        // Bounded display counts only; no listing fallback for other sources.
        const { input } = hostedTicketRequestSchemas['state-counts'].parse(raw)
        if (!source.countStates)
          throw new TicketRequestError(
            409,
            'conflict',
            'ticket source does not support state counts',
          )
        return json(200, await source.countStates(input.names))
      }
      case 'list-ready': {
        const request = hostedTicketRequestSchemas['list-ready'].parse(raw)
        const listing = await source.listReady(request.input)
        // Priority order for every client and backing source; a stable in-memory
        // pass over rows already read, idempotent over an ordered listing.
        return json(200, { ...listing, tickets: byPriority(listing.tickets).map(ticketResponse) })
      }
      case 'list-targeting': {
        // Indexed children only; never a filtered full listing, which would hide
        // the project-sized scan this operation exists to avoid.
        const { input } = hostedTicketRequestSchemas['list-targeting'].parse(raw)
        if (!source.listTargeting)
          return json(409, {
            kind: 'conflict',
            error: 'ticket source does not support targeted listing',
            code: 'targeting-unsupported',
          })
        const listing = await source.listTargeting(input.nodeId)
        return json(200, { ...listing, tickets: byPriority(listing.tickets).map(ticketResponse) })
      }
      case 'list-page': {
        // The source's native window only; never a sliced full listing, which
        // would hide the unbounded read this operation exists to avoid. The page
        // arrives ordered, and `newest` is not urgent-first, so it is not resorted.
        const { input } = hostedTicketRequestSchemas['list-page'].parse(raw)
        if (!source.listPage)
          return json(409, {
            kind: 'conflict',
            error: 'ticket source does not support paged listing',
            code: 'paging-unsupported',
          })
        if (usesCompletionCriteria(input.criteria, input.page) && source.completionPaging !== true)
          return json(409, {
            kind: 'conflict',
            error:
              'ticket source does not support completion filters (since, until, excludeLabels, order completed) in paged listing',
            code: 'paging-unsupported',
          })
        let page: Awaited<ReturnType<NonNullable<TicketSource['listPage']>>>
        try {
          page = await source.listPage(input.criteria, input.page)
        } catch (error) {
          if (error instanceof TicketCompletionRangeTooBroad)
            return json(409, {
              kind: 'conflict',
              error: error.message,
              code: 'completion-range-too-broad',
              limit: error.limit,
            })
          throw error
        }
        return json(200, { ...page, tickets: page.tickets.map(ticketResponse) })
      }
      case 'search': {
        // The source's own search only; never a filtered listing, which would
        // hide the project-sized read this operation exists to avoid. Hits are
        // compact and not tickets, so they skip `ticketResponse`. Released
        // clients decode hits strictly without priority.
        const { input } = hostedTicketRequestSchemas.search.parse(raw)
        if (!source.search) return searchUnsupported()
        const page = await searchTickets(source, input)
        return json(200, {
          ...page,
          tickets: page.tickets.map(({ priority, ...hit }) =>
            levels && priority !== undefined ? { ...hit, priority } : hit,
          ),
        })
      }
      case 'get': {
        const request = hostedTicketRequestSchemas.get.parse(raw)
        return json(200, ticketResponse(await source.get(request.input.id)))
      }
      case 'claim': {
        const request = hostedTicketRequestSchemas.claim.parse(raw)
        return json(200, { claimed: await source.claim(request.input.id) })
      }
      case 'comment': {
        const request = hostedTicketRequestSchemas.comment.parse(raw)
        await source.comment(request.input.id, request.input.body)
        return json(200, { ok: true })
      }
      case 'transition': {
        const request = hostedTicketRequestSchemas.transition.parse(raw)
        await source.transition(request.input.id, request.input.state)
        return json(200, { ok: true })
      }
      case 'create': {
        const request = hostedTicketRequestSchemas.create.parse(raw)
        refuseUnsupportedIssueLinks(source, request.input.draft)
        refuseUnsupportedPriority(source, request.input.draft)
        return json(
          201,
          ticketResponse(await source.create(request.input.draft, request.input.options)),
        )
      }
      case 'update': {
        const request = hostedTicketRequestSchemas.update.parse(raw)
        refuseUnsupportedIssueLinks(source, request.input.patch)
        refuseUnsupportedPriority(source, request.input.patch)
        await source.update(request.input.id, request.input.patch)
        return json(200, { ok: true })
      }
      case 'add-blocker': {
        const request = hostedTicketRequestSchemas['add-blocker'].parse(raw)
        await source.addBlocker(request.input.id, request.input.blockerId)
        return json(200, { ok: true })
      }
      case 'remove-blocker': {
        const request = hostedTicketRequestSchemas['remove-blocker'].parse(raw)
        await source.removeBlocker(request.input.id, request.input.blockerId)
        return json(200, { ok: true })
      }
      case 'dependency-states': {
        const request = hostedTicketRequestSchemas['dependency-states'].parse(raw)
        const states = await source.dependencyStates(request.input.ids)
        // Released strict decoders reject `state`; only opted-in clients get it.
        if (req.headers.get(TICKET_DEPENDENCY_STATE_HEADER) === TICKET_DEPENDENCY_STATE_CAPABILITY)
          return json(200, states)
        return json(
          200,
          states.map(({ state: _state, ...rest }) => rest),
        )
      }
    }
  }

  const server = {
    async fetch(req: Request): Promise<Response> {
      try {
        const url = new URL(req.url)
        if (req.method !== 'POST' || !url.pathname.startsWith('/tickets/')) {
          return failure(404, 'not-found', `no route: ${req.method} ${url.pathname}`)
        }
        identify(req)
        if (url.pathname === '/tickets/grants') {
          const principal = await authenticate(req)
          const parsed = z
            .strictObject({
              action: z.enum(['issue', 'renew', 'revoke']),
              repo: z.string().min(1),
              execution: z.string().min(1).optional(),
              kind: z.enum(['runner', 'phase']).optional(),
              id: z.string().optional(),
            })
            .safeParse(await body(req))
          if (!parsed.success || !options.grants)
            throw new TicketRequestError(400, 'validation', 'invalid ticket grant request')
          const input = parsed.data
          try {
            input.repo = normalizeProjectRepository(input.repo)
          } catch {
            throw new TicketRequestError(400, 'validation', 'invalid project repository')
          }
          if (!input.id && principal.kind === 'ticket-grant') input.id = principal.grant.id
          requireProject(principal, input.repo)
          const project = principal.kind === 'project' || principal.kind === 'admin'
          if (input.action === 'issue') {
            if (
              !input.execution ||
              !input.kind ||
              (project && input.kind !== 'runner') ||
              (principal.kind === 'ticket-grant' &&
                input.execution !== principal.grant.execution) ||
              (!project &&
                !(
                  principal.kind === 'ticket-grant' &&
                  principal.grant.kind === 'runner' &&
                  input.kind === 'phase'
                ))
            )
              throw new MachineAuthError(403, 'ticket grant issuance forbidden')
            return json(
              201,
              await options.grants.issue(
                input.repo,
                input.execution,
                input.kind,
                principal.kind === 'ticket-grant' ? principal.grant : null,
                clock(),
              ),
            )
          }
          if (
            !input.id ||
            (!project &&
              !(
                principal.kind === 'ticket-grant' &&
                principal.grant.id === input.id &&
                principal.grant.kind === 'runner'
              ))
          )
            throw new MachineAuthError(403, 'ticket grant administration forbidden')
          if (input.action === 'renew') await options.grants.renew(input.id, input.repo, clock())
          else await options.grants.revoke(input.id, input.repo)
          return json(200, { ok: true })
        }
        if (url.pathname === '/tickets/policy') {
          const principal = await authenticate(req)
          const raw = await body(req)
          const envelope = z
            .strictObject({
              context: z.strictObject({
                teamKey: z.string().min(1),
                repo: z.string().min(1).optional(),
                claimedState: z.string().optional(),
                createState: z.string().optional(),
              }),
              input: hostedTicketPolicySchema.nullable(),
            })
            .safeParse(raw)
          if (!envelope.success)
            throw new TicketRequestError(
              400,
              'validation',
              `invalid ticket policy envelope: ${envelope.error.issues.map((issue) => issue.message).join('; ')}`,
            )
          const rolesAware =
            req.headers.get(TICKET_POLICY_ROLES_HEADER) === TICKET_POLICY_ROLES_CAPABILITY
          const createLabelsAware =
            req.headers.get(TICKET_POLICY_CREATE_LABELS_HEADER) ===
            TICKET_POLICY_CREATE_LABELS_CAPABILITY
          const repo =
            envelope.data.context.repo ?? (principal.kind !== 'admin' ? principal.repo : undefined)
          if (!repo || !options.policy)
            throw new MachineAuthError(403, 'registered project policy is required')
          requireProject(principal, repo)
          if (envelope.data.input === null) {
            if (
              principal.kind === 'internal' ||
              (principal.kind === 'delegated' &&
                !['harvest-runner', 'harvest-phase'].includes(principal.delegation.kind))
            )
              throw new MachineAuthError(403, 'credential cannot read ticket policy')
            const policy = await options.policy.get(repo)
            return json(200, policy && projectTicketPolicy(policy, rolesAware, createLabelsAware))
          }
          if (principal.kind !== 'project' && principal.kind !== 'admin')
            throw new MachineAuthError(
              403,
              'only project or owner authority may publish ticket policy',
            )
          // A publisher predating the roles never erases them: absent roles keep
          // their saved values, and a colliding publish keeps the saved policy.
          // One predating createLabels likewise keeps the saved createLabels.
          const published = await options.policy.put(repo, envelope.data.input, principal.user, {
            mode: rolesAware ? 'replace' : 'retain-roles',
            retainCreateLabels: !createLabelsAware,
          })
          if (published?.kept)
            (options.diagnostic ?? console.warn)(
              `policy publication kept for ${repo}: ${published.kept.join('; ')}`,
            )
          return json(200, { ok: true })
        }
        const operation = url.pathname.slice('/tickets/'.length) as HostedTicketOperation
        if (!Object.hasOwn(hostedTicketRequestSchemas, operation)) {
          return failure(404, 'not-found', `no route: ${req.method} ${url.pathname}`)
        }
        const principal = await authorize(req, operation)
        return await route(req, operation, principal)
      } catch (error) {
        if (error instanceof TicketRevisionConflict)
          return json(409, {
            kind: 'conflict',
            error: error.message,
            id: error.id,
            expectedRevision: error.expectedRevision,
            currentRevision: error.currentRevision,
          })
        if (error instanceof TicketRevisionUnsupported)
          return failure(409, 'conflict', error.message)
        if (error instanceof TicketIssueLinksUnsupported)
          return json(409, {
            kind: 'conflict',
            error: error.message,
            code: 'issue-links-unsupported',
          })
        if (error instanceof TicketPriorityUnsupported)
          return json(409, {
            kind: 'conflict',
            error: error.message,
            code: 'priority-unsupported',
          })
        if (error instanceof TicketSearchUnsupported) return searchUnsupported(error.message)
        if (error instanceof TicketSearchCursorInvalid)
          return json(400, {
            kind: 'validation',
            error: error.message,
            code: 'search-cursor-invalid',
            cursor: error.cursor,
          })
        if (error instanceof OperatorQueryError)
          return json(409, { kind: 'conflict', error: error.message, code: error.code })
        if (error instanceof MachineAuthError || error instanceof AccessError)
          return failure(error.status, 'auth', error.message)
        if (error instanceof TicketRequestError) {
          return failure(error.status, error.kind, error.message)
        }
        // Only the message crosses the trust boundary; causes and stacks never do.
        const message = error instanceof Error ? error.message : 'ticket backend failed'
        if (
          /^database ticket source: (?:invalid state name|a state purpose|state |unknown state|ambiguous state)/.test(
            message,
          )
        ) {
          return failure(400, 'validation', message)
        }
        // Tree refusals are caller mistakes, including the transaction-local
        // PostgreSQL wording and the shared TicketSource validator wording.
        const treeValidationFailure =
          /^(?:kind must be work or node|target must not be blank)$/.test(message) ||
          /^target .+ (?:is not a node|would create a cycle(?: \(or has a cyclic ancestor chain\))?|does not exist in the configured .+ source|is in a different source)$/.test(
            message,
          ) ||
          /^cannot (?:demote node: ticket .+ targets it|change node .+ to work: ticket .+ targets it)$/.test(
            message,
          )
        if (treeValidationFailure) return failure(400, 'validation', message)
        const notFound = /unknown (?:ticket|issue)|not found/i.test(message)
        // These are intentional domain feedback from TicketSource implementations.
        // Their historical standalone mapping remains unchanged.
        const expectedDomainFailure =
          message.startsWith('invalid ticket update') || message.includes('cannot block itself')
        if (!notFound && !expectedDomainFailure && options.onInternalError !== undefined) {
          try {
            await options.onInternalError(error, req)
          } catch {
            // Diagnostics must never replace the protocol response.
          }
        }
        return failure(notFound ? 404 : 500, notFound ? 'not-found' : 'internal', message)
      }
    },
  }
  return {
    // Every ticket response, failures included, advertises issue-link,
    // priority, priority-level, policy-role, policy create-label, targeted-listing,
    // paged-listing, search and completion-listing support so a current client can recognize an
    // older server's strict-schema refusal or missing route.
    async fetch(req: Request): Promise<Response> {
      const response = await server.fetch(req)
      const headers = new Headers(response.headers)
      headers.set(TICKET_ISSUE_LINKS_HEADER, TICKET_ISSUE_LINKS_CAPABILITY)
      headers.set(TICKET_PRIORITY_HEADER, TICKET_PRIORITY_CAPABILITY)
      headers.set(TICKET_PRIORITY_LEVELS_HEADER, TICKET_PRIORITY_LEVELS_CAPABILITY)
      headers.set(TICKET_POLICY_ROLES_HEADER, TICKET_POLICY_ROLES_CAPABILITY)
      headers.set(TICKET_POLICY_CREATE_LABELS_HEADER, TICKET_POLICY_CREATE_LABELS_CAPABILITY)
      headers.set(TICKET_TARGETING_HEADER, TICKET_TARGETING_CAPABILITY)
      headers.set(TICKET_PAGING_HEADER, TICKET_PAGING_CAPABILITY)
      headers.set(TICKET_SEARCH_HEADER, TICKET_SEARCH_CAPABILITY)
      headers.set(TICKET_COMPLETION_HEADER, TICKET_COMPLETION_CAPABILITY)
      return new Response(response.body, { status: response.status, headers })
    },
  }
}
