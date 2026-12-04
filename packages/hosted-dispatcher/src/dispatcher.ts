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
 * The hosted dispatcher (AUT-303): an authenticated HTTP surface that makes
 * this deployment the kernel owner. It serves two modes under the same
 * authorization, budget, lease, credential, and teardown rules:
 *
 * - **Cron mode (`GET /api/dispatch`)**: runs, per selected repository in
 *   sequence, one bounded origin-mode dispatcher tick by re-driving the SAME
 *   dispatch kernel an operator runs locally (`abDispatch` with `--repository`,
 *   AUT-302) — claim, provision, launch, observe, settle, merge PRs, janitor,
 *   lease sweep. Overlap safety stays in the durable repository lease (a losing
 *   cron invocation records `dispatcher.tick-yielded`).
 * - **Single-repository mode (`GET /api/dispatch?repository=<origin>`)**:
 *   serves the webhook fast path (SPEC §8.10). It checks only that project's
 *   registration and selection, claims the repository lease itself as the
 *   kernel run id before any write, and holds it with a bootstrap heartbeat
 *   into the kernel. A refused claim ends quietly with nothing written.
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
import type { BuildStore, Clock } from '@defrex/autobuild/plugin-sdk'
import { spawnExec } from '@defrex/autobuild/git-worktree'
import {
  abDispatch,
  createInvocationBudget,
  InvocationBudgetExhaustedError,
  teardownReserveMs,
  untilAborted,
  withStoreCaller,
  type DispatchOpts,
  type TimerScheduler,
} from '@defrex/autobuild/cli'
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
  /** Wall-time bound of one invocation's work and teardown in seconds
   * (default 240, inside Vercel's 300 s function duration). Work stops a
   * teardown reserve (`min(30 s, budget/4)`) before it ends; credential
   * cleanup may take up to `CLEANUP_GRACE_MS` past it. */
  budgetSeconds: number
  /** Upper bound on cron credential TTL (default 7 days); actual expiry is at most deadline plus 60 seconds. */
  tokenTtlSeconds: number
  /** The cron authorization shared secret; blank/unset disables the endpoint. */
  cronSecret?: string
}

/** Work and teardown budget: work stops at 210 s, teardown ends by 240 s and
 * credential cleanup by 245 s, inside the 300 s function duration. */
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
   * budget no longer covers a minimum-remaining floor, its work deadline
   * passed during setup or placement sync, or in single-repository mode the
   * repository is not served or already held by a live lease. */
  outcome: 'ticked' | 'failed' | 'skipped'
  /** Why a single-repository invocation skipped before starting the kernel. */
  reason?: 'not-served' | 'lease-held'
  /** This tick's durable run identity (`hosted-dispatcher-<uuid>`). */
  runId?: string
  error?: string
}

export interface HostedDispatcherTickSummary {
  /** Epoch ms that bounded the invocation's work and teardown. */
  deadlineAt: number
  /** Epoch ms work stopped by: the budget end minus the teardown reserve. */
  workDeadlineAt: number
  repositories: HostedDispatcherRepositoryOutcome[]
}

export type HostedDispatcherRepoLeaseStore = Pick<
  BuildStore,
  'ensureRepo' | 'claimRepoLease' | 'heartbeatRepo' | 'releaseRepoLease'
>

export interface HostedDispatcherOptions {
  syncPlacement?: (repo: string, desired: DispatchPlacementFact) => Promise<unknown>
  /** Test seam for single-repository mode's quiet pre-claim of the repository
   * lease (tests pass a `MemoryBuildStore`). Production shares the lazily
   * opened Postgres build store used for placement sync. */
  repoLease?: (env: HostedDispatcherEnv) => Promise<HostedDispatcherRepoLeaseStore>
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
  /** Timer seam for the invocation budget and the credential cleanup grace;
   * defaults to real, unref'd timers. Tests inject a manual scheduler. */
  timers?: TimerScheduler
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

/** Below this much remaining work budget a further repository is recorded as
 * `skipped` instead of started, so one invocation always answers and the
 * unfinished repository resumes on the next one. */
const MIN_REMAINING_MS = 20_000

/** The least time credential cleanup gets, even past the hard deadline, so an
 * issued row is still deleted by id. */
const CLEANUP_GRACE_MS = 5_000

/** Bootstrap lease TTL and heartbeat interval for single-repository mode's
 * quiet pre-claim. They bridge only the gap between pre-claim admission and
 * the kernel's own same-holder claim, which adopts the repository's configured
 * `policy.dispatchLeaseTimeoutSeconds` TTL. */
const BOOTSTRAP_LEASE_TTL_MS = 60_000
const BOOTSTRAP_LEASE_BEAT_MS = 20_000

const DEFAULT_BOOTSTRAP_TIMERS: TimerScheduler = {
  setTimeout(handler, ms) {
    const timer = setTimeout(handler, ms)
    ;(timer as { unref?: () => void }).unref?.()
    return timer
  },
  clearTimeout(handle) {
    clearTimeout(handle as ReturnType<typeof setTimeout>)
  },
}

/** Keep a pre-claimed repository lease alive across setup until the kernel's
 * own heartbeat takes over, using a self-rescheduling `setTimeout` chain. */
function startBootstrapHeartbeat(
  leaseStore: Pick<BuildStore, 'heartbeatRepo'>,
  repository: string,
  runId: string,
  timers: TimerScheduler,
): { stop(): void } {
  let stopped = false
  let handle: unknown
  const schedule = () => {
    if (stopped) return
    handle = timers.setTimeout(() => {
      handle = undefined
      if (stopped) return
      void leaseStore.heartbeatRepo(repository, runId).then(
        (kept) => {
          if (!stopped && kept) schedule()
        },
        () => {
          if (!stopped) schedule()
        },
      )
    }, BOOTSTRAP_LEASE_BEAT_MS)
  }
  schedule()
  return {
    stop() {
      stopped = true
      if (handle !== undefined) {
        timers.clearTimeout(handle)
        handle = undefined
      }
    },
  }
}

/** A setup step the work deadline cut off: the repository is skipped. */
class SetupDeferred extends Error {}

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
    scope?: { repository?: string },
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
  const openPlacementStore = () => {
    placementStore ??= openPostgresBuildStoreFromEnv(env).catch((error) => {
      placementStore = undefined
      throw error
    })
    return placementStore
  }
  const syncPlacement =
    options.syncPlacement ??
    (async (repo: string, desired: DispatchPlacementFact) =>
      (await openPlacementStore()).syncDispatchPlacement(repo, desired))
  let customLeaseStore: Promise<HostedDispatcherRepoLeaseStore> | undefined
  const openLeaseStore = (): Promise<HostedDispatcherRepoLeaseStore> => {
    if (!options.repoLease) return openPlacementStore()
    if (!customLeaseStore) {
      const attempt = options.repoLease(env)
      customLeaseStore = attempt
      void attempt.catch(() => {
        if (customLeaseStore === attempt) customLeaseStore = undefined
      })
    }
    return customLeaseStore
  }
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
        opened(customLeaseStore),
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
      scope?: { repository?: string },
    ): Promise<HostedDispatcherTickSummary> {
      // The budget clock starts before any configuration or store work.
      const startedAtMs = clock().getTime()
      const config = parseHostedDispatcherEnv(env)
      const budgetMs = config.budgetSeconds * 1000
      const deadlineAt = startedAtMs + budgetMs
      const workDeadlineAt = deadlineAt - teardownReserveMs(budgetMs)
      const budget = createInvocationBudget({
        workDeadlineAt,
        hardDeadlineAt: deadlineAt,
        now: () => clock().getTime(),
        ...(options.timers !== undefined ? { timers: options.timers } : {}),
      })
      try {
        // Hosted requests name this invocation; its setup stage lasts until
        // a repository's dispatcher run starts.
        return await withStoreCaller({ kind: 'dispatcher', invocation, stage: 'setup' }, () =>
          tickWithin(invocation, credentials, config, budget, scope),
        )
      } finally {
        budget.dispose()
      }
    },
  }

  function graceSignal(ms: number): { signal: AbortSignal; dispose(): void } {
    if (options.timers === undefined) return { signal: AbortSignal.timeout(ms), dispose() {} }
    const timers = options.timers
    const controller = new AbortController()
    const handle = timers.setTimeout(() => controller.abort(), ms)
    return { signal: controller.signal, dispose: () => timers.clearTimeout(handle) }
  }

  function logTickComplete(
    invocation: string,
    repositories: readonly HostedDispatcherRepositoryOutcome[],
  ): void {
    const counts = { ticked: 0, failed: 0, skipped: 0 }
    for (const entry of repositories) counts[entry.outcome] += 1
    log(
      `${LOG_PREFIX} ${invocation}: tick complete ticked=${counts.ticked} failed=${counts.failed} skipped=${counts.skipped}`,
    )
  }

  async function resolveKernelGit(): Promise<{ exec: typeof spawnExec; kernelGit: string }> {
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
    return { exec, kernelGit }
  }

  async function syncRepositoryPlacement(
    invocation: string,
    repository: string,
    desired: DispatchPlacementFact,
    budget: ReturnType<typeof createInvocationBudget>,
  ): Promise<'synced' | 'deferred' | 'failed'> {
    if (budget.work.aborted) return 'deferred'
    try {
      const synced = await untilAborted(syncPlacement(repository, desired), budget.work)
      return synced.settled ? 'synced' : 'deferred'
    } catch (error) {
      logError(
        `${LOG_PREFIX} ${invocation}: ${repository} placement synchronization failed: ${errorDetail(error)}`,
      )
      return 'failed'
    }
  }

  async function runRepository(
    invocation: string,
    credentials: HostedDispatcherInvocation,
    config: HostedDispatcherConfig,
    budget: ReturnType<typeof createInvocationBudget>,
    exec: typeof spawnExec,
    repository: string,
    repositories: HostedDispatcherRepositoryOutcome[],
    opts?: { runId?: string },
  ): Promise<void> {
    const deadlineAt = budget.hardDeadlineAt
    const workDeadlineAt = budget.workDeadlineAt
    const runId = opts?.runId ?? `hosted-dispatcher-${randomUUID()}`
    const kernelPrefix = `${LOG_PREFIX} ${invocation}: ${repository} [kernel]`
    const stdout = options.stdout ?? ((line: string) => log(`${kernelPrefix} ${line}`))
    const stderr = options.stderr ?? ((line: string) => logError(`${kernelPrefix} ${line}`))
    const startedAt = Date.now()
    log(`${LOG_PREFIX} ${invocation}: ${repository} tick run=${runId}`)
    let snapshot: SecretSnapshot
    let resolver: ProjectSecretsResolver | undefined
    let resolutionFailed = false
    const setupSkipped = (): void => {
      repositories.push({ repository, outcome: 'skipped', runId })
      log(
        `${LOG_PREFIX} ${invocation}: ${repository} skipped (invocation budget exhausted during setup)`,
      )
    }
    try {
      const opened = await untilAborted(openSecrets(), budget.work)
      if (!opened.settled) {
        setupSkipped()
        return
      }
      resolver = opened.value
      const resolved = await untilAborted(
        resolver.resolveForTick(repository, clock().getTime() + 600_000, deadlineAt),
        budget.work,
      )
      if (!resolved.settled) {
        setupSkipped()
        return
      }
      snapshot = resolved.value
    } catch (error) {
      const message =
        error instanceof ProjectSecretError ? error.message : 'project secrets unavailable'
      repositories.push({ repository, outcome: 'failed', runId, error: message })
      logError(`${LOG_PREFIX} ${invocation}: ${repository} ${message}`)
      resolutionFailed = true
      // Repair active policies without admitting any new work. If even the
      // ready subset cannot be read (for example a missing key), skip safely.
      if (!resolver?.resolveForObservation) return
      try {
        const observed = await untilAborted(resolver.resolveForObservation(repository), budget.work)
        if (!observed.settled) return
        snapshot = observed.value
      } catch {
        return
      }
    }
    const redact = (line: string) =>
      Object.values(snapshot.env)
        .flatMap((value) => [value, JSON.stringify(value).slice(1, -1), ...value.split(/\r?\n/)])
        .filter(Boolean)
        .sort((a, b) => b.length - a.length)
        .reduce((text, value) => text.replaceAll(value, '[redacted]'), line)
    let lifecycle:
      | Awaited<ReturnType<NonNullable<HostedDispatcherOptions['openDispatcherCredentials']>>>
      | undefined
    let issued: { token: string; credential: { id: string } } | undefined
    let failure: string | undefined
    // Set when the work deadline cut setup off, or the kernel reported the
    // budget spent before its run started: the repository is skipped.
    let budgetSkipped = false
    // A credential open or issue whose race the work deadline won is still
    // owned: cleanup compensates for it if it completes late.
    let pendingOpen: Promise<NonNullable<typeof lifecycle>> | undefined
    let pendingIssue: Promise<NonNullable<typeof issued>> | undefined
    const expiresAt = new Date(
      Math.min(clock().getTime() + config.tokenTtlSeconds * 1000, deadlineAt + 60_000),
    )
    const setup = async <T>(work: Promise<T>): Promise<T> => {
      const raced = await untilAborted(work, budget.work)
      if (!raced.settled) throw new SetupDeferred()
      return raced.value
    }
    // Even markSupplied failures retire the exact issued row. Closing the
    // store releases only its lease on the process shared pool, so a tick
    // opens no new pool. Closure is independent of deletion success and
    // never depends on repository-lease ownership.
    try {
      if (budget.work.aborted) throw new SetupDeferred()
      pendingOpen = (options.openDispatcherCredentials ?? openPostgresCredentialStoreFromEnv)(env)
      lifecycle = await setup(pendingOpen)
      pendingOpen = undefined
      await setup(lifecycle.pruneDispatcherCredentials(repository, clock()))
      if (budget.work.aborted) throw new SetupDeferred()
      pendingIssue = lifecycle.issue(repository, `system:${runId}`, {
        purpose: 'dispatcher',
        expiresAt,
      })
      issued = await setup(pendingIssue)
      pendingIssue = undefined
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
      await setup(resolver!.markSupplied(snapshot))
      const ran = await untilAborted(
        withStoreCaller({ kind: 'dispatcher', invocation, run: runId, stage: 'setup' }, () =>
          dispatch({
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
            // Work stops at the work deadline; the kernel finishes teardown
            // under the budget's cleanup and final signals.
            deadlineAt: workDeadlineAt,
            invocationBudget: budget,
            // A hosted dispatcher cannot run repository-configured local
            // commands: command hooks are a config error here; url hooks are
            // delivered from this dispatcher's environment.
            localCommands: false,
            // A hosted deployment serves these projects: an unset
            // `[orchestrator].enabled` resolves enabled here.
            orchestratorHost: 'hosted',
          }),
        ),
        budget.final,
      )
      if (!ran.settled) {
        failure = 'kernel teardown did not finish before the invocation deadline'
        logError(`${LOG_PREFIX} ${invocation}: ${repository} ${failure} run=${runId}`)
      }
    } catch (error) {
      if (error instanceof SetupDeferred) {
        budgetSkipped = true
        log(
          `${LOG_PREFIX} ${invocation}: ${repository} skipped (invocation budget exhausted during setup)`,
        )
      } else if (error instanceof InvocationBudgetExhaustedError) {
        budgetSkipped = true
        log(
          `${LOG_PREFIX} ${invocation}: ${repository} skipped run=${runId} (invocation budget exhausted before the dispatcher run started)`,
        )
      } else {
        failure = redact(error instanceof Error ? error.message : String(error))
        // Explicit token redaction also covers errors from injected dispatchers.
        if (issued) failure = failure.replaceAll(issued.token, '[redacted]')
        let detail = redact(errorDetail(error))
        if (issued) detail = detail.replaceAll(issued.token, '[redacted]')
        logError(`${LOG_PREFIX} ${invocation}: ${repository} failed run=${runId}: ${detail}`)
      }
    } finally {
      // Bounded even past the hard deadline, so an issued row is still
      // deleted by id rather than left to expire.
      const grace = graceSignal(Math.max(CLEANUP_GRACE_MS, deadlineAt - clock().getTime()))
      const fail = (message: string): void => {
        failure = failure ? `${failure}; ${message}` : message
        logError(`${LOG_PREFIX} ${invocation}: ${repository} ${message}`)
      }
      try {
        // A late issue is deleted below; its token was never supplied. A
        // rejected pending promise created nothing.
        if (pendingIssue !== undefined && issued === undefined) {
          const late = await untilAborted(pendingIssue, grace.signal).catch(() => undefined)
          if (late?.settled) issued = late.value
          else if (late !== undefined)
            fail(
              `dispatcher credential issuance did not settle before the invocation deadline; the row expires at ${expiresAt.toISOString()}`,
            )
        }
        if (pendingOpen !== undefined && lifecycle === undefined) {
          const late = await untilAborted(pendingOpen, grace.signal).catch(() => undefined)
          if (late?.settled) lifecycle = late.value
        }
        try {
          if (issued) {
            const deleted = await untilAborted(
              lifecycle!.deleteDispatcherCredential(repository, issued.credential.id),
              grace.signal,
            )
            if (!deleted.settled)
              fail('dispatcher credential cleanup did not finish before the invocation deadline')
          }
        } catch {
          fail('dispatcher credential cleanup failed')
        } finally {
          try {
            if (lifecycle !== undefined) {
              const closed = await untilAborted(lifecycle.close(), grace.signal)
              if (!closed.settled)
                fail(
                  'dispatcher credential storage close did not finish before the invocation deadline',
                )
            }
          } catch {
            fail('dispatcher credential storage close failed')
          }
        }
      } finally {
        grace.dispose()
      }
    }
    if (!resolutionFailed)
      repositories.push({
        repository,
        outcome: budgetSkipped ? 'skipped' : failure ? 'failed' : 'ticked',
        runId,
        ...(failure ? { error: failure } : {}),
      })
    else if (failure) {
      const outcome = repositories.find((entry) => entry.runId === runId)!
      outcome.error = `${outcome.error}; ${failure}`
    }
    if (!failure && !budgetSkipped)
      log(
        `${LOG_PREFIX} ${invocation}: ${repository} ticked run=${runId} ms=${Date.now() - startedAt}${budget.work.aborted ? ' (stopped at work deadline)' : ''}`,
      )
  }

  async function releaseBootstrapLease(
    leaseStore: HostedDispatcherRepoLeaseStore | undefined,
    repository: string,
    runId: string,
    deadlineAt: number,
  ): Promise<string | undefined> {
    if (leaseStore === undefined) return undefined
    const grace = graceSignal(Math.max(CLEANUP_GRACE_MS, deadlineAt - clock().getTime()))
    try {
      const released = await untilAborted(
        leaseStore.releaseRepoLease(repository, runId),
        grace.signal,
      )
      if (!released.settled) {
        return 'repository lease release did not finish before the invocation deadline'
      }
      return undefined
    } catch {
      return 'repository lease release failed'
    } finally {
      grace.dispose()
    }
  }

  async function tickWithin(
    invocation: string,
    credentials: HostedDispatcherInvocation,
    config: HostedDispatcherConfig,
    budget: ReturnType<typeof createInvocationBudget>,
    scope?: { repository?: string },
  ): Promise<HostedDispatcherTickSummary> {
    const deadlineAt = budget.hardDeadlineAt
    const workDeadlineAt = budget.workDeadlineAt
    if (scope?.repository !== undefined) {
      const repository = normalizeProjectRepository(scope.repository)
      const repositories: HostedDispatcherRepositoryOutcome[] = []
      const checked = await untilAborted(
        openProjects().then((projects) => projects.has(repository)),
        budget.work,
      )
      if (!checked.settled) {
        log(
          `${LOG_PREFIX} ${invocation}: tick deferred (invocation budget exhausted before checking project registration)`,
        )
        return { deadlineAt, workDeadlineAt, repositories: [] }
      }
      if (!checked.value || !dispatcherSelection(config.repositories).includes(repository)) {
        repositories.push({ repository, outcome: 'skipped', reason: 'not-served' })
        log(`${LOG_PREFIX} ${invocation}: ${repository} skipped (not served by this deployment)`)
        logTickComplete(invocation, repositories)
        return { deadlineAt, workDeadlineAt, repositories }
      }
      if (budget.work.aborted || clock().getTime() + MIN_REMAINING_MS > workDeadlineAt) {
        repositories.push({ repository, outcome: 'skipped' })
        log(`${LOG_PREFIX} ${invocation}: ${repository} skipped (invocation budget exhausted)`)
        logTickComplete(invocation, repositories)
        return { deadlineAt, workDeadlineAt, repositories }
      }
      const runId = `hosted-dispatcher-${randomUUID()}`
      let leaseStore: HostedDispatcherRepoLeaseStore | undefined
      let claimAttempted = false
      let claimed: boolean
      const preClaimSkipped = (releaseError?: string) => {
        if (releaseError) logError(`${LOG_PREFIX} ${invocation}: ${repository} ${releaseError}`)
        repositories.push({
          repository,
          outcome: 'skipped',
          runId,
          ...(releaseError ? { error: releaseError } : {}),
        })
        log(
          `${LOG_PREFIX} ${invocation}: ${repository} skipped (invocation budget exhausted before repository lease claim)`,
        )
        logTickComplete(invocation, repositories)
        return { deadlineAt, workDeadlineAt, repositories }
      }
      try {
        if (budget.work.aborted) return preClaimSkipped()
        const opened = await untilAborted(openLeaseStore(), budget.work)
        if (!opened.settled || budget.work.aborted) return preClaimSkipped()
        leaseStore = opened.value

        const ensurePromise = leaseStore.ensureRepo(repository)
        const ensured = await untilAborted(ensurePromise, budget.work)
        if (!ensured.settled || budget.work.aborted) {
          void ensurePromise.catch(() => {})
          return preClaimSkipped()
        }

        claimAttempted = true
        const claimPromise = leaseStore.claimRepoLease(repository, runId, BOOTSTRAP_LEASE_TTL_MS)
        const preClaim = await untilAborted(claimPromise, budget.work)
        if (!preClaim.settled) {
          // Retain ownership of the in-flight claim through bounded grace so
          // any late commit is released by exact holder after it settles.
          const store = leaseStore
          const grace = graceSignal(Math.max(CLEANUP_GRACE_MS, deadlineAt - clock().getTime()))
          let releaseError: string | undefined
          try {
            const late = await untilAborted(claimPromise, grace.signal).catch(() => undefined)
            if (late === undefined || (late.settled && late.value)) {
              try {
                const released = await untilAborted(
                  store.releaseRepoLease(repository, runId),
                  grace.signal,
                )
                if (!released.settled) {
                  releaseError =
                    'repository lease release did not finish before the invocation deadline'
                }
              } catch {
                releaseError = 'repository lease release failed'
              }
            } else if (!late.settled) {
              releaseError = 'repository lease claim did not settle before the invocation deadline'
              void claimPromise.then(
                (won) => {
                  if (won) return store.releaseRepoLease(repository, runId).catch(() => {})
                },
                () => store.releaseRepoLease(repository, runId).catch(() => {}),
              )
            }
          } finally {
            grace.dispose()
          }
          return preClaimSkipped(releaseError)
        }
        claimed = preClaim.value
      } catch (error) {
        const message = error instanceof Error ? error.message : String(error)
        logError(
          `${LOG_PREFIX} ${invocation}: ${repository} repository lease claim failed run=${runId}: ${errorDetail(error)}`,
        )
        const releaseError = claimAttempted
          ? await releaseBootstrapLease(leaseStore, repository, runId, deadlineAt)
          : undefined
        if (releaseError) logError(`${LOG_PREFIX} ${invocation}: ${repository} ${releaseError}`)
        repositories.push({
          repository,
          outcome: 'failed',
          runId,
          error: releaseError ? `${message}; ${releaseError}` : message,
        })
        logTickComplete(invocation, repositories)
        return { deadlineAt, workDeadlineAt, repositories }
      }
      if (!claimed) {
        repositories.push({ repository, outcome: 'skipped', reason: 'lease-held', runId })
        log(
          `${LOG_PREFIX} ${invocation}: ${repository} skipped (repository lease held by a running pass)`,
        )
        logTickComplete(invocation, repositories)
        return { deadlineAt, workDeadlineAt, repositories }
      }
      const heartbeat = startBootstrapHeartbeat(
        leaseStore!,
        repository,
        runId,
        options.timers ?? DEFAULT_BOOTSTRAP_TIMERS,
      )
      try {
        const sandboxAuth = sandboxAuthSource(env, credentials)
        const { exec, kernelGit } = await resolveKernelGit()
        log(
          `${LOG_PREFIX} ${invocation}: tick start mode=repository repository=${repository} budgetSeconds=${config.budgetSeconds} origin=${config.origin} sandboxAuth=${sandboxAuth} kernelGit=${kernelGit}`,
        )
        const placement = await syncRepositoryPlacement(
          invocation,
          repository,
          { hosted: true, origin: config.origin },
          budget,
        )
        if (placement === 'deferred') {
          repositories.push({ repository, outcome: 'skipped', runId })
          log(
            `${LOG_PREFIX} ${invocation}: ${repository} skipped (placement sync deferred by the invocation budget)`,
          )
        } else if (placement === 'failed') {
          repositories.push({
            repository,
            outcome: 'failed',
            runId,
            error: 'placement synchronization failed',
          })
        } else {
          await runRepository(
            invocation,
            credentials,
            config,
            budget,
            exec,
            repository,
            repositories,
            {
              runId,
            },
          )
        }
      } finally {
        heartbeat.stop()
        const releaseError = await releaseBootstrapLease(leaseStore, repository, runId, deadlineAt)
        if (releaseError) {
          logError(`${LOG_PREFIX} ${invocation}: ${repository} ${releaseError}`)
          const outcome = repositories.find((entry) => entry.runId === runId)
          if (outcome) {
            outcome.error = outcome.error ? `${outcome.error}; ${releaseError}` : releaseError
          }
        }
      }
      logTickComplete(invocation, repositories)
      return { deadlineAt, workDeadlineAt, repositories }
    }

    const listed = await untilAborted(
      openProjects().then((projects) => projects.list()),
      budget.work,
    )
    if (!listed.settled) {
      log(
        `${LOG_PREFIX} ${invocation}: tick deferred (invocation budget exhausted before the project list)`,
      )
      return { deadlineAt, workDeadlineAt, repositories: [] }
    }
    const registered = listed.value.map((entry) => entry.repo)
    const selected = dispatcherSelection(config.repositories).filter(registered)
    const sandboxAuth = sandboxAuthSource(env, credentials)
    const { exec, kernelGit } = await resolveKernelGit()
    log(
      `${LOG_PREFIX} ${invocation}: tick start repositories=${selected.length} budgetSeconds=${config.budgetSeconds} origin=${config.origin} sandboxAuth=${sandboxAuth} kernelGit=${kernelGit}`,
    )
    const repositories: HostedDispatcherRepositoryOutcome[] = []
    const placementFailures = new Set<string>()
    const selection = dispatcherSelection(config.repositories)
    // Placement sync spends no work past the work deadline: the remaining
    // repositories keep their placement until the next invocation.
    const placementDeferred = new Set<string>()
    for (const repository of registered) {
      const outcome = await syncRepositoryPlacement(
        invocation,
        repository,
        selection.includes(repository)
          ? { hosted: true, origin: config.origin }
          : { hosted: false },
        budget,
      )
      if (outcome === 'deferred') placementDeferred.add(repository)
      else if (outcome === 'failed') {
        placementFailures.add(repository)
        repositories.push({
          repository,
          outcome: 'failed',
          error: 'placement synchronization failed',
        })
      }
    }
    if (placementDeferred.size > 0) {
      log(
        `${LOG_PREFIX} ${invocation}: placement sync deferred for ${placementDeferred.size} repositories (invocation budget)`,
      )
    }
    for (const repository of selected) {
      if (placementFailures.has(repository)) continue
      if (placementDeferred.has(repository)) {
        repositories.push({ repository, outcome: 'skipped' })
        log(
          `${LOG_PREFIX} ${invocation}: ${repository} skipped (placement sync deferred by the invocation budget)`,
        )
        continue
      }
      if (budget.work.aborted || clock().getTime() + MIN_REMAINING_MS > workDeadlineAt) {
        repositories.push({ repository, outcome: 'skipped' })
        log(`${LOG_PREFIX} ${invocation}: ${repository} skipped (invocation budget exhausted)`)
        continue
      }
      await runRepository(invocation, credentials, config, budget, exec, repository, repositories)
    }
    logTickComplete(invocation, repositories)
    return { deadlineAt, workDeadlineAt, repositories }
  }
  return {
    close,
    get closing() {
      return closing
    },
    async tick(invocation, credentials, scope) {
      if (closing) throw new HostedDispatcherClosingError()
      inFlight += 1
      try {
        return await kernel.tick(invocation, credentials, scope)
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

/** The dispatch endpoint: one authorized GET runs either a cron pass across
 * every selected repository (no query) or a single-repository pass for the
 * webhook fast path (`?repository=<origin>`). Both modes share the same
 * authorization, budget, lease, credential, and teardown rules. `CRON_SECRET`
 * unset/blank disables the endpoint entirely — work never runs without
 * authorization configured. A wrong or missing bearer is rejected without
 * performing any work, compared timing-safe. */
export function createDispatcherEndpoint(options: HostedDispatcherOptions = {}): {
  fetch(
    request: Request,
    platform?: { background?: (work: Promise<unknown>) => void },
  ): Promise<Response>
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
    async fetch(
      request: Request,
      platform?: { background?: (work: Promise<unknown>) => void },
    ): Promise<Response> {
      const invocation = invocationId()
      const startedAt = Date.now()
      // The user agent tells a Vercel Cron invocation (`vercel-cron/1.0`)
      // apart from a webhook trigger (`autobuild-webhook-trigger`) or an
      // operator's curl in the runtime logs; it is not trusted.
      const agent = request.headers.get('user-agent') ?? '-'
      const url = new URL(request.url)
      log(
        `${LOG_PREFIX} ${invocation}: ${request.method} ${url.pathname} agent=${JSON.stringify(agent)}`,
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
      const rawRepo = url.searchParams.get('repository')
      const oidcToken = request.headers.get('x-vercel-oidc-token')?.trim()
      const creds: HostedDispatcherInvocation =
        oidcToken !== undefined && oidcToken !== '' ? { oidcToken } : {}
      if (rawRepo !== null) {
        let repository: string
        try {
          repository = normalizeProjectRepository(rawRepo)
        } catch {
          return reject(
            400,
            'invalid-repository',
            'repository query parameter must name a valid repository',
          )
        }
        if (platform?.background) {
          const work = dispatcher.tick(invocation, creds, { repository }).then(
            (summary) => {
              log(`${LOG_PREFIX} ${invocation}: 202 complete ms=${Date.now() - startedAt}`)
              return summary
            },
            (error) => {
              logError(
                `${LOG_PREFIX} ${invocation}: 202 failed ms=${Date.now() - startedAt}: ${errorDetail(error)}`,
              )
              return undefined
            },
          )
          platform.background(work)
          log(
            `${LOG_PREFIX} ${invocation}: 202 accepted repository=${repository} ms=${Date.now() - startedAt}`,
          )
          return Response.json(
            { ok: true, accepted: true, repository },
            { status: 202, headers: { 'cache-control': 'private, no-store' } },
          )
        }
        try {
          const summary = await dispatcher.tick(invocation, creds, { repository })
          log(`${LOG_PREFIX} ${invocation}: 200 ok ms=${Date.now() - startedAt}`)
          return Response.json(
            { ok: true, repositories: summary.repositories },
            { headers: { 'cache-control': 'private, no-store' } },
          )
        } catch (error) {
          if (error instanceof HostedDispatcherClosingError) return closingResponse()
          logError(
            `${LOG_PREFIX} ${invocation}: 500 configuration invalid ms=${Date.now() - startedAt}: ${errorDetail(error)}`,
          )
          return jsonError(
            500,
            'internal',
            error instanceof Error ? error.message : 'dispatcher configuration is invalid',
          )
        }
      }
      try {
        const summary = await dispatcher.tick(invocation, creds)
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
