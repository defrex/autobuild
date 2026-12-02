import { AccessError } from '@defrex/autobuild-postgres-store/organizations'
import { withRepositoryReads } from '@defrex/autobuild-postgres-store/request-context'
import {
  TicketAssigneesUnsupported,
  TicketIssueLinksUnsupported,
  TicketPriorityUnsupported,
  TicketRevisionConflict,
  TicketRevisionUnsupported,
} from '@defrex/autobuild/hosted-tickets'
import {
  createMachineAuth,
  MachineAuthError,
  requireProject,
  type MachineAuth,
} from './machine-auth'
import type { ProjectRegistryReader } from '@defrex/autobuild-postgres-store/projects'
import type { ZodType } from 'zod'
import {
  systemClock,
  TicketAssetValidationError,
  type BuildStore,
  type Clock,
} from '@defrex/autobuild/plugin-sdk'
import {
  BuildFeedUnsupportedError,
  BuildFeedValidationError,
  clientIdentityError,
  AUTOBUILD_VERSION_HEADER,
  parseBuildPageLimitParam,
  REMOTE_STORE_PROTOCOL_VERSION_HEADER,
} from '@defrex/autobuild/remote-store'
import {
  answerRequestSchema,
  buildControlRequestSchema,
  BuildControlError,
  type BuildControlAction,
  buildListScopeSchema,
  buildRegistry,
  bulkControlRequestSchema,
  bulkControlRepository,
  BulkWalkError,
  RouteRefusalError,
  requestNodeRestack,
  controlBuild,
  operatorControlTickets,
  controlHarvestRun,
  effectiveStatus,
  getHarvestStatus,
  getOperatorBuild,
  getOperatorDashboard,
  prepareOperatorTicketAssets,
  listOperatorTicketStates,
  createOperatorTicketState,
  getOperatorTicket,
  getRepositoryStatus,
  harvestControlRequestSchema,
  listOperatorBuilds,
  listOperatorMergedBuilds,
  listOperatorTickets,
  mutateOperatorTicket,
  OperatorControlError,
  OperatorQueryError,
  readBuildFacts,
  RegistryError,
  type OperatorToolRegistry,
  sessionApprovalRequestSchema,
  sessionCreateRequestSchema,
  sessionMessageRequestSchema,
  sessionWakeRequestSchema,
  setRepositorySetting,
  controlTicketStart,
  settingRequestSchema,
  type OperatorSandboxResolver,
  type OperatorSandboxService,
  type OperatorTicketBackend,
  type ToolEntry,
  TicketOperationError,
  ticketBlockerRequestSchema,
  ticketCreateRequestSchema,
  ticketStateCreateRequestSchema,
  ticketMoveRequestSchema,
  ticketPageSchema,
  ticketStartRequestSchema,
  ticketUpdateRequestSchema,
  toggleHarvestGate,
  toggleRepositorySetting,
  type CanonicalSkillBundle,
} from '@defrex/autobuild/operator'
import {
  answerOperatorApproval,
  archiveOperatorSession,
  createOperatorSession,
  getOperatorSession,
  listOperatorSessions,
  OperatorSessionError,
  postOperatorMessage,
  readOperatorTurnStream,
  setOperatorWake,
} from './operator-sessions'
/** The request-scoped Vercel SDK credential the routes thread into the
 * sandbox backend composition (AUT-584): the same shape the hosted
 * dispatcher threads. A Vercel Function carries its OIDC token on the
 * request's `x-vercel-oidc-token` header, never in `process.env`. */
export interface OperatorRequestCredentials {
  oidcToken?: string
}

export interface OperatorServerOptions {
  projects: ProjectRegistryReader
  store: BuildStore
  secret: string
  auth?: MachineAuth
  clock?: Clock
  /** Hosted ticket capability. Omitted deployments retain build-only operator routes. */
  ticketBackend?: OperatorTicketBackend
  /** The canonical skill loader for the context tools (default: the
   * serving distribution's `skills/` tree); tests inject one. */
  canonicalSkills?: () => Promise<CanonicalSkillBundle>
  /** Static operator-sandbox backend (AUT-340), consulted only by the
   * session-archive route: archiving an operator's last open session for a
   * repository releases their sandbox environment. It is never fed into the
   * tool registry. When `sandboxResolver` is present it wins. */
  sandbox?: OperatorSandboxService
  /** Per-call sandbox resolution (#1219): the deployment's gate and backend
   * cache. When set, the registry serves the `sandbox.*` tools for its
   * `canPublish` capability and each tool call resolves its backend with the
   * request's credentials; a closed gate refuses with a typed
   * `sandbox-<reason>` code. The archive route resolves through it too, and
   * a refusal there only degrades — no release, and the archive still
   * succeeds. The resolver owns every backend's lifetime. */
  sandboxResolver?: Pick<OperatorSandboxResolver, 'canPublish' | 'resolve'>
  /** Observes unexpected backing-store failures without exposing them over HTTP. */
  onInternalError?: (error: unknown, request: Request) => unknown | Promise<unknown>
}

class HttpError extends Error {
  constructor(
    readonly status: number,
    readonly kind: 'validation' | 'auth' | 'not-found' | 'conflict',
    message: string,
  ) {
    super(message)
  }
}

/** The registry failure kinds map onto HTTP statuses deterministically; the
 * failure body itself round-trips unchanged (same shape as every route's). */
export const REGISTRY_ERROR_STATUS: Record<string, number> = {
  validation: 400,
  auth: 403,
  'not-found': 404,
  conflict: 409,
  refusal: 409,
  internal: 500,
}

function json(status: number, value: unknown): Response {
  return Response.json(value, { status })
}

/** The request's Vercel OIDC token, when the invocation carried one (a Vercel
 * Function receives it as a header, never as process state). Blank is absent. */
function requestCredentials(req: Request): OperatorRequestCredentials | undefined {
  const oidcToken = req.headers.get('x-vercel-oidc-token')?.trim()
  return oidcToken ? { oidcToken } : undefined
}
function failure(status: number, kind: string, error: string, extra: object = {}): Response {
  return json(status, { kind, error, ...extra })
}
async function body<T>(req: Request, schema: ZodType<T>): Promise<T> {
  let value: unknown
  try {
    value = await req.json()
  } catch {
    throw new HttpError(400, 'validation', 'request body is not valid JSON')
  }
  const parsed = schema.safeParse(value)
  if (!parsed.success) {
    throw new HttpError(400, 'validation', `invalid request body: ${parsed.error.message}`)
  }
  return parsed.data
}

export function createOperatorServer(opts: OperatorServerOptions): {
  fetch(req: Request): Promise<Response>
  /** The table the tools route dispatches — what a binding must advertise. */
  tools: readonly ToolEntry[]
} {
  const clock = opts.clock ?? systemClock
  // The registry executes over the same store and ticket backend the typed
  // routes use; the generic tools route is its protocol face. Built once so
  // every tool call shares one closed table.
  const registry: OperatorToolRegistry = buildRegistry({
    store: opts.store,
    clock,
    ...(opts.ticketBackend !== undefined ? { tickets: opts.ticketBackend } : {}),
    ...(opts.canonicalSkills !== undefined ? { canonicalSkills: opts.canonicalSkills } : {}),
    ...(opts.sandboxResolver !== undefined
      ? { sandboxResolution: { canPublish: opts.sandboxResolver.canPublish } }
      : {}),
  })
  const sandboxResolver = opts.sandboxResolver

  function identity(req: Request): void {
    const app = req.headers.get(AUTOBUILD_VERSION_HEADER)
    const protocol = req.headers.get(REMOTE_STORE_PROTOCOL_VERSION_HEADER)
    const mismatch = clientIdentityError(app, protocol)
    if (mismatch !== undefined) {
      throw new HttpError(409, 'conflict', mismatch)
    }
  }

  const auth =
    opts.auth ??
    createMachineAuth({
      secret: opts.secret,
      clock,
      projects: opts.projects,
      credentials: { authenticate: async () => null },
    })

  async function requireRouteBuild(repo: string, slug: string): Promise<void> {
    const record = await opts.store.getBuild(slug)
    if (record === null || record.repo !== repo) {
      throw new HttpError(404, 'not-found', `unknown build "${slug}"`)
    }
  }

  async function route(req: Request): Promise<Response> {
    identity(req)
    const scope = await auth.authenticate(req)
    if (scope.kind === 'delegated')
      throw new HttpError(403, 'auth', 'delegated credentials may not access operator operations')
    if (scope.kind === 'project' && scope.credential.purpose === 'dispatcher')
      throw new HttpError(403, 'auth', 'dispatcher credential may not access operator operations')
    const user = scope.user
    const url = new URL(req.url)
    let parts: string[]
    try {
      parts = url.pathname.split('/').filter(Boolean).map(decodeURIComponent)
    } catch {
      throw new HttpError(400, 'validation', `malformed path: ${url.pathname}`)
    }
    if (parts[0] !== 'operator' || parts[1] !== 'v1' || parts[2] !== 'repos' || !parts[3]) {
      throw new HttpError(404, 'not-found', `no route: ${req.method} ${url.pathname}`)
    }
    const repo = parts[3]
    requireProject(scope, repo)
    if (scope.kind !== 'project' && scope.kind !== 'internal' && !(await opts.projects.has(repo)))
      throw new HttpError(403, 'auth', 'project not registered')
    const rest = parts.slice(4)

    // The registry's protocol face: one generic route for the whole closed
    // table. The body IS the tool's validated input (repo included); the
    // registry enforces schema, identity, and failure mapping, so this route
    // adds no authority of its own and no per-tool branch.
    if (rest[0] === 'tools' && rest[1] && req.method === 'POST' && rest.length === 2) {
      const tool = rest[1]
      let input: unknown
      try {
        input = await req.json()
      } catch {
        throw new HttpError(400, 'validation', 'request body is not valid JSON')
      }
      if (typeof input !== 'object' || input === null || Array.isArray(input)) {
        throw new HttpError(400, 'validation', 'tool input must be a JSON object')
      }
      const bodyRepo = (input as { repo?: unknown }).repo
      if (bodyRepo !== repo) {
        throw new HttpError(400, 'validation', `body repo must match the path repository "${repo}"`)
      }
      try {
        const result = await registry.call(tool, input, {
          identity: user,
          ...(sandboxResolver !== undefined
            ? { sandboxFor: () => sandboxResolver.resolve(repo, requestCredentials(req)) }
            : {}),
          ...(('via' in scope ? scope.via : undefined) !== undefined
            ? { via: 'via' in scope ? scope.via : undefined }
            : {}),
        })
        return json(200, result)
      } catch (error) {
        if (error instanceof RegistryError) {
          // The failure body round-trips byte-for-byte: same kind union,
          // error text, code, and progress as a typed route's refusal.
          return failure(
            REGISTRY_ERROR_STATUS[error.body.kind] ?? 500,
            error.body.kind,
            error.body.error,
            {
              ...(error.body.code !== undefined ? { code: error.body.code } : {}),
              ...(error.body.progress !== undefined ? { progress: error.body.progress } : {}),
            },
          )
        }
        throw error
      }
    }

    if (rest[0] === 'tickets') {
      if (opts.ticketBackend === undefined) {
        throw new HttpError(409, 'conflict', 'ticket operator backend is not configured')
      }
      if (rest[1] === 'states' && rest.length === 2) {
        if (req.method === 'GET')
          return json(
            200,
            await listOperatorTicketStates({
              store: opts.store,
              repo,
              backend: opts.ticketBackend,
            }),
          )
        if (req.method === 'POST') {
          const request = await body(req, ticketStateCreateRequestSchema)
          return json(
            201,
            await createOperatorTicketState({
              store: opts.store,
              repo,
              backend: opts.ticketBackend,
              ...request,
            }),
          )
        }
      }
      if (req.method === 'GET' && rest.length === 1) {
        const state = url.searchParams.get('state')
        const hasLabels = url.searchParams.has('label')
        const limit = url.searchParams.get('limit')
        const offset = url.searchParams.get('offset')
        const order = url.searchParams.get('order')
        const page =
          limit === null
            ? undefined
            : ticketPageSchema.safeParse({
                limit: Number(limit),
                ...(offset !== null ? { offset: Number(offset) } : {}),
                ...(order !== null ? { order } : {}),
              })
        if (page && !page.success)
          throw new HttpError(400, 'validation', `invalid ticket page: ${page.error.message}`)
        return json(
          200,
          await listOperatorTickets({
            store: opts.store,
            repo,
            backend: opts.ticketBackend,
            ...(state !== null ? { state } : {}),
            ...(hasLabels ? { labels: url.searchParams.getAll('label') } : {}),
            ...(page ? { page: page.data } : {}),
          }),
        )
      }
      if (req.method === 'POST' && rest.length === 1) {
        const request = await body(req, ticketCreateRequestSchema)
        return json(
          201,
          await mutateOperatorTicket({
            store: opts.store,
            repo,
            backend: opts.ticketBackend,
            operation: { ...request, kind: 'create', ticketKind: request.kind },
          }),
        )
      }
      const id = rest[1]
      if (id && req.method === 'GET' && rest.length === 2) {
        return json(
          200,
          await getOperatorTicket({ store: opts.store, repo, backend: opts.ticketBackend, id }),
        )
      }
      if (id && req.method === 'PATCH' && rest.length === 2) {
        const { expectedRevision, ...patch } = await body(req, ticketUpdateRequestSchema)
        return json(
          200,
          await mutateOperatorTicket({
            store: opts.store,
            repo,
            backend: opts.ticketBackend,
            operation: { kind: 'update', id, patch, expectedRevision },
          }),
        )
      }
      if (id && req.method === 'POST' && rest.length === 3 && rest[2] === 'move') {
        const request = await body(req, ticketMoveRequestSchema)
        return json(
          200,
          await mutateOperatorTicket({
            store: opts.store,
            repo,
            backend: opts.ticketBackend,
            operation: {
              kind: 'move',
              id,
              ...(request.role !== undefined ? { role: request.role } : { state: request.state! }),
              expectedRevision: request.expectedRevision,
            },
          }),
        )
      }
      if (
        id &&
        req.method === 'POST' &&
        rest[2] === 'start' &&
        (rest.length === 3 || (rest.length === 4 && rest[3] === 'cancel'))
      ) {
        const via = 'via' in scope ? scope.via : undefined
        // A request may carry `{priority}`; an empty body is a manual request.
        const request =
          rest.length === 3 && (await req.clone().text()).trim() !== ''
            ? await body(req, ticketStartRequestSchema)
            : {}
        return json(
          200,
          await controlTicketStart({
            store: opts.store,
            repo,
            backend: opts.ticketBackend,
            id,
            user,
            ...(via !== undefined ? { via } : {}),
            ...(rest.length === 4 ? { cancel: true } : {}),
            ...(request.priority !== undefined ? { priority: request.priority } : {}),
          }),
        )
      }
      if (
        id &&
        req.method === 'POST' &&
        rest.length === 3 &&
        (rest[2] === 'block' || rest[2] === 'unblock')
      ) {
        const request = await body(req, ticketBlockerRequestSchema)
        return json(
          200,
          await mutateOperatorTicket({
            store: opts.store,
            repo,
            backend: opts.ticketBackend,
            operation: {
              kind: rest[2],
              id,
              blockerIds: request.blockerIds,
              expectedRevision: request.expectedRevision,
            },
          }),
        )
      }
    }

    if (req.method === 'GET' && rest.length === 1 && rest[0] === 'builds') {
      const scope = url.searchParams.get('scope') ?? 'active'
      const window = Object.fromEntries(
        (['since', 'until', 'cursor'] as const).flatMap((name) => {
          const value = url.searchParams.get(name)
          return value === null ? [] : [[name, value]]
        }),
      ) as { since?: string; until?: string; cursor?: string }
      const limit = url.searchParams.get('limit')
      if (scope === 'merged')
        return json(
          200,
          await listOperatorMergedBuilds({
            store: opts.store,
            repo,
            ...window,
            ...(limit === null ? {} : { limit: parseBuildPageLimitParam(limit) }),
          }),
        )
      if (Object.keys(window).length > 0 || limit !== null)
        throw new HttpError(
          400,
          'validation',
          'since, until, limit and cursor apply only to scope "merged"',
        )
      const parsed = buildListScopeSchema.safeParse(scope)
      if (!parsed.success)
        throw new HttpError(400, 'validation', 'scope must be active, queued, all, or merged')
      return json(
        200,
        await listOperatorBuilds({ store: opts.store, repo, scope: parsed.data, now: clock() }),
      )
    }
    if (req.method === 'GET' && rest.length === 1 && rest[0] === 'dashboard') {
      return json(200, await getOperatorDashboard({ store: opts.store, repo, clock }))
    }
    if (req.method === 'GET' && rest.length === 1 && rest[0] === 'status') {
      return json(200, await getRepositoryStatus(opts.store, repo))
    }
    if (req.method === 'GET' && rest.join('/') === 'harvest/status') {
      return json(200, await getHarvestStatus(opts.store, repo))
    }
    if (req.method === 'POST' && rest.join('/') === 'bulk-control') {
      const request = await body(req, bulkControlRequestSchema)
      return json(
        200,
        await bulkControlRepository({ store: opts.store, repo, user, direction: request.action }),
      )
    }
    if (req.method === 'POST' && rest.join('/') === 'harvest/control') {
      const request = await body(req, harvestControlRequestSchema)
      return json(
        200,
        request.action === 'toggle-gate'
          ? await toggleHarvestGate({ store: opts.store, repo, user })
          : await controlHarvestRun({ store: opts.store, repo, user, run: request.run }),
      )
    }

    if (rest[0] === 'settings' && rest[1] && rest.length >= 2) {
      const setting =
        rest[1] === 'intake'
          ? ('intake' as const)
          : rest[1] === 'auto-merge-default'
            ? ('auto-merge-default' as const)
            : undefined
      if (setting !== undefined && req.method === 'PUT' && rest.length === 2) {
        const request = await body(req, settingRequestSchema)
        return json(
          200,
          await setRepositorySetting({
            store: opts.store,
            repo,
            user,
            setting,
            enabled: request.enabled,
          }),
        )
      }
      if (
        setting !== undefined &&
        req.method === 'POST' &&
        rest[2] === 'toggle' &&
        rest.length === 3
      ) {
        return json(200, await toggleRepositorySetting({ store: opts.store, repo, user, setting }))
      }
    }

    if (rest[0] === 'sessions') {
      if (rest.length === 1) {
        if (req.method === 'GET') {
          return json(200, await listOperatorSessions(opts.store, repo))
        }
        if (req.method === 'POST') {
          const request = await body(req, sessionCreateRequestSchema)
          const record = await createOperatorSession(opts.store, repo, user, request.title)
          return json(201, record)
        }
        throw new HttpError(404, 'not-found', `no route: ${req.method} ${url.pathname}`)
      }
      const sid = rest[1]!
      if (rest.length === 2 && req.method === 'GET') {
        return json(200, await getOperatorSession(opts.store, repo, sid))
      }
      if (req.method === 'POST' && rest.length === 3 && rest[2] === 'messages') {
        const request = await body(req, sessionMessageRequestSchema)
        await postOperatorMessage(opts.store, repo, sid, user, request.text)
        return json(200, { ok: true })
      }
      if (req.method === 'PUT' && rest.length === 3 && rest[2] === 'wake') {
        const request = await body(req, sessionWakeRequestSchema)
        await setOperatorWake(opts.store, repo, sid, user, request.globs)
        return json(200, { ok: true })
      }
      if (req.method === 'POST' && rest.length === 3 && rest[2] === 'approvals') {
        const request = await body(req, sessionApprovalRequestSchema)
        await answerOperatorApproval(
          opts.store,
          repo,
          sid,
          user,
          request.turn,
          request.toolCallId,
          request.decision,
        )
        return json(200, { ok: true })
      }
      if (req.method === 'POST' && rest.length === 3 && rest[2] === 'archive') {
        // A closed gate is expected here and composition failures are
        // already reported inside the resolver: the release degrades to the
        // dispatcher's idle settlement and the archive still succeeds.
        const sandbox = sandboxResolver
          ? await sandboxResolver.resolve(repo, requestCredentials(req)).catch(() => undefined)
          : opts.sandbox
        await archiveOperatorSession(opts.store, repo, sid, user, sandbox)
        return json(200, { ok: true })
      }
      if (
        req.method === 'GET' &&
        rest.length === 5 &&
        rest[2] === 'turns' &&
        rest[4] === 'stream'
      ) {
        const since = url.searchParams.get('since')
        const wait = url.searchParams.get('wait')
        let sinceSeq: number | undefined
        if (since !== null) {
          if (!/^[0-9]+$/.test(since)) {
            throw new HttpError(400, 'validation', 'since must be a nonnegative integer')
          }
          sinceSeq = Number(since)
        }
        let waitSeconds: number | undefined
        if (wait !== null) {
          if (!/^-?[0-9]+$/.test(wait)) {
            throw new HttpError(400, 'validation', 'wait must be an integer number of seconds')
          }
          waitSeconds = Number(wait)
        }
        return json(
          200,
          await readOperatorTurnStream(opts.store, repo, sid, rest[3]!, {
            ...(sinceSeq !== undefined ? { since: sinceSeq } : {}),
            ...(waitSeconds !== undefined ? { waitSeconds } : {}),
          }),
        )
      }
    }

    if (rest[0] === 'builds' && rest[1]) {
      const slug = rest[1]
      if (req.method === 'GET' && rest.length === 2) {
        return json(200, await getOperatorBuild({ store: opts.store, repo, slug, now: clock() }))
      }
      if (req.method === 'GET' && rest[2] === 'artifacts' && rest[3] && rest.length === 4) {
        const rawRev = url.searchParams.get('rev')
        let rev: number | undefined
        if (rawRev !== null) {
          if (!/^[0-9]+$/.test(rawRev)) {
            throw new HttpError(400, 'validation', 'rev must be a nonnegative integer')
          }
          rev = Number(rawRev)
          if (!Number.isSafeInteger(rev)) {
            throw new HttpError(400, 'validation', 'rev must be a nonnegative integer')
          }
        }
        const record = await opts.store.getBuild(slug)
        if (record === null || record.repo !== repo)
          throw new HttpError(404, 'not-found', `unknown build "${slug}"`)
        const artifact = await opts.store.getArtifact(slug, rest[3], rev)
        if (artifact === null)
          throw new HttpError(
            404,
            'not-found',
            `artifact ${rest[3]}${rev === undefined ? '' : `@${rev}`} not found`,
          )
        return new Response(Uint8Array.from(artifact.content), {
          status: 200,
          headers: {
            'content-type': 'application/octet-stream',
            'content-disposition': `attachment; filename="${encodeURIComponent(slug)}-${encodeURIComponent(rest[3])}-${artifact.meta.revision}"`,
            'x-autobuild-artifact-kind': artifact.meta.kind,
            'x-autobuild-artifact-revision': String(artifact.meta.revision),
            'x-autobuild-artifact-blob-ref': artifact.meta.blobRef,
          },
        })
      }
      if (req.method === 'POST' && rest[2] === 'restack' && rest.length === 3) {
        return json(200, await requestNodeRestack({ store: opts.store, repo, slug, user }))
      }
      if (req.method === 'POST' && rest[2] === 'control' && rest.length === 3) {
        const request = await body(req, buildControlRequestSchema)
        await requireRouteBuild(repo, slug)
        if (request.action === 'pause' || request.action === 'cancel-pause') {
          const state = (await readBuildFacts(opts.store, slug)).value.state
          const display = effectiveStatus(state)
          if (request.action === 'pause' && display === 'pausing') {
            throw new BuildControlError(
              'inactive',
              `build "${slug}" cannot pause (status: pausing); pause is already pending`,
            )
          }
          if (request.action === 'cancel-pause' && display !== 'pausing') {
            throw new BuildControlError(
              'inactive',
              `build "${slug}" cannot cancel pause (status: ${state.status}); cancel pause requires a pending pause`,
            )
          }
        }
        const action: BuildControlAction =
          request.action === 'pause' || request.action === 'cancel-pause'
            ? { kind: 'dashboard-pause' }
            : request.action === 'resume'
              ? { kind: 'dashboard-resume' }
              : request.action === 'land' && request.head !== undefined
                ? { kind: 'land', head: request.head }
                : request.action === 'abort'
                  ? {
                      kind: 'abort',
                      ...(request.to !== undefined ? { to: request.to } : {}),
                      ...(request.reason !== undefined ? { reason: request.reason } : {}),
                    }
                  : request.action === 'hold'
                    ? {
                        kind: 'hold',
                        ...(request.reason !== undefined ? { reason: request.reason } : {}),
                      }
                    : request.action === 'priority'
                      ? { kind: 'priority', priority: request.priority }
                      : { kind: request.action }
        return json(
          200,
          await controlBuild({
            store: opts.store,
            repo,
            slug,
            user,
            action,
            ...operatorControlTickets({ store: opts.store, repo, backend: opts.ticketBackend }),
          }),
        )
      }
      if (req.method === 'POST' && rest[2] === 'answer' && rest.length === 3) {
        const request = await body(req, answerRequestSchema)
        await requireRouteBuild(repo, slug)
        const action: BuildControlAction =
          request.resolution === 'guidance'
            ? { kind: 'answer', text: request.text }
            : request.resolution === 'retry'
              ? { kind: 'answer' }
              : request.resolution === 'dismiss'
                ? { kind: 'answer', text: request.text, resolve: { kind: 'dismiss-finding' } }
                : request.resolution === 'accept-target'
                  ? { kind: 'answer', text: request.text, resolve: { kind: 'accept-target' } }
                  : request.resolution === 'review-round-ceiling'
                    ? { kind: 'answer', text: request.text, reviewRoundCeiling: request.ceiling }
                    : {
                        kind: 'answer',
                        text: request.text,
                        ...(request.ceiling !== undefined
                          ? { reviewRoundCeiling: request.ceiling }
                          : {}),
                        resolve: {
                          kind: 'revise-spec',
                          body:
                            request.origin === 'body'
                              ? {
                                  kind: 'supplied',
                                  origin: 'operator API body',
                                  read: async () => request.body,
                                }
                              : { kind: 'ticket' },
                        },
                      }
        return json(
          200,
          await controlBuild({
            store: opts.store,
            repo,
            slug,
            user,
            action,
            ...(request.resolution === 'revise-spec' && request.origin === 'ticket'
              ? {
                  readTicketBody: async () => request.body,
                  prepareTicketAssets: (ref, store, repo) =>
                    prepareOperatorTicketAssets({ ref, store, repo, backend: opts.ticketBackend }),
                }
              : {}),
          }),
        )
      }
    }
    throw new HttpError(404, 'not-found', `no route: ${req.method} ${url.pathname}`)
  }

  return {
    tools: registry.entries,
    fetch(req: Request): Promise<Response> {
      return withRepositoryReads(async () => {
        try {
          return await route(req)
        } catch (error) {
          if (error instanceof MachineAuthError || error instanceof AccessError)
            return failure(error.status, 'auth', error.message)
          if (error instanceof HttpError) return failure(error.status, error.kind, error.message)
          if (error instanceof RouteRefusalError)
            return failure(
              error.refusal.kind === 'not-found' ? 404 : 409,
              error.refusal.kind,
              error.refusal.error,
            )
          if (error instanceof TicketRevisionConflict)
            return failure(409, 'conflict', error.message)
          if (error instanceof TicketRevisionUnsupported)
            return failure(409, 'refusal', error.message)
          if (error instanceof TicketIssueLinksUnsupported)
            return failure(409, 'refusal', error.message, { code: 'issue-links-unsupported' })
          if (error instanceof TicketPriorityUnsupported)
            return failure(409, 'refusal', error.message, { code: 'priority-unsupported' })
          if (error instanceof TicketAssigneesUnsupported)
            return failure(409, 'refusal', error.message, { code: 'assignees-unsupported' })
          if (error instanceof TicketAssetValidationError)
            return failure(400, 'validation', error.message, { code: 'ticket-asset-invalid' })
          if (error instanceof TicketOperationError) {
            return failure(
              error.code === 'not-found' ? 404 : 409,
              error.code === 'not-found' ? 'not-found' : 'refusal',
              error.message,
              { code: error.code },
            )
          }
          if (error instanceof OperatorSessionError) {
            return failure(
              error.code === 'not-found' ? 404 : error.code === 'forbidden' ? 403 : 409,
              error.code === 'not-found'
                ? 'not-found'
                : error.code === 'forbidden'
                  ? 'auth'
                  : 'refusal',
              error.message,
            )
          }
          if (error instanceof BuildControlError || error instanceof OperatorControlError) {
            return failure(409, 'refusal', error.message, { code: error.code })
          }
          if (error instanceof BulkWalkError) {
            return failure(409, 'refusal', error.message, {
              code: 'bulk-partial',
              progress: error.progress,
            })
          }
          if (error instanceof BuildFeedValidationError)
            return failure(400, 'validation', error.message, { code: 'invalid-page' })
          if (error instanceof BuildFeedUnsupportedError)
            return failure(409, 'conflict', error.message, { code: 'store-unsupported' })
          if (error instanceof OperatorQueryError) {
            return failure(
              error.code === 'not-found' ? 404 : 409,
              error.code === 'not-found' ? 'not-found' : 'conflict',
              error.message,
              { code: error.code },
            )
          }
          if (opts.onInternalError !== undefined) {
            try {
              await opts.onInternalError(error, req)
            } catch {
              // Diagnostics must never replace the protocol response.
            }
          }
          return failure(500, 'internal', 'operator API is unavailable')
        }
      })
    },
  }
}
