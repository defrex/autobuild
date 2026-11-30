import { openPostgresBuildStoreFromEnv } from '@defrex/autobuild-postgres-store'
import type { DispatchPlacementFact } from '@defrex/autobuild/remote-store'
import { ProjectSecretError } from '@defrex/autobuild/project-secrets'
import {
  openPostgresProjectSecretsFromEnv,
  type ProjectSecretsResolver,
  type SecretSnapshot,
} from '@defrex/autobuild-postgres-store/project-secrets'
import {
  openPostgresCredentialStoreFromEnv,
  type DispatcherCredentialStore,
} from '@defrex/autobuild-postgres-store/credentials'
import {
  openPostgresProjectRegistryFromEnv,
  normalizeProjectRepository,
  type ProjectRegistryReader,
} from '@defrex/autobuild-postgres-store/projects'
/**
 * The hosted dispatcher (AUT-303): a cron-authenticated HTTP surface that
 * makes this deployment the kernel owner. One authorized invocation runs, per
 * configured repository, one bounded origin-mode dispatcher tick by re-driving
 * the SAME dispatch kernel an operator runs locally (`abDispatch` with
 * `--repository`, AUT-302) — claim, provision, launch, observe, settle, merge
 * PRs, janitor, lease sweep. Nothing about the loop is reimplemented here;
 * overlap safety stays in the durable repository lease (a losing invocation
 * records `dispatcher.tick-yielded`) and missed ticks stay a resume decision.
 *
 * Identity: each repository tick mints `hosted-dispatcher-<uuid>` as the
 * kernelRunId. That id is the repository-lease holder and it tags every tick
 * report, run boundary, and deposited `dispatcher-effective-config` artifact,
 * so the web dashboard's repository journal shows hosted activity exactly as
 * it shows a local one. Each project invocation issues an opaque stored
 * credential with immutable dispatcher purpose and a short crash-safety expiry. It
 * grants that registered project's raw store and ticket access only. It is
 * live only during the tick; spawned builds use independent lifecycle-bound grants. Credentials never enter logs,
 * responses or errors.
 *
 * This surface is deliberately NOT routed through `createHostedStoreService`:
 * the machine routes gate on Autobuild version headers a bare cron request
 * cannot send, and cron authorization is the deployment's `CRON_SECRET`, not a
 * minted token. It is its own small protocol beside the store, ticket, and
 * operator servers.
 */
import { createHash, randomUUID, timingSafeEqual } from 'node:crypto'
import type { Clock } from '@defrex/autobuild/plugin-sdk'
import { spawnExec } from '@defrex/autobuild/git-worktree'
import { abDispatch, type DispatchOpts } from '@defrex/autobuild/cli'
import {
  parseHostedStoreEnv,
  parseDispatcherRepositories,
  dispatcherSelection,
  dispatcherEnabled,
  dispatcherOrigin,
  type HostedStoreEnv,
} from '@defrex/autobuild-hosted-store-service'
import { locateShippedGitOnce, shippedGitExec, type LocateShippedGitResult } from './shipped-git'

/** The service environment the dispatcher reads. Secrets are only ever taken
 * through `parseHostedStoreEnv`'s already-validated fields. */
export type HostedDispatcherEnv = HostedStoreEnv

export interface HostedDispatcherConfig {
  /** The deployment's `AB_STORE_SECRET` — the signing secret the Store and
   * ticket servers verify tokens with, reused so a minted credential is
   * accepted everywhere it is presented. `CRON_SECRET` is never a signing
   * input and the two are never coupled. */
  secret: string
  /** The deployment's public origin, used as `AB_STORE` for the kernel, the
   * hosted ticket source, and guests. */
  origin: string
  /** Explicit normalized repository selection, in configured order; absent queries all registered projects. */
  repositories?: readonly string[]
  /** Optional per-repository GitHub token overrides (`AB_DISPATCHER_GITHUB_TOKENS`),
   * keyed by the same normalized https identities as `repositories`. A
   * repository with an override authenticates its forge operations with it;
   * every other repository keeps the shared service-environment credential.
   * Values are never logged, echoed, or deposited. */
  githubTokenOverrides: ReadonlyMap<string, string>
  /** Tick budget per invocation in seconds (default 240, inside Vercel's
   * 300 s default function duration). */
  budgetSeconds: number
  /** Upper bound on cron credential TTL (default 7 days); actual expiry is at most deadline plus 60 seconds. */
  tokenTtlSeconds: number
  /** The cron authorization shared secret; blank/unset disables the endpoint. */
  cronSecret?: string
}

const DEFAULT_BUDGET_SECONDS = 240
const MIN_BUDGET_SECONDS = 10
const MAX_BUDGET_SECONDS = 780
const DEFAULT_TOKEN_TTL_SECONDS = 604800
const MIN_TOKEN_TTL_SECONDS = 3600

function integerSetting(env: HostedDispatcherEnv, name: string, fallback: number): number {
  const raw = env[name]?.trim()
  if (raw === undefined || raw === '') return fallback
  const value = Number(raw)
  if (!Number.isInteger(value)) throw new Error(`${name} must be an integer`)
  return value
}

/** Parse the optional per-repository forge-credential override map
 * (`AB_DISPATCHER_GITHUB_TOKENS`): a JSON object mapping repository identities
 * (same normalization as the repository set, so an operator may spell either
 * form) to GitHub token material. Unset or blank means no overrides —
 * behavior is byte-identical to the shared-credential-only deployment. Every
 * key must name a repository in the resolved served set, so a typo fails
 * loudly instead of silently leaving a repository on the shared identity.
 * Error messages name the variable and the offending identity — never a value. */
function githubTokenOverrides(
  env: HostedDispatcherEnv,
  repositories?: readonly string[],
): Map<string, string> {
  const raw = env.AB_DISPATCHER_GITHUB_TOKENS?.trim()
  if (raw === undefined || raw === '') return new Map()
  let parsed: unknown
  try {
    parsed = JSON.parse(raw)
  } catch {
    // JSON.parse error text can embed fragments of its input; rethrow a fixed
    // message so token material never reaches a log or response.
    throw new Error(
      'AB_DISPATCHER_GITHUB_TOKENS must be a JSON object mapping repository identities to GitHub tokens',
    )
  }
  if (typeof parsed !== 'object' || parsed === null || Array.isArray(parsed)) {
    throw new Error(
      'AB_DISPATCHER_GITHUB_TOKENS must be a JSON object mapping repository identities to GitHub tokens',
    )
  }
  const overrides = new Map<string, string>()
  for (const [rawKey, value] of Object.entries(parsed as Record<string, unknown>)) {
    // Entries are repository identities — normalized https origins, exactly
    // like the repository set — so an operator-spelled
    // `git@github.com:acme/app.git` matches the served `https://` identity.
    let identity: string
    try {
      identity = normalizeProjectRepository(rawKey)
    } catch {
      throw new Error('AB_DISPATCHER_GITHUB_TOKENS contains an invalid repository identity')
    }
    if (repositories !== undefined && !repositories.includes(identity)) {
      throw new Error(
        `AB_DISPATCHER_GITHUB_TOKENS contains a key that is not a served repository: ${JSON.stringify(rawKey)}`,
      )
    }
    if (typeof value !== 'string' || value.trim() === '') {
      throw new Error(
        `AB_DISPATCHER_GITHUB_TOKENS contains a blank value for repository ${JSON.stringify(identity)}`,
      )
    }
    // Two spellings can normalize to one identity; a duplicate would make the
    // effective credential depend on JSON key order, so it is rejected.
    if (overrides.has(identity)) {
      throw new Error(
        `AB_DISPATCHER_GITHUB_TOKENS names repository ${JSON.stringify(identity)} more than once`,
      )
    }
    overrides.set(identity, value.trim())
  }
  return overrides
}

/** Parse the dispatcher configuration from the service environment. Called per
 * tick, so a misconfigured deployment fails loudly per invocation (naming the
 * offending variable, never a value) rather than at module load. */
export function parseHostedDispatcherEnv(env: HostedDispatcherEnv): HostedDispatcherConfig {
  // The signing secret is NOT a new variable: it is the deployment's
  // AB_STORE_SECRET, validated once here together with the rest of the store
  // configuration.
  const secret = parseHostedStoreEnv(env).secret
  const origin = dispatcherOrigin(env)
  const rawRepositories = env.AB_DISPATCHER_REPOSITORIES
  const repositories =
    rawRepositories === undefined ? undefined : parseDispatcherRepositories(rawRepositories)
  const rawBudget = integerSetting(env, 'AB_DISPATCHER_BUDGET_SECONDS', DEFAULT_BUDGET_SECONDS)
  const budgetSeconds = Math.min(MAX_BUDGET_SECONDS, Math.max(MIN_BUDGET_SECONDS, rawBudget))
  const tokenTtlSeconds = integerSetting(
    env,
    'AB_DISPATCHER_TOKEN_TTL_SECONDS',
    DEFAULT_TOKEN_TTL_SECONDS,
  )
  if (tokenTtlSeconds < MIN_TOKEN_TTL_SECONDS) {
    throw new Error(
      `AB_DISPATCHER_TOKEN_TTL_SECONDS must be at least ${MIN_TOKEN_TTL_SECONDS}; ` +
        'this is an upper bound on cron credential TTL, independent of delegated guest authority',
    )
  }
  const githubTokenOverridesMap = githubTokenOverrides(env, repositories)
  const cronSecret = env.CRON_SECRET?.trim()
  return {
    secret,
    origin,
    ...(repositories !== undefined ? { repositories } : {}),
    githubTokenOverrides: githubTokenOverridesMap,
    budgetSeconds,
    tokenTtlSeconds,
    ...(cronSecret !== undefined && cronSecret !== '' ? { cronSecret } : {}),
  }
}

/** One configured repository's outcome inside one invocation. */
export interface HostedDispatcherRepositoryOutcome {
  repository: string
  /** `ticked` — the kernel ran one tick; `failed` — the tick threw (the error
   * message names variables, never secret values); `skipped` — the invocation
   * budget no longer covers a minimum-remaining floor, so the next invocation
   * resumes the work. */
  outcome: 'ticked' | 'failed' | 'skipped'
  /** This tick's durable run identity (`hosted-dispatcher-<uuid>`). */
  runId?: string
  error?: string
}

export interface HostedDispatcherTickSummary {
  /** Epoch ms this invocation's work was bounded by. */
  deadlineAt: number
  repositories: HostedDispatcherRepositoryOutcome[]
}

export interface HostedDispatcherOptions {
  syncPlacement?: (repo: string, desired: DispatchPlacementFact) => Promise<unknown>
  openSecrets?: (env: HostedDispatcherEnv) => Promise<ProjectSecretsResolver>
  /** Per-repository credential lifecycle; child grants are independent of these rows. */
  openDispatcherCredentials?: (
    env: HostedDispatcherEnv,
  ) => Promise<
    Pick<
      DispatcherCredentialStore,
      'issue' | 'deleteDispatcherCredential' | 'pruneDispatcherCredentials' | 'close'
    >
  >
  openProjectRegistry?: (env: HostedDispatcherEnv) => Promise<ProjectRegistryReader>
  /** Service environment; defaults to `process.env`. */
  env?: HostedDispatcherEnv
  clock?: Clock
  /** The kernel entry. Defaults to the real `abDispatch`; integration tests
   * wrap it with `wire`/`nonStoreWire` fakes and `originConfigTransport`. */
  dispatch?: (opts: DispatchOpts) => Promise<void>
  /** Find the deployment's shipped Git (`ship-deployment` stages it). Resolved
   * once per invocation; defaults to the per-process memoized locator. When it
   * fails, kernel Git falls back to the host `PATH` and the kernel reports the
   * durable kernel-Git condition if that cannot run either. */
  locateGit?: () => Promise<LocateShippedGitResult>
  /** Where the kernel's own report lines go. Unset, they are forwarded to
   * `log`/`logError` prefixed with the repository so a deployment's runtime
   * logs carry every tick report and warning the kernel prints locally. */
  stdout?: (line: string) => void
  stderr?: (line: string) => void
  /** Operational log sink for the endpoint and per-repository outcomes
   * (default `console.log`). Every line starts with `hosted-dispatcher` and
   * carries the invocation id; secrets and minted tokens never reach it. */
  log?: (line: string) => void
  /** Error-level sink (default `console.error`): rejected invocations,
   * configuration failures with the offending variable, and failed repository
   * ticks with the kernel error's stack. */
  logError?: (line: string) => void
}

/** Below this much remaining budget a further repository is recorded as
 * `skipped` instead of started, so one invocation always answers and the
 * unfinished repository resumes on the next one. */
const MIN_REMAINING_MS = 20_000

const LOG_PREFIX = 'hosted-dispatcher'

function invocationId(): string {
  return `inv_${randomUUID().slice(0, 8)}`
}

function errorDetail(error: unknown): string {
  if (error instanceof Error) {
    const cause =
      error.cause instanceof Error
        ? `\n  caused by: ${error.cause.stack ?? error.cause.message}`
        : error.cause !== undefined
          ? `\n  caused by: ${String(error.cause)}`
          : ''
    return `${error.stack ?? `${error.name}: ${error.message}`}${cause}`
  }
  return String(error)
}

/** The kernel owner. One `tick()` per authorized invocation; repositories run
 * sequentially and fully isolated — one repository's failure never stops
 * another. Overlap correctness lives in the durable journal: the repository
 * supervisor lease makes a loser record `dispatcher.tick-yielded`; the
 * response does not re-derive it. */
/** Per-invocation credentials that arrive with the request rather than the
 * environment. */
export interface HostedDispatcherInvocation {
  /** The Vercel OIDC token a Vercel Function receives on the
   * `x-vercel-oidc-token` request header. It becomes the kernel's
   * `VERCEL_OIDC_TOKEN` when the environment carries none, so the Sandbox SDK
   * authenticates as the deployment. Never logged. */
  oidcToken?: string
}

/** Which Sandbox credential the kernel will present, for the tick log line. */
function sandboxAuthSource(
  env: HostedDispatcherEnv,
  invocation: HostedDispatcherInvocation,
): 'oidc-env' | 'oidc-header' | 'token' | 'none' {
  if (env.VERCEL_OIDC_TOKEN) return 'oidc-env'
  if (invocation.oidcToken) return 'oidc-header'
  if (env.VERCEL_TOKEN && env.VERCEL_TEAM_ID && env.VERCEL_PROJECT_ID) return 'token'
  return 'none'
}

/** A tick started after `close()` rejects with this error. */
export class HostedDispatcherClosingError extends Error {
  constructor() {
    super('hosted dispatcher is closing')
    this.name = 'HostedDispatcherClosingError'
  }
}

export function createHostedDispatcher(options: HostedDispatcherOptions = {}): {
  tick(
    invocation?: string,
    credentials?: HostedDispatcherInvocation,
  ): Promise<HostedDispatcherTickSummary>
  /** Refuse new ticks, wait for in-flight ones, then close the cached
   * registry, placement store and secrets resolver, releasing their
   * shared-pool leases. Memoized. The process entry closes the process-wide
   * pools (`closeSharedPostgresPools()`) afterwards. */
  close(): Promise<void>
  readonly closing: boolean
} {
  const env = options.env ?? process.env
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

  let placementStore: ReturnType<typeof openPostgresBuildStoreFromEnv> | undefined
  const syncPlacement =
    options.syncPlacement ??
    (async (repo: string, desired: DispatchPlacementFact) => {
      placementStore ??= openPostgresBuildStoreFromEnv(env).catch((error) => {
        placementStore = undefined
        throw error
      })
      return (await placementStore).syncDispatchPlacement(repo, desired)
    })
  let secrets: Promise<ProjectSecretsResolver> | undefined
  const openSecrets = () =>
    (secrets ??= (options.openSecrets ?? openPostgresProjectSecretsFromEnv)(env).catch((error) => {
      secrets = undefined
      throw error
    }))
  const clock: Clock = options.clock ?? (() => new Date())
  const dispatch = options.dispatch ?? ((opts: DispatchOpts) => abDispatch(opts))
  const log = options.log ?? ((line: string) => console.log(line))
  const logError = options.logError ?? ((line: string) => console.error(line))
  const locateGit = options.locateGit ?? locateShippedGitOnce
  let inFlight = 0
  let closing = false
  let drained: (() => void) | undefined
  let closed: Promise<void> | undefined
  const close = () => {
    closed ??= (async () => {
      closing = true
      if (inFlight > 0) await new Promise<void>((resolve) => (drained = resolve))
      // Close only what resolved; injected readers may have no `close`.
      const opened = async (promise: Promise<unknown> | undefined) => {
        const value = await promise?.catch(() => undefined)
        const closable = value as { close?: unknown } | undefined
        if (typeof closable?.close === 'function') await (closable.close as () => Promise<void>)()
      }
      const results = await Promise.allSettled([
        opened(projectPromise),
        opened(placementStore),
        opened(secrets),
      ])
      const failure = results.find((result) => result.status === 'rejected')
      if (failure) throw (failure as PromiseRejectedResult).reason
    })()
    return closed
  }
  const kernel = {
    async tick(
      invocation = invocationId(),
      credentials: HostedDispatcherInvocation = {},
    ): Promise<HostedDispatcherTickSummary> {
      const config = parseHostedDispatcherEnv(env)
      const registered = (await (await openProjects()).list()).map((entry) => entry.repo)
      const selected = dispatcherSelection(config.repositories).filter(registered)
      const now = clock().getTime()
      const deadlineAt = now + config.budgetSeconds * 1000
      const sandboxAuth = sandboxAuthSource(env, credentials)
      // Every kernel Git command of the tick runs the shipped Git: the plain
      // exec seam and, in origin mode, the forge's credentialed kernelExec.
      const git = await locateGit().catch(
        (error: unknown): LocateShippedGitResult => ({
          ok: false,
          reason: error instanceof Error ? error.message : String(error),
        }),
      )
      const exec = git.ok ? shippedGitExec(spawnExec, git.git, { PATH: env.PATH }) : spawnExec
      const kernelGit = git.ok
        ? `shipped:${git.git.manifest.gitVersion}`
        : `host-path (${git.reason})`
      log(
        `${LOG_PREFIX} ${invocation}: tick start repositories=${selected.length} budgetSeconds=${config.budgetSeconds} origin=${config.origin} sandboxAuth=${sandboxAuth} kernelGit=${kernelGit}`,
      )
      const repositories: HostedDispatcherRepositoryOutcome[] = []
      const placementFailures = new Set<string>()
      const selection = dispatcherSelection(config.repositories)
      for (const repository of registered) {
        try {
          await syncPlacement(
            repository,
            selection.includes(repository)
              ? { hosted: true, origin: config.origin }
              : { hosted: false },
          )
        } catch (error) {
          placementFailures.add(repository)
          repositories.push({
            repository,
            outcome: 'failed',
            error: 'placement synchronization failed',
          })
          logError(
            `${LOG_PREFIX} ${invocation}: ${repository} placement synchronization failed: ${errorDetail(error)}`,
          )
        }
      }
      for (const repository of selected) {
        if (placementFailures.has(repository)) continue
        if (clock().getTime() + MIN_REMAINING_MS > deadlineAt) {
          repositories.push({ repository, outcome: 'skipped' })
          log(`${LOG_PREFIX} ${invocation}: ${repository} skipped (invocation budget exhausted)`)
          continue
        }
        const runId = `hosted-dispatcher-${randomUUID()}`
        const kernelPrefix = `${LOG_PREFIX} ${invocation}: ${repository} [kernel]`
        const stdout = options.stdout ?? ((line: string) => log(`${kernelPrefix} ${line}`))
        const stderr = options.stderr ?? ((line: string) => logError(`${kernelPrefix} ${line}`))
        const startedAt = Date.now()
        log(`${LOG_PREFIX} ${invocation}: ${repository} tick run=${runId}`)
        let snapshot: SecretSnapshot
        let resolver: ProjectSecretsResolver | undefined
        let resolutionFailed = false
        try {
          resolver = await openSecrets()
          snapshot = await resolver.resolveForTick(
            repository,
            clock().getTime() + 600_000,
            deadlineAt,
          )
        } catch (error) {
          const message =
            error instanceof ProjectSecretError ? error.message : 'project secrets unavailable'
          repositories.push({ repository, outcome: 'failed', runId, error: message })
          logError(`${LOG_PREFIX} ${invocation}: ${repository} ${message}`)
          resolutionFailed = true
          // Repair active policies without admitting any new work. If even the
          // ready subset cannot be read (for example a missing key), skip safely.
          if (!resolver?.resolveForObservation) continue
          try {
            snapshot = await resolver.resolveForObservation(repository)
          } catch {
            continue
          }
        }
        const redact = (line: string) =>
          Object.values(snapshot.env)
            .flatMap((value) => [
              value,
              JSON.stringify(value).slice(1, -1),
              ...value.split(/\r?\n/),
            ])
            .filter(Boolean)
            .sort((a, b) => b.length - a.length)
            .reduce((text, value) => text.replaceAll(value, '[redacted]'), line)
        let lifecycle:
          | Awaited<ReturnType<NonNullable<HostedDispatcherOptions['openDispatcherCredentials']>>>
          | undefined
        let issued: { token: string; credential: { id: string } } | undefined
        let failure: string | undefined
        // Even markSupplied failures retire the exact issued row. Closing the
        // store releases only its lease on the process's shared pool (the one
        // the registry, secrets and placement stores also lease), so a tick
        // opens no new pool. Closure is independent of deletion success and
        // never depends on repository-lease ownership.
        try {
          lifecycle = await (
            options.openDispatcherCredentials ?? openPostgresCredentialStoreFromEnv
          )(env)
          await lifecycle.pruneDispatcherCredentials(repository, clock())
          issued = await lifecycle.issue(repository, `system:${runId}`, {
            purpose: 'dispatcher',
            expiresAt: new Date(
              Math.min(clock().getTime() + config.tokenTtlSeconds * 1000, deadlineAt + 60_000),
            ),
          })
          const token = issued.token
          const childEnv: Record<string, string | undefined> = {
            ...env,
            ...snapshot.env,
            AB_PROJECT_ACCOUNT_ENV: JSON.stringify(snapshot.env),
            AB_STORE: config.origin,
            AB_TOKEN: token,
            ...(resolutionFailed
              ? {
                  AB_PROJECT_SECRETS_FAILED: '1',
                  AB_PROJECT_SECRETS_UNAVAILABLE: JSON.stringify(snapshot.unavailable ?? []),
                }
              : {}),
          }
          delete childEnv.AB_PROJECT_SECRETS_KEY
          // A Vercel Function receives the deployment's OIDC token as a request
          // header, not as VERCEL_OIDC_TOKEN; hand it to the kernel under that
          // name so the Sandbox SDK authenticates as the deployment. An explicit
          // environment token keeps precedence.
          if (!childEnv.VERCEL_OIDC_TOKEN && credentials.oidcToken) {
            childEnv.VERCEL_OIDC_TOKEN = credentials.oidcToken
          }
          // Per-repository forge identity: both variables are set to the
          // override so no reader (`githubTokenFromEnv` prefers GITHUB_TOKEN,
          // the publication path and init-validation accept either) can straddle
          // the override and the shared credential within one tick. Repositories
          // without an override keep the shared credential untouched.
          const forgeOverride = config.githubTokenOverrides.get(repository)
          if (forgeOverride !== undefined) {
            childEnv.GITHUB_TOKEN = forgeOverride
            childEnv.GH_TOKEN = forgeOverride
          }
          await resolver!.markSupplied(snapshot)
          await dispatch({
            // `targetRepo` here is a caller-facing identity token, not a
            // path: origin mode (AUT-302) has no checkout. `abDispatch`
            // replaces it with the per-origin scratch root before plugin
            // loading or any other filesystem consumer runs, so the token
            // never participates in cwd-relative disk resolution (AUT-604).
            targetRepo: '<hosted-dispatcher>',
            repository,
            once: true,
            plain: true,
            env: childEnv,
            exec,
            stdout: (line) => stdout(redact(line).replaceAll(token, '[redacted]')),
            stderr: (line) => stderr(redact(line).replaceAll(token, '[redacted]')),
            kernelRunId: runId,
            deadlineAt,
            // A hosted dispatcher cannot run repository-configured local
            // commands: command hooks are a config error here; url hooks are
            // delivered from this dispatcher's environment.
            localCommands: false,
            // A hosted deployment serves these projects: an unset
            // `[orchestrator].enabled` resolves enabled here.
            orchestratorHost: 'hosted',
          })
        } catch (error) {
          failure = redact(error instanceof Error ? error.message : String(error))
          // Explicit token redaction also covers errors from injected dispatchers.
          if (issued) failure = failure.replaceAll(issued.token, '[redacted]')
          let detail = redact(errorDetail(error))
          if (issued) detail = detail.replaceAll(issued.token, '[redacted]')
          logError(`${LOG_PREFIX} ${invocation}: ${repository} failed run=${runId}: ${detail}`)
        } finally {
          try {
            if (issued)
              await lifecycle!.deleteDispatcherCredential(repository, issued.credential.id)
          } catch {
            const message = 'dispatcher credential cleanup failed'
            failure = failure ? `${failure}; ${message}` : message
            logError(`${LOG_PREFIX} ${invocation}: ${repository} ${message}`)
          } finally {
            try {
              await lifecycle?.close()
            } catch {
              const message = 'dispatcher credential storage close failed'
              failure = failure ? `${failure}; ${message}` : message
              logError(`${LOG_PREFIX} ${invocation}: ${repository} ${message}`)
            }
          }
        }
        if (!resolutionFailed)
          repositories.push({
            repository,
            outcome: failure ? 'failed' : 'ticked',
            runId,
            ...(failure ? { error: failure } : {}),
          })
        else if (failure) {
          const outcome = repositories.find((entry) => entry.runId === runId)!
          outcome.error = `${outcome.error}; ${failure}`
        }
        if (!failure)
          log(
            `${LOG_PREFIX} ${invocation}: ${repository} ticked run=${runId} ms=${Date.now() - startedAt}`,
          )
      }
      const counts = { ticked: 0, failed: 0, skipped: 0 }
      for (const entry of repositories) counts[entry.outcome] += 1
      log(
        `${LOG_PREFIX} ${invocation}: tick complete ticked=${counts.ticked} failed=${counts.failed} skipped=${counts.skipped}`,
      )
      return { deadlineAt, repositories }
    },
  }
  return {
    close,
    get closing() {
      return closing
    },
    async tick(invocation, credentials) {
      if (closing) throw new HostedDispatcherClosingError()
      inFlight += 1
      try {
        return await kernel.tick(invocation, credentials)
      } finally {
        inFlight -= 1
        if (inFlight === 0) drained?.()
      }
    },
  }
}

function timingSafeStringEqual(a: string, b: string): boolean {
  const digestA = createHash('sha256').update(a).digest()
  const digestB = createHash('sha256').update(b).digest()
  return timingSafeEqual(digestA, digestB)
}

function jsonError(status: number, kind: string, error: string): Response {
  return Response.json({ error, kind }, { status })
}

/** The cron endpoint: one authorized GET runs one bounded tick per configured
 * repository. `CRON_SECRET` unset/blank disables the endpoint entirely — work
 * never runs without authorization configured. A wrong or missing bearer is
 * rejected without performing any work, compared timing-safe. */
export function createDispatcherEndpoint(options: HostedDispatcherOptions = {}): {
  fetch(request: Request): Promise<Response>
  /** Drain and close the dispatcher; see `createHostedDispatcher().close()`. */
  close(): Promise<void>
} {
  const dispatcher = createHostedDispatcher(options)
  const env = options.env ?? process.env
  const log = options.log ?? ((line: string) => console.log(line))
  const logError = options.logError ?? ((line: string) => console.error(line))
  const closingResponse = () =>
    Response.json(
      { error: 'the hosted dispatcher is shutting down; retry later', kind: 'unavailable' },
      { status: 503, headers: { 'retry-after': '2' } },
    )
  return {
    close: () => dispatcher.close(),
    async fetch(request: Request): Promise<Response> {
      const invocation = invocationId()
      const startedAt = Date.now()
      // The user agent tells a Vercel Cron invocation (`vercel-cron/1.0`)
      // apart from an operator's curl in the runtime logs; it is not trusted.
      const agent = request.headers.get('user-agent') ?? '-'
      log(
        `${LOG_PREFIX} ${invocation}: ${request.method} ${new URL(request.url).pathname} agent=${JSON.stringify(agent)}`,
      )
      const reject = (status: number, kind: string, error: string): Response => {
        logError(`${LOG_PREFIX} ${invocation}: rejected ${status} ${kind}: ${error}`)
        return jsonError(status, kind, error)
      }
      if (request.method !== 'GET') {
        return reject(405, 'method-not-allowed', 'the dispatcher endpoint answers GET only')
      }
      // Endpoint disabled: never run work without authorization configured.
      const cronSecret = env.CRON_SECRET?.trim()
      if (!dispatcherEnabled(env)) {
        return reject(
          403,
          'disabled',
          'the dispatcher endpoint is disabled: CRON_SECRET is not configured',
        )
      }
      const authorization = request.headers.get('authorization') ?? ''
      if (!timingSafeStringEqual(authorization, `Bearer ${cronSecret}`)) {
        return reject(
          401,
          'unauthorized',
          `dispatcher endpoint requires the cron bearer token (authorization header ${authorization === '' ? 'absent' : 'present but wrong'})`,
        )
      }
      if (dispatcher.closing) {
        logError(`${LOG_PREFIX} ${invocation}: rejected 503 unavailable: shutting down`)
        return closingResponse()
      }
      try {
        const oidcToken = request.headers.get('x-vercel-oidc-token')?.trim()
        const summary = await dispatcher.tick(
          invocation,
          oidcToken !== undefined && oidcToken !== '' ? { oidcToken } : {},
        )
        log(`${LOG_PREFIX} ${invocation}: 200 ok ms=${Date.now() - startedAt}`)
        return Response.json(
          { ok: true, repositories: summary.repositories },
          { headers: { 'cache-control': 'private, no-store' } },
        )
      } catch (error) {
        if (error instanceof HostedDispatcherClosingError) return closingResponse()
        // A misconfigured deployment names the offending variable, never a
        // value: every parser error is written that way.
        logError(
          `${LOG_PREFIX} ${invocation}: 500 configuration invalid ms=${Date.now() - startedAt}: ${errorDetail(error)}`,
        )
        return jsonError(
          500,
          'internal',
          error instanceof Error ? error.message : 'dispatcher configuration is invalid',
        )
      }
    },
  }
}
