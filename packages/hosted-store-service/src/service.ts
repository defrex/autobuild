import {
  BUILD_CREATION_KEY_CAPABILITY,
  DISPATCH_PLACEMENT_CAPABILITY,
} from '@defrex/autobuild/remote-store'
import {
  dispatcherSelection,
  dispatcherEnabled,
  parseDispatcherRepositories,
  dispatcherOrigin,
} from './dispatcher-selection'
import type { DispatchPlacement, DispatchPlacementFact } from '@defrex/autobuild/remote-store'
import { projectSecretsHandler } from './project-secrets'
import {
  githubWebhookHandler,
  GITHUB_WEBHOOK_PATH,
  webhookKeyHandler,
  WEBHOOK_KEY_PATH,
} from './webhooks'
import { dispatchTriggerFromEnv, type DispatchTrigger } from './dispatch-trigger'
import {
  openPostgresWebhookKeysFromEnv,
  type WebhookKeys,
} from '@defrex/autobuild-postgres-store/webhook-keys'
import {
  openPostgresProjectSecretsFromEnv,
  type ProjectSecretsManagement,
} from '@defrex/autobuild-postgres-store/project-secrets'
import { accessForEnv } from './web/access'
import {
  BROWSER_ERROR_ENDPOINT,
  deploymentIdentity,
  handleBrowserErrorReport,
} from './web/client-errors'
import {
  withRepositoryReads,
  withHostedProjectContext,
} from '@defrex/autobuild-postgres-store/request-context'
import {
  PostgresTicketGrantStore,
  type TicketGrantStore,
} from '@defrex/autobuild-postgres-store/ticket-grants'
import { sharedPostgresPool } from '@defrex/autobuild-postgres-store/pool'
import { isPostgresSaturationError, saturatedResponse } from './saturation'
import {
  PostgresTicketPolicyStore,
  type TicketPolicyStore,
} from '@defrex/autobuild-postgres-store/ticket-policy'
import { ticketLifecycle } from '@defrex/autobuild/hosted-tickets'
import { openPostgresConnectionStoreFromEnv } from '@defrex/autobuild-postgres-store/connections'
import { createConnectionHandler } from './connections'
import {
  openPostgresCredentialStoreFromEnv,
  type CredentialReader,
} from '@defrex/autobuild-postgres-store/credentials'
import {
  createMachineAuth,
  type MachineAuth,
  MachineAuthError,
  type MachinePrincipal,
  requireProject,
} from './machine-auth'
import {
  type PrincipalLogFields,
  principalLogFields,
  requestCaller,
  storeRequestLine,
} from './request-log'
import { normalizeProjectRepository } from '@defrex/autobuild-postgres-store/projects'
import {
  openPostgresProjectRegistryFromEnv,
  type ProjectRegistryReader,
} from '@defrex/autobuild-postgres-store/projects'
import {
  openPostgresBuildStoreFromEnv,
  openPostgresTicketDatabase,
  type PostgresTicketDatabase,
} from '@defrex/autobuild-postgres-store'
import {
  systemClock,
  type BuildStore,
  type Clock,
  type TicketSource,
} from '@defrex/autobuild/plugin-sdk'
import { createOperatorServer } from './operator-server'
import {
  createOperatorSandboxResolver,
  type OperatorTicketContext,
  decodeEffectiveConfig,
  OperatorQueryError,
  operatorToolTable,
  sandboxToolsListed,
  type OperatorSandboxService,
  type ToolEntry,
  type CanonicalSkillBundle,
} from '@defrex/autobuild/operator'
import {
  createHostedOperatorSandboxService,
  hostedOperatorSandboxComposition,
  type HostedOperatorSandboxOptions,
} from '@defrex/autobuild/operator-sandbox-host'
import { createTicketServer, HOSTED_TICKET_OPERATIONS } from './remote-tickets'
import {
  clientIdentityError,
  healthIdentity,
  AUTOBUILD_VERSION_HEADER,
  REMOTE_STORE_PROTOCOL_VERSION_HEADER,
} from '@defrex/autobuild/remote-store'
import { createStoreServer } from './remote-store-server'
import {
  HOSTED_ARTIFACT_MAX_BYTES,
  HOSTED_TICKET_ASSET_REQUEST_MAX_BYTES,
  HOSTED_EVENT_WAIT_MAX_SECONDS,
  parseHostedStoreEnv,
  retiredTicketDiagnostic,
  type HostedStoreEnv,
} from './config'

type HostedBackend = 'store' | 'tickets' | 'operator' | 'secrets' | 'connections' | 'webhooks'

export interface HostedStoreErrorContext {
  backend: HostedBackend
  method: string
  pathname: string
  /** The caller the request named for itself (untrusted, bounded). */
  caller: Record<string, string> | null
  /** The authenticated principal's kind and opaque identifiers, once known. */
  principal: PrincipalLogFields | null
}

export interface HostedStoreServiceOptions {
  /** The canonical skill loader the context tools serve for a repository
   * with no captured agent context; tests inject one. */
  canonicalSkills?: () => Promise<CanonicalSkillBundle>
  syncPlacement?: (repo: string, desired: DispatchPlacementFact) => Promise<DispatchPlacement>
  openSecrets?: (env: HostedStoreEnv) => Promise<ProjectSecretsManagement>
  /** Opens the webhook signing-key store; tests inject one. */
  openWebhookKeys?: (env: HostedStoreEnv) => Promise<WebhookKeys>
  /** Test seam for webhook-triggered single-repository dispatch (`null`
   * disables triggering even when `CRON_SECRET` is configured). */
  dispatchTrigger?: DispatchTrigger | null
  secretMembership?: (user: string, repo: string) => Promise<boolean>
  diagnostic?: (message: string) => void
  issueDispatcherCredential?: (repo: string, creator: string, expiresAt: Date) => Promise<string>
  openCredentials?: (env: HostedStoreEnv) => Promise<CredentialReader>
  openProjectRegistry?: (env: HostedStoreEnv) => Promise<ProjectRegistryReader>
  env?: HostedStoreEnv
  clock?: Clock
  openStore?: (env: HostedStoreEnv, options: { clock?: Clock }) => Promise<BuildStore>
  /** Context-aware backend seam. Production chooses one deployment backend;
   * tests inject a fake while exercising the real authenticated protocol. */
  sourceFor?: (context: OperatorTicketContext) => TicketSource | Promise<TicketSource>
  /** State discovery seam paired with sourceFor. Defaults to configured database lifecycle. */
  statesFor?: (context: OperatorTicketContext, source: TicketSource) => string[] | Promise<string[]>
  openTicketGrants?: (url: string) => Promise<TicketGrantStore>
  openTicketPolicy?: (url: string) => Promise<TicketPolicyStore>
  openTicketDatabase?: (url: string) => Promise<PostgresTicketDatabase>
  /** Receives original failures and safe request metadata. Never exposed to clients. */
  reportInternalError?: (
    error: unknown,
    context: HostedStoreErrorContext,
  ) => unknown | Promise<unknown>
  /** Receives one JSON line per browser error report. Defaults to `console.error`. */
  logBrowserError?: (line: string) => void
  /** Receives one structured JSON line per request
   * (`autobuild.store-request`). Defaults to `console.log`. */
  logRequest?: (line: string) => void
  /** Millisecond clock for request durations; defaults to `performance.now`. */
  requestTimer?: () => number
  /** The platform's background seam (Next's `after()`): receives each
   * operator sandbox attempt's settle promise so the function outlives the
   * `sandbox.open` response for the attempt's host phase and settlement. */
  background?: (work: Promise<unknown>) => void
  /** Test seam: compose the operator-sandbox backend. Production uses
   * `createHostedOperatorSandboxService`. */
  composeOperatorSandbox?: (
    options: HostedOperatorSandboxOptions,
  ) => Promise<OperatorSandboxService>
}

const internalError = (): Response =>
  new Response(JSON.stringify({ error: 'hosted store is unavailable', kind: 'internal' }), {
    status: 500,
    headers: { 'content-type': 'application/json' },
  })

function notFound(req: Request, pathname: string): Response {
  return Response.json(
    { error: `no route: ${req.method} ${pathname}`, kind: 'not-found' },
    { status: 404 },
  )
}

const ticketOperations = new Set<string>([...HOSTED_TICKET_OPERATIONS, 'policy', 'grants'])
/** `METHOD <path under …/tickets/{id}/assets>`: put, manifest, one file, list, remove. */
const ticketAssetRoutes = new Set(['POST ', 'GET ', 'GET file', 'GET list', 'POST remove'])

/** The deployment's public origin, from `BETTER_AUTH_URL` — the sandbox
 * backend's `storeRef` (the deployment's own HTTPS face, which the sandbox
 * provider requires and the guest never receives). Absence or invalidity
 * leaves the sandbox backend unavailable for the whole deployment; every
 * other behavior is unchanged. */
export function hostedPublicOrigin(env: HostedStoreEnv): string | undefined {
  const raw = env.BETTER_AUTH_URL?.trim()
  if (raw === undefined || raw === '') return undefined
  try {
    const url = new URL(raw)
    if (url.protocol !== 'http:' && url.protocol !== 'https:') return undefined
    return url.origin
  } catch {
    return undefined
  }
}

/** Merge the request's OIDC token into the composition env under
 * `VERCEL_OIDC_TOKEN` with the dispatcher's exact precedence rule: an
 * explicit environment token always wins. A deployment using the durable
 * `VERCEL_TOKEN` triple needs no header at all. */
function sandboxCompositionEnv(
  env: HostedStoreEnv,
  credentials?: { oidcToken?: string },
): HostedStoreEnv {
  return {
    ...env,
    ...(credentials?.oidcToken && !env.VERCEL_OIDC_TOKEN
      ? { VERCEL_OIDC_TOKEN: credentials.oidcToken }
      : {}),
  }
}

const storeResourceRoutes = new Set([
  'POST reducer-values',
  // Rollup values (SPEC §7.7): served inside the store server's own gate,
  // where an unknown repository answers the empty value and creates nothing.
  'POST rollup-values',
  'GET events',
  'POST events',
  // The session-events compare-and-append (AUT-342): the same resource route
  // shape the build stream's conditional append uses.
  'POST events/conditional',
  'POST deposits',
  'GET artifacts',
  'POST artifacts',
  'GET artifact-list',
  'GET artifact-meta',
  'GET node-rewrite',
  // Bounded history reads (AUT-1016): watch/wait resume seeds and the paged
  // harvest history, served inside the existence gates like `GET events`.
  'GET stream-seed',
  'GET harvest-history',
  // Repo-scoped batch read of build digests (AUT-487); handled by the store
  // server before the repo-existence gate, so an unknown repo is still
  // classified here and answers 200 from build records.
  'GET build-digests',
  // The open-build listing behind operator reads (#1230); like build-digests
  // it is handled before the repo-existence gate and answers 200 [] for an
  // unknown repo.
  'GET open-builds',
  'GET change-position',
  // The changed-builds feed and paged build listing (#1079): served before
  // the repo-existence gate like `change-position`, so a journal-less repo
  // answers an empty feed or page rather than this service's generic 404.
  'GET changed-builds',
  'GET build-page',
  'GET merged-build-page',
  // The wake head and work-build index (SPEC §7.2), beside the feed.
  'GET wake-head',
  'GET work-builds',
  // A node's children and a ticket's builds, and the idle slot verdict
  // written beside the work-build index (SPEC §7.2).
  'GET related-builds',
  'POST slot-idle',
  // The landing index and revision (SPEC §7.2), beside the work-build index.
  'POST landings',
  'GET landing-revision',
  'GET readiness',
  'GET placement',
  'GET builds',
  // The bounded repository-journal read (AUT-489); unlike build-digests this
  // route is served inside the repo-existence gate, exactly like `GET
  // events`. Without this classification `hostedBackend` answers the generic
  // 404 before createStoreServer runs, and after the reader cutover every
  // dispatcher tick's unguarded journal read would reject over HTTP.
  'GET state-events',
  // The journal's high-water mark (AUT-647), the dispatcher view's cursor:
  // served inside the repo-existence gate like `GET state-events`.
  'GET high-water',
  'POST tick/begin',
  'POST tick/finish',
  'POST node-writer/claim',
  'POST node-writer/heartbeat',
  'POST node-writer/release',
  'POST lease/claim',
  'POST lease/heartbeat',
  'POST lease/release',
])

/** Classify only route shapes implemented by the delegated protocol servers. */
function hostedBackend(req: Request, pathname: string): HostedBackend | undefined {
  let segments: string[]
  try {
    segments = pathname
      .split('/')
      .filter((part) => part.length > 0)
      .map(decodeURIComponent)
  } catch {
    return undefined
  }

  if (segments[0] === 'operator') {
    if (segments[1] !== 'v1' || segments[2] !== 'repos' || segments.length < 5) return undefined
    const rest = segments.slice(4)
    if (rest[0] === 'tickets') {
      if ((req.method === 'GET' || req.method === 'POST') && rest.length === 1) return 'operator'
      if ((req.method === 'GET' || req.method === 'PATCH') && rest.length === 2 && rest[1])
        return 'operator'
      if (
        req.method === 'POST' &&
        rest.length === 3 &&
        rest[1] &&
        (rest[2] === 'move' || rest[2] === 'block' || rest[2] === 'unblock')
      )
        return 'operator'
      return undefined
    }
    if (
      req.method === 'GET' &&
      rest.length === 1 &&
      (rest[0] === 'builds' || rest[0] === 'dashboard' || rest[0] === 'status')
    ) {
      return 'operator'
    }
    // The registry's generic tools route (one POST per tool call).
    if (req.method === 'POST' && rest.length === 2 && rest[0] === 'tools' && rest[1]) {
      return 'operator'
    }
    // Operator sessions: collection list/create and the addressed family.
    if (rest[0] === 'sessions') {
      if ((req.method === 'GET' || req.method === 'POST') && rest.length === 1) return 'operator'
      if (req.method === 'GET' && rest.length === 2 && rest[1]) return 'operator'
      if (req.method === 'POST' && rest.length === 3 && rest[1]) {
        if (rest[2] === 'messages' || rest[2] === 'approvals' || rest[2] === 'archive') {
          return 'operator'
        }
      }
      if (req.method === 'PUT' && rest.length === 3 && rest[2] === 'wake') return 'operator'
      if (
        req.method === 'GET' &&
        rest.length === 5 &&
        rest[2] === 'turns' &&
        rest[4] === 'stream'
      ) {
        return 'operator'
      }
      return undefined
    }
    if (req.method === 'GET' && rest.join('/') === 'harvest/status') return 'operator'
    if (
      req.method === 'POST' &&
      (rest.join('/') === 'bulk-control' || rest.join('/') === 'harvest/control')
    ) {
      return 'operator'
    }
    const setting = rest[1] === 'intake' || rest[1] === 'auto-merge-default'
    if (rest[0] === 'settings' && setting) {
      if (req.method === 'PUT' && rest.length === 2) return 'operator'
      if (req.method === 'POST' && rest.length === 3 && rest[2] === 'toggle') return 'operator'
    }
    if (rest[0] === 'builds' && rest[1]) {
      if (req.method === 'GET' && rest.length === 2) return 'operator'
      if (req.method === 'GET' && rest.length === 4 && rest[2] === 'artifacts' && rest[3]) {
        return 'operator'
      }
      if (
        req.method === 'POST' &&
        rest.length === 3 &&
        (rest[2] === 'control' || rest[2] === 'answer')
      ) {
        return 'operator'
      }
    }
    return undefined
  }

  if (segments[0] === 'tickets') {
    return req.method === 'POST' && segments.length === 2 && ticketOperations.has(segments[1]!)
      ? 'tickets'
      : undefined
  }

  // Global addressed stream routes (SPEC §7.6): the client addresses streams
  // by store-assigned id, so the server resolves the stream's own scope.
  if (segments[0] === 'streams' && segments.length >= 2) {
    const leaf = segments.slice(2).join('/')
    if (leaf === '') return req.method === 'GET' ? 'store' : undefined
    if (leaf === 'chunks')
      return req.method === 'GET' || req.method === 'POST' ? 'store' : undefined
    if (leaf === 'close') return req.method === 'POST' ? 'store' : undefined
    return undefined
  }

  if (segments.join('/') === 'credentials/delegate' && req.method === 'POST') return 'store'

  const root = segments[0]
  if (root !== 'builds' && root !== 'repos' && root !== 'sessions') return undefined
  if (root === 'sessions') {
    // Raw store session family: /sessions/{id}/… mirrors the repository
    // journal's resource routes; the collection lives under /repos/.
    if (segments.length === 2) return req.method === 'GET' ? 'store' : undefined
    const route = `${req.method} ${segments.slice(2).join('/')}`
    if (route === 'GET streams' || route === 'POST streams') return 'store'
    return storeResourceRoutes.has(route) ? 'store' : undefined
  }
  if (segments.length === 1) {
    const allowed =
      root === 'builds' ? req.method === 'GET' || req.method === 'POST' : req.method === 'POST'
    return allowed ? 'store' : undefined
  }
  if (segments.length === 2) return req.method === 'GET' ? 'store' : undefined
  if (root === 'repos' && segments[2] === 'sessions' && segments.length === 3) {
    return req.method === 'GET' || req.method === 'POST' ? 'store' : undefined
  }

  // Stream family and addressed stream sub-routes under any resource root
  // (build, repo, session): create/list at …/streams, then chunks and close.
  if (segments[2] === 'streams' && segments.length >= 3) {
    const leaf = segments.slice(4).join('/')
    if (segments.length === 3) {
      return req.method === 'GET' || req.method === 'POST' ? 'store' : undefined
    }
    if (segments.length === 4 && req.method === 'GET') return 'store'
    if (leaf === 'chunks') {
      return req.method === 'GET' || req.method === 'POST' ? 'store' : undefined
    }
    if (leaf === 'close') return req.method === 'POST' ? 'store' : undefined
    return undefined
  }

  if (
    root === 'repos' &&
    segments[2] === 'operator-presence' &&
    segments.length === 4 &&
    req.method === 'DELETE'
  )
    return 'store'
  if (
    root === 'repos' &&
    ['operator-presence', 'scan-cadence'].includes(segments[2]!) &&
    segments.length === 3
  ) {
    return req.method === 'GET' || req.method === 'POST' ? 'store' : undefined
  }

  // Ticket assets (SPEC §7.1): the effective-limits route and the per-ticket
  // asset family under a repository.
  if (root === 'repos' && segments[2] === 'ticket-asset-limits' && segments.length === 3) {
    return req.method === 'GET' ? 'store' : undefined
  }
  if (root === 'repos' && segments[2] === 'tickets' && segments[4] === 'assets') {
    const assetRoute = `${req.method} ${segments.slice(5).join('/')}`
    return ticketAssetRoutes.has(assetRoute) ? 'store' : undefined
  }

  // Reducer snapshots (a cache beside the log): `GET|PUT …/snapshots/:reducer`
  // under a build or repository journal, served inside the existence gates.
  if (
    (root === 'builds' || root === 'repos') &&
    segments[2] === 'snapshots' &&
    segments.length === 4
  ) {
    return req.method === 'GET' || req.method === 'PUT' ? 'store' : undefined
  }
  const route = `${req.method} ${segments.slice(2).join('/')}`
  if (
    root === 'builds' &&
    (route === 'POST events/conditional' || route === 'POST deposits/conditional')
  )
    return 'store'
  // A build's frozen ticket assets (SPEC §6.3): manifest and one file.
  if (root === 'builds' && (route === 'GET ticket-assets' || route === 'GET ticket-assets/file')) {
    return 'store'
  }
  return storeResourceRoutes.has(route) ? 'store' : undefined
}

/** Host-neutral Fetch handler. Persistence opens once, on the first recognized machine request. */
export function createHostedStoreService(options: HostedStoreServiceOptions = {}): {
  fetch(req: Request): Promise<Response>
  projects: ProjectRegistryReader
  machineAuth: () => import('./machine-auth').MachineAuth
  /** The operator tool table this deployment serves — exactly what its
   * operator server dispatches. The MCP binding advertises this table. */
  operatorTools: readonly ToolEntry[]
  /** Stop accepting work (later requests answer `503` with `Retry-After`),
   * wait for in-flight requests, then close every store this instance opened,
   * releasing its shared-pool leases. Memoized. It does not close the
   * process-wide pools: the process entry calls `closeSharedPostgresPools()`
   * after every owner has closed. */
  close(): Promise<void>
  /** Whether a repository-scoped MCP binding lists `sandbox.*` for `repo`:
   * false without sandbox capability (no store opened), else that
   * repository's latest deposited effective config enables `[orchestrator]`.
   * One bounded latest-artifact read per call. */
  listsSandboxTools(repo: string): Promise<boolean>
} {
  const env = options.env ?? process.env
  // The deployment can host operator sandboxes when it has a public origin
  // (the providers' storeRef). Computed from env only, so advertising the
  // table reads nothing. Publication is always possible here: the hosted
  // composition always builds a forge (it refuses to construct without one)
  // and every builtin provider it can build has `sandboxPublication`. A
  // composed backend that still cannot publish refuses through its typed
  // `sandbox-publish` error.
  const sandboxOrigin = hostedPublicOrigin(env)
  const sandboxCapability = sandboxOrigin === undefined ? undefined : { canPublish: true }
  const operatorTools = operatorToolTable(sandboxCapability)
  const diagnostic = retiredTicketDiagnostic(env)
  if (diagnostic !== undefined) (options.diagnostic ?? console.warn)(diagnostic)
  let projectPromise: Promise<ProjectRegistryReader> | undefined
  const openProjects = () => {
    if (!projectPromise) {
      const attempt = (options.openProjectRegistry ?? openPostgresProjectRegistryFromEnv)(env)
      projectPromise = attempt
      void attempt.catch(() => {
        if (projectPromise === attempt) projectPromise = undefined
      })
    }
    return projectPromise
  }
  const projects: ProjectRegistryReader = {
    list: async () => (await openProjects()).list(),
    has: async (repo) => (await openProjects()).has(repo),
  }

  let credentialPromise: Promise<CredentialReader> | undefined
  const credentials: CredentialReader = {
    authenticate: async (token, now) => {
      if (!credentialPromise) {
        const attempt = (options.openCredentials ?? openPostgresCredentialStoreFromEnv)(env)
        credentialPromise = attempt
        void attempt.catch(() => {
          if (credentialPromise === attempt) credentialPromise = undefined
        })
      }
      return (await credentialPromise).authenticate(token, now)
    },
  }
  let delegationStore: Promise<BuildStore> | undefined
  const authorityStore = () => {
    if (!delegationStore) {
      const attempt = opener(env, options.clock === undefined ? {} : { clock: options.clock })
      delegationStore = attempt
      void attempt.catch(() => {
        if (delegationStore === attempt) delegationStore = undefined
      })
    }
    return delegationStore
  }
  // The principal each request authenticated as, for its request log line
  // and internal-error context. Recorded from authentication the handlers do
  // anyway: no extra read.
  const principals = new WeakMap<Request, MachinePrincipal>()
  const observePrincipal = (req: Request, principal: MachinePrincipal) => {
    principals.set(req, principal)
  }
  const machineAuth = (): MachineAuth => {
    const auth = createMachineAuth({
      secret: parseHostedStoreEnv(env).secret,
      projects,
      credentials,
      store: authorityStore,
      ...(options.clock ? { clock: options.clock } : {}),
    })
    return {
      async authenticate(req) {
        const principal = await auth.authenticate(req)
        observePrincipal(req, principal)
        return principal
      },
    }
  }

  const opener = options.openStore ?? openPostgresBuildStoreFromEnv
  const openTicketStore = authorityStore
  const ticketOpener = options.openTicketDatabase ?? openPostgresTicketDatabase
  const logRequest = options.logRequest ?? ((line: string) => console.log(line))
  const requestTimer = options.requestTimer ?? (() => performance.now())
  const reporter =
    options.reportInternalError ??
    ((error: unknown, context: HostedStoreErrorContext) => {
      console.error('Hosted store internal error', context, error)
    })
  let storeHandlerPromise: Promise<(req: Request) => Promise<Response>> | undefined
  let ticketHandlerPromise: Promise<(req: Request) => Promise<Response>> | undefined
  let ticketBackendPromise:
    | Promise<{
        sourceFor: (context: OperatorTicketContext) => TicketSource | Promise<TicketSource>
        statesFor: (
          context: OperatorTicketContext,
          source: TicketSource,
        ) => string[] | Promise<string[]>
      }>
    | undefined
  // Requests whose delegated server reported an internal failure, and whether
  // that failure was database saturation (answered 503 + Retry-After).
  const requestsWithInternalFailures = new WeakMap<Request, boolean>()

  const report = async (error: unknown, req: Request, backend: HostedBackend) => {
    try {
      await reporter(error, {
        backend,
        method: req.method,
        pathname: new URL(req.url).pathname,
        caller: requestCaller(req),
        principal: principalLogFields(principals.get(req)),
      })
    } catch {
      // Diagnostics must never alter the public response.
    }
  }

  const reportProtocolFailure = (error: unknown, req: Request, backend: HostedBackend) => {
    requestsWithInternalFailures.set(
      req,
      requestsWithInternalFailures.get(req) === true || isPostgresSaturationError(error),
    )
    return report(error, req, backend)
  }

  // Shared-pool leases this service holds for stores that have no `close`.
  const leases: { close(): Promise<void> }[] = []
  const lease = () => {
    const sql = sharedPostgresPool(parseHostedStoreEnv(env).postgres.url, env)
    leases.push(sql)
    return sql
  }

  let policyPromise: Promise<TicketPolicyStore> | undefined
  const openPolicy = () => {
    policyPromise ??= options.openTicketPolicy
      ? options.openTicketPolicy(parseHostedStoreEnv(env).postgres.url)
      : Promise.resolve(new PostgresTicketPolicyStore(lease()))
    return policyPromise
  }
  const configReference = async (store: BuildStore, repo: string) => {
    const result = await store.getReducerValue(
      { kind: 'repo', repo },
      { reducer: 'effectiveConfig' },
    )
    return result.value as {
      run?: string
      reference?: { kind: string; rev: number }
    }
  }
  const ticketConfiguration = async (store: BuildStore, repo: string) => {
    const facts = (await store.getRepo(repo)) ? await configReference(store, repo) : {}
    const ref = facts.reference
    if (!ref)
      throw facts.run === undefined
        ? new OperatorQueryError(
            'no-dispatcher-run',
            `effective config unavailable for repository "${repo}": no dispatcher run is recorded`,
          )
        : new OperatorQueryError(
            'effective-config-unavailable',
            `effective config unavailable for repository "${repo}"`,
          )
    const artifact = await store.getRepoArtifact(repo, ref.kind, ref.rev)
    if (artifact === null)
      throw new OperatorQueryError(
        'effective-config-unavailable',
        `effective config ${ref.kind}@${ref.rev} is not retrievable`,
      )
    return decodeEffectiveConfig(artifact.content, `${ref.kind}@${ref.rev}`)
  }
  const ticketContext = async (repo: string): Promise<OperatorTicketContext> => {
    if (!(await projects.has(repo))) throw new MachineAuthError(403, 'project not registered')
    const policy = await (await openPolicy()).get(repo)
    if (policy) return { repo, tickets: policy.tickets, teamKey: policy.tickets.teamKey }
    const config = await ticketConfiguration(await openTicketStore(), repo)
    const legacy = ticketLifecycle(config.tickets, true)
    return {
      repo,
      tickets: {
        ...config.tickets,
        triageState: legacy.triage,
        claimedState: legacy.doing,
        doneState: legacy.done,
        createState: legacy.create,
        proposalState: legacy.proposal,
      },
      teamKey: config.tickets.teamKey ?? '',
    }
  }

  let databasePromise: Promise<PostgresTicketDatabase> | undefined
  const openTicketBackend = () => {
    ticketBackendPromise ??= (async () => {
      const config = parseHostedStoreEnv(env)
      const openDatabase = () => {
        if (!databasePromise) {
          const attempt = ticketOpener(config.postgres.url)
          databasePromise = attempt
          void attempt.catch(() => {
            if (databasePromise === attempt) databasePromise = undefined
          })
        }
        return databasePromise
      }
      const lifecycleFor = (context: OperatorTicketContext) => {
        const { triage, ready, doing, done } = ticketLifecycle(context.tickets)
        return { triage, ready, doing, done }
      }
      const validate = async (context: OperatorTicketContext) => {
        if (!(await projects.has(context.repo)))
          throw new MachineAuthError(403, 'project not registered')
        if (context.tickets.source !== 'hosted')
          throw new OperatorQueryError(
            'external-ticket-source',
            `Tickets for project "${context.repo}" live in its own "${context.tickets.source}" ticket source, accessed directly by its dispatcher.`,
          )
      }
      return {
        sourceFor: async (context: OperatorTicketContext) => {
          await validate(context)
          const source: TicketSource = options.sourceFor
            ? await options.sourceFor(context)
            : (await openDatabase()).source({
                repo: context.repo,
                teamKey: context.teamKey,
                lifecycle: lifecycleFor(context),
                ...(context.tickets.createState !== undefined
                  ? { createState: context.tickets.createState }
                  : {}),
                ...(context.tickets.proposalState !== undefined
                  ? { proposalState: context.tickets.proposalState }
                  : {}),
                ...(context.tickets.backlogState !== undefined
                  ? { backlogState: context.tickets.backlogState }
                  : {}),
                ...(context.tickets.rejectedState !== undefined
                  ? { rejectedState: context.tickets.rejectedState }
                  : {}),
              })
          if (source.assets) return source
          const store = await authorityStore()
          return Object.assign(source, {
            assets: {
              ticketAssetLimits: store.ticketAssetLimits.bind(store),
              putTicketAsset: store.putTicketAsset.bind(store),
              getTicketAsset: store.getTicketAsset.bind(store),
              listTicketAssets: store.listTicketAssets.bind(store),
              removeTicketAsset: store.removeTicketAsset.bind(store),
            },
          })
        },
        statesFor: async (context: OperatorTicketContext, source: TicketSource) => {
          await validate(context)
          if (source.listStates) return (await source.listStates()).map((s) => s.name)
          if (options.statesFor) return options.statesFor(context, source)
          return [
            ...new Set(
              [
                ...Object.values(lifecycleFor(context)),
                context.tickets.createState,
                context.tickets.proposalState,
                context.tickets.backlogState,
                context.tickets.rejectedState,
              ].filter((v): v is string => v !== undefined),
            ),
          ]
        },
      }
    })()
    return ticketBackendPromise
  }

  const openStoreHandler = () => {
    if (storeHandlerPromise === undefined) {
      const attempt = (async () => {
        const config = parseHostedStoreEnv(env)
        const store = await authorityStore()
        const shared = options.clock === undefined ? {} : { clock: options.clock }
        const clock = options.clock ?? systemClock
        // The hosted operator-sandbox resolver (#1219): gates each sandbox
        // call on the repository's latest deposited effective config and
        // reuses one composed backend per repository, revision and OIDC
        // value, with the store token cached until near expiry.
        const sandboxResolver =
          sandboxOrigin === undefined || sandboxCapability === undefined
            ? undefined
            : createOperatorSandboxResolver({
                store,
                clock,
                canPublish: sandboxCapability.canPublish,
                // Mint the provider's repo-scoped, short-lived store token
                // locally (least privilege). The guest never receives it: its
                // environment is built from an empty record plus the
                // configured forwarded names. The token only satisfies the
                // provider's construction authority precondition.
                issueStoreToken: (repo, expiresAt) =>
                  (
                    options.issueDispatcherCredential ??
                    (async (repo: string, creator: string, expiresAt: Date) => {
                      const credentials = await openPostgresCredentialStoreFromEnv(env)
                      try {
                        return (
                          await credentials.issue(repo, creator, {
                            purpose: 'dispatcher',
                            expiresAt,
                          })
                        ).token
                      } finally {
                        await credentials.close()
                      }
                    })
                  )(repo, 'system:hosted-operator-sandbox', expiresAt),
                credentialKey: (credentials) =>
                  sandboxCompositionEnv(env, credentials).VERCEL_OIDC_TOKEN ?? '',
                // Refuse a deployment that lacks what the fallback provider
                // needs before minting a store token; the same decision runs
                // again inside the composition.
                preflight: ({ config, credentials }) => {
                  hostedOperatorSandboxComposition(config, sandboxCompositionEnv(env, credentials))
                },
                compose: ({ repo, config, storeToken, credentials }) =>
                  (options.composeOperatorSandbox ?? createHostedOperatorSandboxService)({
                    store,
                    repo,
                    config,
                    env: sandboxCompositionEnv(env, credentials),
                    storeRef: sandboxOrigin,
                    storeToken,
                    clock,
                    ...(options.background !== undefined ? { background: options.background } : {}),
                  }),
                report: (error) =>
                  report(error, new Request('ab://operator-sandbox-composition'), 'operator'),
              })
        const publication =
          options.syncPlacement ??
          ('syncDispatchPlacement' in store
            ? (repo: string, desired: DispatchPlacementFact) =>
                (
                  store as BuildStore & {
                    syncDispatchPlacement(
                      repo: string,
                      desired: DispatchPlacementFact,
                    ): Promise<DispatchPlacement>
                  }
                ).syncDispatchPlacement(repo, desired)
            : undefined)
        let placementConfiguration:
          | {
              selection: ReturnType<typeof dispatcherSelection>
              origin: string
            }
          | false
          | undefined
        const storeServer = createStoreServer({
          store,
          ...(publication
            ? {
                placement: (repo: string) => {
                  placementConfiguration ??= dispatcherEnabled(env)
                    ? {
                        selection: dispatcherSelection(
                          parseDispatcherRepositories(env.AB_DISPATCHER_REPOSITORIES),
                        ),
                        origin: dispatcherOrigin(env),
                      }
                    : false
                  if (placementConfiguration === false) return publication(repo, { hosted: false })
                  const { selection, origin } = placementConfiguration
                  return publication(
                    repo,
                    selection.includes(repo) ? { hosted: true, origin } : { hosted: false },
                  )
                },
              }
            : {}),
          requireRegistered: async (repo) => {
            if (!(await projects.has(repo)))
              throw new MachineAuthError(403, 'project not registered')
          },
          secret: config.secret,
          auth: machineAuth(),
          maxArtifactBytes: HOSTED_ARTIFACT_MAX_BYTES,
          maxTicketAssetRequestBytes: HOSTED_TICKET_ASSET_REQUEST_MAX_BYTES,
          maxEventWaitSeconds: HOSTED_EVENT_WAIT_MAX_SECONDS,
          onInternalError: (error, req) => reportProtocolFailure(error, req, 'store'),
          ...shared,
        })
        const operatorServer = createOperatorServer({
          auth: machineAuth(),
          projects,
          store,
          secret: config.secret,
          ticketBackend: {
            contextFor: ticketContext,
            sourceFor: async (context) => (await openTicketBackend()).sourceFor(context),
            statesFor: async (context, source) =>
              (await openTicketBackend()).statesFor(context, source),
          },
          onInternalError: (error, req) => reportProtocolFailure(error, req, 'operator'),
          ...(sandboxResolver !== undefined ? { sandboxResolver } : {}),
          ...(options.canonicalSkills !== undefined
            ? { canonicalSkills: options.canonicalSkills }
            : {}),
          ...shared,
        })
        return (req: Request) =>
          new URL(req.url).pathname.startsWith('/operator/v1/')
            ? operatorServer.fetch(req)
            : storeServer.fetch(req)
      })()
      storeHandlerPromise = attempt
      void attempt.catch(() => {
        if (storeHandlerPromise === attempt) storeHandlerPromise = undefined
      })
    }
    return storeHandlerPromise
  }

  const openTicketHandler = () => {
    ticketHandlerPromise ??= (async () => {
      const config = parseHostedStoreEnv(env)
      return createTicketServer({
        auth: machineAuth(),
        observePrincipal,
        secret: config.secret,
        grants: await (options.openTicketGrants
          ? options.openTicketGrants(config.postgres.url)
          : Promise.resolve(new PostgresTicketGrantStore(lease()))),
        statesFor: async (context, principal, source) => {
          const repo = context.repo ?? (principal.kind !== 'admin' ? principal.repo : undefined)
          if (!repo) throw new MachineAuthError(403, 'project required')
          return (await openTicketBackend()).statesFor(await ticketContext(repo), source)
        },
        policy: {
          get: async (repo) => {
            if (!(await projects.has(repo)))
              throw new MachineAuthError(403, 'project not registered')
            return (await openPolicy()).get(repo)
          },
          put: async (repo, policy, writer, publish) => {
            if (!(await projects.has(repo)))
              throw new MachineAuthError(403, 'project not registered')
            // A new project can publish before its first dispatcher run. Only
            // a real previous policy/config supplies historical names to retain.
            const priorPolicy = await (await openPolicy()).get(repo)
            let hasPriorConfig = false
            if (!priorPolicy) {
              const priorStore = await openTicketStore()
              if (await priorStore.getRepo(repo))
                hasPriorConfig = (await configReference(priorStore, repo)).reference !== undefined
            }
            if (priorPolicy || hasPriorConfig) {
              const previous = await ticketContext(repo)
              if (previous.tickets.source === 'hosted') {
                const source = await (await openTicketBackend()).sourceFor(previous)
                await source.listStates?.()
              }
            }
            return (await openPolicy()).put(repo, policy, writer, publish)
          },
        },
        ...(options.diagnostic === undefined ? {} : { diagnostic: options.diagnostic }),
        sourceFor: async (context, principal) => {
          if (principal.kind === 'internal')
            throw new MachineAuthError(
              403,
              'internal operator credential may only access operator routes',
            )
          const repo =
            context.repo !== undefined
              ? normalizeProjectRepository(context.repo)
              : principal.kind === 'project' ||
                  principal.kind === 'delegated' ||
                  principal.kind === 'ticket-grant'
                ? principal.repo
                : undefined
          if (!repo)
            throw new MachineAuthError(
              403,
              'owner ticket requests require context.repo naming a registered project',
            )
          requireProject(principal, repo)
          if (!(await projects.has(repo))) throw new MachineAuthError(403, 'project not registered')
          return (await openTicketBackend()).sourceFor(await ticketContext(repo))
        },
        onInternalError: (error, req) => reportProtocolFailure(error, req, 'tickets'),
        ...(options.clock === undefined ? {} : { clock: options.clock }),
      }).fetch
    })()
    return ticketHandlerPromise
  }

  let connections: ReturnType<typeof openPostgresConnectionStoreFromEnv> | undefined
  let connectionCredentials: ReturnType<typeof openPostgresCredentialStoreFromEnv> | undefined
  const connectionHandler = createConnectionHandler({
    store: () =>
      (connections ??= openPostgresConnectionStoreFromEnv(env).catch((error) => {
        connections = undefined
        throw error
      })),
    credentials: () =>
      (connectionCredentials ??= openPostgresCredentialStoreFromEnv(env).catch((error) => {
        connectionCredentials = undefined
        throw error
      })),
    machineAuth,
    baseURL: hostedPublicOrigin(env) ?? '',
    onInternalError: (error, req) => report(error, req, 'connections'),
  })
  let secrets: Promise<ProjectSecretsManagement> | undefined
  const access = accessForEnv(env)
  const secretHandler = projectSecretsHandler({
    auth: machineAuth,
    canAccess:
      options.secretMembership ??
      (async (user, repo) => {
        const actor = await access.principal(user)
        return !!actor && (await access.canAccess(actor, repo))
      }),
    store: () =>
      (secrets ??= (options.openSecrets ?? openPostgresProjectSecretsFromEnv)(env).catch(
        (error) => {
          secrets = undefined
          throw error
        },
      )),
    onInternalError: (error, req) => report(error, req, 'secrets'),
  })
  let webhookKeys: Promise<WebhookKeys> | undefined
  const openWebhookKeys = () =>
    (webhookKeys ??= (options.openWebhookKeys ?? openPostgresWebhookKeysFromEnv)(env).catch(
      (error) => {
        webhookKeys = undefined
        throw error
      },
    ))
  const keyHandler = webhookKeyHandler({
    auth: machineAuth,
    canAccess:
      options.secretMembership ??
      (async (user, repo) => {
        const actor = await access.principal(user)
        return !!actor && (await access.canAccess(actor, repo))
      }),
    keys: openWebhookKeys,
    origin: (req) => hostedPublicOrigin(env) ?? new URL(req.url).origin,
    onInternalError: (error, req) => report(error, req, 'webhooks'),
  })
  const dispatchTrigger =
    options.dispatchTrigger !== undefined
      ? (options.dispatchTrigger ?? undefined)
      : dispatchTriggerFromEnv(env, {
          report: (error) => {
            void report(error, new Request('ab://dispatch-trigger'), 'webhooks')
          },
        })
  const deliveryHandler = githubWebhookHandler({
    keys: openWebhookKeys,
    store: authorityStore,
    ...(dispatchTrigger !== undefined ? { trigger: dispatchTrigger } : {}),
    ...(options.background !== undefined ? { background: options.background } : {}),
    now: () => (options.clock ?? systemClock)().getTime(),
    onInternalError: (error, req) => report(error, req, 'webhooks'),
  })

  let inFlight = 0
  let closing = false
  let drained: (() => void) | undefined
  const track = async <T>(work: () => Promise<T>): Promise<T> => {
    inFlight += 1
    try {
      return await work()
    } finally {
      inFlight -= 1
      if (inFlight === 0) drained?.()
    }
  }
  let closed: Promise<void> | undefined
  const close = () => {
    closed ??= (async () => {
      closing = true
      if (inFlight > 0) await new Promise<void>((resolve) => (drained = resolve))
      // Close only what resolved; a rejected or never-started open holds nothing.
      const opened = async (promise: Promise<unknown> | undefined) => {
        const value = await promise?.catch(() => undefined)
        const closable = value as { close?: unknown } | undefined
        if (typeof closable?.close === 'function') await (closable.close as () => Promise<void>)()
      }
      const results = await Promise.allSettled([
        opened(projectPromise),
        opened(credentialPromise),
        opened(delegationStore),
        opened(databasePromise),
        opened(connections),
        opened(connectionCredentials),
        opened(secrets),
        opened(webhookKeys),
        ...leases.map((sql) => sql.close()),
      ])
      const failure = results.find((result) => result.status === 'rejected')
      if (failure) throw (failure as PromiseRejectedResult).reason
    })()
    return closed
  }

  /** Every request's route; `route.backend` names what served it for the
   * request log. */
  function handle(req: Request, route: { backend: string | null }): Promise<Response> {
    if (closing) return Promise.resolve(saturatedResponse())
    return track(() =>
      withHostedProjectContext(() =>
        withRepositoryReads(async () => {
          const url = new URL(req.url)
          if (url.pathname.startsWith('/secrets/v1/')) {
            route.backend = 'secrets'
            return secretHandler(req)
          }
          // GitHub sends no Autobuild identity headers: routed before that gate.
          if (url.pathname === WEBHOOK_KEY_PATH) {
            route.backend = 'webhooks'
            return keyHandler(req)
          }
          if (url.pathname.startsWith(GITHUB_WEBHOOK_PATH)) {
            route.backend = 'webhooks'
            return deliveryHandler(req)
          }
          if (url.pathname.startsWith('/connect/v1/')) {
            route.backend = 'connections'
            return connectionHandler(req)
          }
          // Unauthenticated and store-free: one bounded log line per report.
          if (req.method === 'POST' && url.pathname === BROWSER_ERROR_ENDPOINT) {
            route.backend = 'client-errors'
            return handleBrowserErrorReport(req, {
              log: options.logBrowserError ?? ((line) => console.error(line)),
              serverDeployment: deploymentIdentity(env),
            })
          }
          if (req.method === 'GET' && url.pathname === '/health') {
            route.backend = 'health'
            return Response.json({
              ok: true,
              capabilities: [
                BUILD_CREATION_KEY_CAPABILITY,
                ...(options.syncPlacement || !options.openStore
                  ? [DISPATCH_PLACEMENT_CAPABILITY]
                  : []),
              ],
              ...healthIdentity(
                req.headers.get(AUTOBUILD_VERSION_HEADER),
                req.headers.get(REMOTE_STORE_PROTOCOL_VERSION_HEADER),
              ),
            })
          }

          const backend = hostedBackend(req, url.pathname)
          if (backend === undefined) return notFound(req, url.pathname)
          route.backend = backend

          const clientAutobuild = req.headers.get(AUTOBUILD_VERSION_HEADER)
          const clientProtocol = req.headers.get(REMOTE_STORE_PROTOCOL_VERSION_HEADER)
          const mismatch = clientIdentityError(clientAutobuild, clientProtocol)
          if (mismatch !== undefined) {
            return Response.json(
              {
                error: mismatch,
                kind: 'conflict',
              },
              { status: 409 },
            )
          }

          try {
            const response =
              backend === 'tickets'
                ? await (await openTicketHandler())(req)
                : await (await openStoreHandler())(req)
            const failure = requestsWithInternalFailures.get(req)
            if (response.status < 500 || failure === undefined) return response
            return failure ? saturatedResponse() : internalError()
          } catch (error) {
            await report(error, req, backend)
            return isPostgresSaturationError(error) ? saturatedResponse() : internalError()
          }
        }),
      ),
    )
  }

  return {
    projects,
    machineAuth,
    operatorTools,
    close,
    async listsSandboxTools(repo: string): Promise<boolean> {
      if (sandboxCapability === undefined) return false
      return track(() =>
        withHostedProjectContext(() =>
          withRepositoryReads(async () => sandboxToolsListed(await authorityStore(), repo)),
        ),
      )
    },
    fetch(req: Request): Promise<Response> {
      const startedAt = requestTimer()
      const route: { backend: string | null } = { backend: null }
      const logged = (status: number) => {
        try {
          logRequest(
            storeRequestLine({
              method: req.method,
              path: new URL(req.url).pathname,
              backend: route.backend,
              status,
              ms: requestTimer() - startedAt,
              caller: requestCaller(req),
              principal: principalLogFields(principals.get(req)),
            }),
          )
        } catch {
          // Diagnostics must never alter the public response.
        }
      }
      return handle(req, route).then(
        (response) => {
          logged(response.status)
          return response
        },
        (error: unknown) => {
          logged(500)
          throw error
        },
      )
    },
  }
}
