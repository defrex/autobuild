import { AgentContextCapture } from '../processes/agent-context'
import { formatAgentContextDiagnostic } from '../store/agent-context'
import {
  assertCreateAssigneeAccepted,
  assertReadyAssigneeAccepted,
  prepareReadyAssigneeForDispatch,
} from '../config/ready-assignee'
import { selectDispatchMode } from './dispatch-mode'
import { createTerminalModeController } from './terminal-restore'
import { inspectLocalAccountEnvironment } from '../accounts/local-owner'
import {
  applyProjectAccountSnapshot,
  missingAccountCredentials,
  MissingAccountCredentialsError,
} from '../accounts/availability'
import { LocalCredentials } from '../accounts/local-credentials'
import { LocalAccountOwner, renewLocalAccounts } from '../accounts/local-owner'
import { accountRedactor, redactAccountStore } from '../store/account-redaction'
import { capturedBuildConfig } from '../processes/verify-cycle-config'
import { ForgeRequestDeferred } from '../ports/forge-request-context'
import { isRecoveryDeferred } from '../ports/workspace/recovery-step'
import { recordRuntimeRollback } from './dispatch-handoff'
import { syncRollbackRetention } from './dispatch-runtime-use'
import { dirname as runtimeDirname } from 'node:path'
import { releaseDispatchPresentation } from './dispatch-presentation-ownership'
import type { DispatchWebArgs } from './dispatch-args'
import { startDispatchWeb, type DispatchWeb } from './dispatch-web'
import type { WebServerStarter } from '../web/server'
import type { WebRuntimePort } from './web-runtime'
import { validateWorkspaceDispatchConfiguration } from './dispatch-readiness'
import { releasePreparedRuntime } from './dispatch-runtime-use'
import { authorizeRemoteHandoffs, recoverDispatchDrain } from '../kernel/dispatch-drain-recovery'
import { distributionRoot } from '../distribution'
import { readDistributionIdentity } from './installation'
import { launchContext } from './dispatch-launch-contract'
import { observeYield, watchForYieldRequest } from './dispatch-yield-observer'
import { DispatchUpgradeController } from './dispatch-upgrade-controller'
import { resolveUpgradeTarget } from './dispatch-upgrade-target'
import { prepareUpgrade } from './dispatch-upgrade-install'
import { readDispatchUpgrade } from '../store/reduced-reads'
import type { Handoff, UpgradeRun } from '../kernel/dispatch-upgrade'
import { formatDispatcherError, runtimeIdentity } from '../runtime-identity'

import { isDeepStrictEqual } from 'node:util'
import { guardForge } from '../kernel/guarded-forge'
import { dispatchCapacity, startClaimDemand, claimDemand } from '../kernel/dispatch-capacity'
import { lazyTicketSource, openTicketSource } from './ticket'
import { ticketLifecycle } from '../ports/tickets/lifecycle'
import {
  branchGuardWarnings,
  inspectForgeReadiness,
  formatForgeReadiness,
  hardReadinessKeys,
} from '../ports/forge/readiness'
import { createReadinessRedactor } from './init-readiness-shared'
import { RepositoryPollCache } from './dashboard/repository-poll'
import {
  DashboardRefresh,
  interactionRead,
  presentationReader,
  type RefreshScheduler,
} from './dashboard/refresh'
import { FOCUS_REPORTING_MODE, installPresentationSuspension } from './terminal-restore'
import type { BuildState } from '../kernel/reducer'
import {
  readBuildFacts,
  readRepositoryFacts,
  readBuildSelector,
  readDispatcherRunFacts,
} from '../store/reduced-reads'
import { shouldPublishTickFromFacts } from '../processes/tick-publication'
import { issueTicketGrant, ticketGrantRequest } from '../ports/tickets/grants'
import { RemoteBuildStore } from '../store/remote/client'
import { delegateCredential } from '../store/remote/credentials'
import { isRemoteStoreRef } from './repo-state'
import { localWakeCheckMs, sleepUntilWake } from './dispatch-wake'
import { HookSupervisor, type HookInvoke } from '../processes/hooks'
import { hookInvoker } from '../processes/hook-webhook'
import { watchSelection } from './watch'
import { projectToken } from './project-credentials'
import { readLaunchFence, summaryHandoffPending } from './pr-summary-publication'
import { readDispatcherLiveness, StandbyIdentityResolver } from './dispatcher-liveness'
import { formatDispatcherIdentity } from '../kernel/dispatcher-liveness'
/**
 * `ab dispatch` — the operator's entry into the outer loop (SPEC §3.3, §12).
 * Runs OUTSIDE build sessions like init/upgrade/ticket (§16.3): it takes a
 * repo, not a build, loads its autobuild.toml, wires the real ports, and runs
 * the dispatcher's `tick()` — janitor → startup resume → lease sweep →
 * dispatch — either once (`--once`) or on a watch loop until interrupted.
 * Startup resume runs once per invocation and attempts every current build;
 * later watch ticks preserve deliberate policy parks.
 *
 * It is the SAME `ab` binary agents use (§8): install is `ab` + `ab init`, and
 * everyone — agents and operators — attaches to this one surface. The heavy
 * adapters are constructed here behind an injectable `wire` seam, exactly as
 * `ab ticket create` constructs its TicketSource via a factory, so the whole
 * loop is testable over fakes.
 *
 * Concurrency is config, not code (§16.1): top-level `capacity` caps the
 * concurrent builds for this repo. `launchRunner` starts each build-runner
 * IN-PROCESS but does not block the dispatcher on it (fire-and-forget,
 * tracked) — so with capacity N up to N builds run at once, while the
 * dispatcher's own active-count gate (§12) keeps it from over-launching. A
 * runner drives its build to a park point (§11) and returns; the watch loop's
 * next tick advances the post-PR epilogue (§15.7).
 */
import { hostname } from 'node:os'
import { mkdir } from 'node:fs/promises'
import { createHash } from 'node:crypto'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'
import semver from 'semver'
import { ConfigError, loadConfig, parseConfig } from '../config/load'
import {
  localConfigPath,
  parseLayeredConfig,
  readLocalConfig,
  type LocalOverrideRecord,
} from '../config/local'
import {
  composeBuildConfig,
  DISPATCHER_CONFIG_ARTIFACT,
  LiveConfig,
  type ConfigSnapshot,
} from '../config/live'
import {
  isActionablePipelineFailure,
  resolvePipelineSource,
  type PipelineSourceFailure,
  type PipelineSourceMeta,
} from '../config/pipeline-source'
import {
  effectiveRuntimeReferences,
  selectedExecutionAccounts,
  roleKeyWarnings,
  SLUG_ROLE,
} from '../config/roles'
import { orchestratorEnabled, type Config, type OrchestratorHost } from '../config/schema'
import { loadPlugins, pluginResolutionKind } from '../plugins/load'
import type { PluginRegistry } from '../plugins/registry'
import { materializePluginRuntimes } from '../plugins/runtimes'
import { DISPATCHER, KERNEL, humanActor } from '../events/envelope'
import type { RepositoryEventWrite } from '../events/repository'
import { randomIds, randomUuids, type IdSource, type UuidSource } from '../ids'
import type { reduceDispatchSettings } from '../kernel/dispatch-settings'
import {
  DEFAULT_MAX_HARVEST_RECOVERY_ATTEMPTS,
  actionableHarvestRun,
  decideHarvestControl,
} from '../kernel/harvest'
import { dashboardBuildControl } from './dashboard/actions'
import {
  buildDashboardFromProjected,
  projectHarvest,
  type DashboardBuild,
  type DashboardModel,
  type DashboardSelection,
  type DashboardView,
} from './dashboard/model'
import { DashboardBuildPollCache, hasActiveBuilds } from './dashboard/poll'
import { repositoryQueueDepth } from './dashboard/header'
import {
  dashboardContentWidth,
  detailScrollLimit,
  moveDetailScroll,
  moveTranscriptScroll,
  renderDashboard,
  revealDetailFocus,
  type DashboardRendererResolver,
} from './dashboard/render'
import { parseTranscript } from './dashboard/transcript'
import { applySessionFeedUpdate, SessionStreamFeed } from './dashboard/session-feed'
import { moveSessionScroll, sessionScrollLimit } from './dashboard/render'
import { deleteBefore, insertText, moveCursor, type ComposerMotion } from './dashboard/composer'
import { dashboardSelections, moveSelection, reconcileSelection } from './dashboard/selection'
import { LiveRegion, paintableRows } from './dashboard/live'
import { createKeyboardProtocol, type KeyboardProtocol } from './keyboard'
import { recordInfrastructureFailure as appendInfrastructureFailure } from '../processes/infrastructure-failure-budget'
import { sessionPublicationSettler } from './publication-settlement'
import { meterDispatchHandles, meterExec, meterWorkspaces } from '../processes/janitor-meter'
import { formatJanitorPass } from '../processes/janitor-visits'
import type { JanitorPassRecord } from '../events/repository'
import type { TerminalInput, TerminalInputEvent, TerminalOut } from './terminal'
import { createForge, resolveForgeRegistration } from '../ports/forge/create'
import {
  GitHubApiError,
  githubTokenFromEnv,
  type GitHubRequest,
} from '../ports/forge/github-transport'
import { GitHubForge, refusedArchiveFallback } from '../ports/forge/github'
import type { RuntimeRegistry } from '../ports/runner/runtime'
import { createTicketSource } from '../ports/tickets/create'
import { dispatcherTicketSource } from './dispatch-tickets'
import { isTransientRemoteFailure, withRemoteRetryDeadline } from '../store/remote/retry'
import {
  currentStoreCaller,
  type StoreCaller,
  withCallerStage,
  withDispatcherRun,
  withStoreCaller,
} from '../store/caller-attribution'
import type {
  Forge,
  TicketSource,
  WorkspaceHandle,
  WorkspaceProvider,
  WorkspaceReapOutcome,
} from '../ports/types'
import { createWorkspaceRuntime, type WorkspaceRuntime } from '../ports/workspace/create'
import { GitWorktreeProvider, worktreeIsolationNotice } from '../ports/workspace/git-worktree'
import { LocalBuildExecution } from '../ports/workspace/local-build-execution'
import {
  BUILD_EXECUTION_LEASE_TTL_MS,
  type BuildExecution,
  type BuildExecutionHandle,
} from '../ports/workspace/build-execution'
import type { Exec } from '../ports/workspace/git-worktree'
import {
  BUILD_EFFECTIVE_CONFIG_ARTIFACT,
  BUILD_RUNNER_DIAGNOSTIC_ARTIFACT,
  effectiveBuildConfigContent,
  parseBuildConfigMetadata,
  parseDiagnostic,
  parseEffectiveBuildConfig,
} from '../processes/build-execution-state'
import { HarvestRunner, type HarvestRunnerResult } from '../processes/harvest-runner'
import {
  evaluateHarvestPressureFromStore,
  evaluateHarvestPressureFromDigests,
} from '../processes/harvest'
import { classifyHarvestOutcome } from '../processes/harvest-execution-state'
import type { HarvestExecution } from '../ports/workspace/harvest-execution'
import {
  controlHarvestRun as applyHarvestRunControl,
  toggleHarvestGate as applyHarvestGateToggle,
  toggleRepositorySetting,
} from '../operator/control'
import {
  defaultTriageState,
  Dispatcher,
  emptyTickReport,
  type LaunchRunnerResult,
  type TickReport,
} from '../processes/dispatcher'
import {
  boundPlaceRecords,
  formatPassPlaces,
  formatPlaceDeadlineStop,
  type PassPlaceRecord,
} from '../processes/pass-stages'
import { RepoViewStore } from '../processes/repo-view'
import { endTerminalBuildSessions } from '../processes/execution-settlement'
import {
  BuildControlError,
  buildControlUser,
  controlBuild,
  type BuildControlResult,
} from './build-control'
import { bulkControlReport, bulkControlRepository, type BulkDirection } from './bulk-control'
import {
  normalizeGitRemoteUrl,
  resolveRepoState,
  resolveRepoStatePaths,
  type RepoStatePaths,
} from './repo-state'
import { budgetedProductionStore, openStoreForRepoState } from './store-opening'
import {
  budgetedFetch,
  DEFAULT_TIMERS,
  InvocationBudgetExhaustedError,
  InvocationDeadlineError,
  LaunchCutByDeadline,
  invocationSignal,
  untilAborted,
  withInvocationSignal,
  type InvocationBudget,
  type TimerScheduler,
} from '../processes/invocation-budget'
import { DispatchFrontend } from './dispatch-frontend'
import {
  systemClock,
  type BuildStore,
  type Clock,
  type RepoTickCompletion,
  type RepoTickFinish,
} from '../store/types'
import { availableRelease } from './self-update'
import { TriageCountSampler, triageReader } from './triage-count-sampler'
import {
  fenceEffects,
  fenceExec,
  fenceForge,
  isRepositoryAuthorityLapse,
  RepositoryAuthorityLapsed,
  resolveLapsedRepoLease,
} from './repo-lease'
import {
  startUpgradeNotice,
  type AvailableReleaseProbe,
  type UpgradeNoticeScheduler,
} from './upgrade-notice'

/** Watch-loop default cadence between ticks (§3.3 re-run safety makes this a
 * pure knob — a shorter interval only polls the forge more often). */
const DEFAULT_INTERVAL_MS = 10_000
/** Repository supervisor lease (§12 serialization) timing, as stored by the
 * claim that set it: `[policy].dispatchLeaseTimeoutSeconds` and
 * `dispatchLeaseRenewalSeconds`. */
interface RepoLeaseTiming {
  ttlMs: number
  renewalMs: number
}
/** Repository artifact containing the schema-validated composed Config used by
 * one dispatch run. It is the frontend's only config source. Defined in
 * `store/retention.ts` beside the other kind constants and re-exported here
 * (the long-standing import path). */
export { DISPATCHER_EFFECTIVE_CONFIG_ARTIFACT } from '../store/retention'
// Local uses within this module.
import { DISPATCHER_EFFECTIVE_CONFIG_ARTIFACT as _effectiveConfigKind } from '../store/retention'

/** The pre-build naming prompt. Its output is only a proposal: dispatcher.ts
 * owns strict validation, timeout/failure fallback, and store-wide uniqueness. */
export function slugNamingPrompt(spec: string): string {
  return [
    'Choose a short identifier for this software build.',
    'Return exactly one lowercase ASCII kebab-case identifier containing one to three meaningful words.',
    'Choose distinguishing subject/action words from the substance of the entire spec, not generic title lead-ins such as add, update, or please.',
    'Return no quotes, Markdown, explanation, or numeric collision suffix; collision handling is done separately.',
    '',
    '<build-spec>',
    spec,
    '</build-spec>',
  ].join('\n')
}

/** Configuration-level warnings recorded durably as `roleWarnings` on run
 * start and config reload: role-key diagnostics plus forge capability gaps
 * such as missing cross-store branch protection (AUT-1106). */
function startupWarnings(config: Config, forge: Forge): string[] {
  return [...roleKeyWarnings(config), ...branchGuardWarnings(forge)]
}

function definedEnv(env: Record<string, string | undefined>): Record<string, string> {
  const defined: Record<string, string> = {}
  for (const [key, value] of Object.entries(env)) {
    if (
      value !== undefined &&
      !['AB_TOKEN', 'AB_TICKET_TOKEN', 'AB_TICKET_URL', 'AB_PROJECT_SECRETS_KEY'].includes(key)
    )
      defined[key] = value
  }
  return defined
}

/** Dashboard repaint (not re-read) cadence in watch mode. A running step's
 * elapsed must advance ~1×/s even if the store poll is raised for a slow remote
 * store, so paint is decoupled from the store read and driven from this cheaper
 * timer. A knob: the identical-frame check in `live.ts` collapses a repaint to
 * zero writes until a displayed second actually changes, so a sub-second cadence
 * costs nothing. `--once` runs no tick timer — it renders one snapshot per
 * state (AC 8). */
const DASHBOARD_TICK_MS = 250

type DashboardAction =
  | 'up'
  | 'down'
  | 'left'
  | 'right'
  | 'enter'
  | 'hold'
  | 'auto-merge'
  | 'intake'
  | 'pause'
  | 'resume'
  | 'bulk-pause'
  | 'bulk-resume'
  | 'discard'
  | 'abort-confirm'
  | 'harvest-gate'
  | { kind: 'harvest-run'; run: string | undefined }

interface ResumePrompt {
  slug: string
  /** Snapshot at prompt-open time. Submission revalidates each id. */
  escalationIds: string[]
  value: string
  /** Caret as a UTF-16 grapheme-boundary offset into `value`. */
  cursor: number
}

/** The real adapters the loop drives — resolved by `wire` (default: the
 * production ports; tests inject fakes). */
export interface DispatchWiring {
  inspectAccounts?: () => Record<string, string | undefined>
  renewAccounts?: (authority?: { repo: string; run: string }) => Promise<void>
  releaseAccounts?: () => Promise<void>

  credentialIssuer?: typeof delegateCredential
  /** Bounded invocation only: the cancelling host fetch and ambient signal
   * reader `defaultWire` gives the primary adapters. The loop applies them to
   * the requests it makes itself (credential delegation, ticket grants) and
   * to the secondary store and ticket adapters it builds for a harvest.
   * Absent ⇒ global `fetch`, unchanged. */
  budgetSeams?: {
    fetchFn: typeof fetch
    invocationSignal: () => AbortSignal | undefined
  }
  store: BuildStore
  tickets: TicketSource
  /** The ticket source's deferred preparation (a hosted source's policy
   * synchronization and targeting negotiation), run at the first tick
   * boundary until it succeeds. Absent, the source needs none. */
  prepareTickets?: () => Promise<void>
  forge: Forge
  workspaces: WorkspaceProvider
  /** Provider and executor pairs for workspaces recorded before a
   * `[workspace].provider` switch. A build is reaped, released, and executed
   * only through the runtime named on its provisioned fact. */
  retiredWorkspaces?: readonly WorkspaceRuntime[]
  /** Workspace-adjacent build executor. Production always supplies the local
   * subprocess implementation; tests may inject an in-process double. */
  buildExecution: BuildExecution
  /** Runtime registry (§9): name → adapter + compatibility data. The resolver
   * applies `[roles]`, whose `default` entry is required. */
  runtimes: RuntimeRegistry
  /** The store reference sessions resolve as `AB_STORE` (D8) — MUST name the
   * same store as `store`, so an agent's `ab` commands write where the
   * dispatcher reads. */
  storeRef: string
  /** Private parent authority for remote exchange; never passed to execution. */
  token?: string
  ids: IdSource
  uuids: UuidSource
  clock: Clock
  /** Validated startup catalog used by selected plugin adapters. Runtime
   * factories are materialized into `runtimes` before role resolution. */
  plugins?: PluginRegistry
  /** Keeps workspace-owned runtime preflights aligned with accepted hot role reloads. */
  updateRuntimeReferences?: (config: Config) => void
  /** Wiring-time startup notices (a workspace destination that cannot take
   * new builds), shown with the configuration-level startup warnings. */
  startupNotices?: readonly string[]
}

export type DispatchNonStoreWiring = Omit<DispatchWiring, 'store' | 'storeRef' | 'token'>

export type { TimerScheduler } from '../processes/invocation-budget'
export type { StoreCaller } from '../store/caller-attribution'
export { currentStoreCaller, withDispatcherRun, withStoreCaller } from '../store/caller-attribution'
export {
  createInvocationBudget,
  teardownReserveMs,
  untilAborted,
  withInvocationSignal,
  invocationSignal,
  budgetedFetch,
  InvocationDeadlineError,
  InvocationBudgetExhaustedError,
  LaunchCutByDeadline,
  isLaunchCutByDeadline,
  type CutLaunch,
  type InvocationBudget,
} from '../processes/invocation-budget'

export interface DispatchOpts {
  takeover?: boolean
  viewer?: boolean
  dispatchedBy?: string
  /** Repo the dispatcher serves (§12: one dispatcher per repo) — the cwd, or
   * in origin mode a private scratch root. Filesystem consumers only.
   * Callers without a checkout may pass a non-filesystem identity token
   * instead (e.g. hosted-dispatcher's `'<hosted-dispatcher>'`): it is a
   * caller-facing label, not a path, and origin-mode state resolution
   * replaces it with the per-origin scratch root before any filesystem
   * consumer — plugin loading, worktrees, exec cwd — runs (AUT-604). The
   * token therefore never participates in cwd-relative disk resolution. */
  targetRepo: string
  /** Checkout-less origin mode (AUT-302): serve the repository at this origin
   * with no local checkout. CLI `--repository <origin>`, env `AB_REPOSITORY`.
   * Requires an HTTPS AB_STORE + AB_TOKEN, GitHub credentials, and the
   * builtin github forge (from the fetched config). */
  repository?: string
  /** Resolved repository identity — the normalized origin, or the checkout
   * path when the checkout has no origin. Derived from repo state by
   * `abDispatch`; an explicitly supplied value WINS, letting an embedding
   * that already resolved the identity (and keyed its store by it) pin the
   * dispatcher to the same key. Every Store-keyed key and record write uses
   * it. */
  repo?: string
  /** Test seam for origin mode: the GitHub transport the startup config
   * fetch (and the default forge) use instead of real fetch. */
  originConfigTransport?: GitHubRequest
  /** Process environment: adapter secrets (LINEAR_API_KEY) and AB_TOKEN. */
  env: Record<string, string | undefined>
  exec: Exec
  stdout: (line: string) => void
  stderr: (line: string) => void
  /** Single pass then drain in-flight runners and exit; default is a loop. */
  once?: boolean
  /** Test seam: the dashboard's presentation refresh timers. Unset keeps the
   * real scheduler; kernel timers never use it. */
  refreshScheduler?: RefreshScheduler
  /** Watch-loop cadence in ms (§3.3); default DEFAULT_INTERVAL_MS. */
  intervalMs?: number
  /** Explicit durable repository intake override. Omission reuses stored state,
   * falling back to true only when the repository has no setting fact. */
  intake?: boolean
  /** Explicit durable repository claim-time auto-merge override. Omission
   * reuses stored state, falling back to false on a fresh repository. */
  defaultAutoMerge?: boolean
  /** Explicit `--store` override; otherwise AB_STORE, then repo-local state. */
  storeRef?: string
  /** Watch-loop stop signal — the binary aborts it on SIGINT (§15.6-C: an
   * interrupted runner's lease expires and a future dispatch re-attaches). */
  signal?: AbortSignal
  /** Injectable for tests — defaults to the production adapters. */
  wire?: (
    config: Config,
    opts: DispatchOpts,
    state: RepoStatePaths,
    plugins: PluginRegistry,
  ) => Promise<DispatchWiring> | DispatchWiring
  /** Integration seam that substitutes only non-store ports. Store identity,
   * reference, and token always come from production environment selection. */
  nonStoreWire?: (
    config: Config,
    opts: DispatchOpts,
    state: RepoStatePaths,
    plugins: PluginRegistry,
  ) => Promise<DispatchNonStoreWiring> | DispatchNonStoreWiring
  /** Injectable sleep (watch loop); default a real timer. Tests use `once`. */
  sleep?: (ms: number) => Promise<void>
  /** Local-store wake check step (ms). Production uses 1000; when `sleep` is
   * injected, wake checks run only if this is set. Ignored for remote stores. */
  wakeCheckMs?: number
  /** Force line-oriented output with no terminal control sequences (`--plain`),
   * whatever the terminal says. */
  plain?: boolean
  /**
   * The interactive output seam. ABSENT ⇒ non-interactive ⇒ plain — which is
   * exactly today's behavior, so the dashboard can never be the reason a
   * scripted or piped `ab dispatch` starts emitting escapes. The shared binary
   * wiring constructs the real one over `process.stdout`.
   */
  terminal?: TerminalOut
  /** Injectable normalized keyboard/text source; the binary wraps stdin. */
  input?: TerminalInput
  /** Optional repo-dev presentation seam. The resolver is called for every
   * paint; production omits it and remains bound to `renderDashboard`. */
  resolveDashboardRenderer?: DashboardRendererResolver
  /** Private child-kernel correlation. Presence suppresses terminal ownership
   * and enables durable dispatcher status publication. */
  kernelRunId?: string
  /** Private: this dispatcher feeds an interactive Store-only frontend, so it
   * samples the display-only triage count for its published status. Only
   * `bin/ab-dispatch-kernel.ts` sets it; hosted kernels never sample. */
  frontendStatus?: boolean
  /** Durable journaling identity of this dispatcher invocation. Every
   * dispatcher-initiated journal write and the repository lease carry this id,
   * so "who holds this repository?" and "who is writing this journal?" are the
   * same string. Kernel children pass their kernelRunId; plain invocations
   * leave it unset — abDispatch synthesizes `<host>-dispatch-<id>` once per
   * invocation and the loop falls back to the same shape if unset. This is
   * purely a journaling identity: behavioral kernelRunId gates (interactive
   * frontend routing, terminal-ownership suppression) keep reading
   * kernelRunId. */
  runId?: string
  /** Private child mode: preserve kernel behavior while routing no legacy
   * line output into the terminal-owning parent. */
  silent?: boolean
  /** Invocation WORK bound (epoch ms, measured against `wiring.clock`). `--once`
   * only: an already-passed deadline skips the tick and the drain entirely
   * (teardown still runs), and a deadline reached mid-drain stops awaiting
   * `local-parent` executions, which teardown then stops and reaps — so one
   * invocation always returns and unfinished work resumes next invocation.
   * Watch mode is unaffected; absent ⇒ unbounded (today's exact behavior). */
  deadlineAt?: number
  /** Bounded `--once` invocation (hosted cron): an enforced wall-time budget
   * with teardown headroom. The caller creates it with its own clock and
   * timers and owns its disposal. Startup and the work pass run under its
   * `work` signal, so every builtin adapter request is cancelled at the work
   * deadline; teardown runs under `cleanup` and `final`, and a budget stop
   * records a normal `dispatcher.run-stopped`. Requires `once: true`.
   * `deadlineAt` defaults to `invocationBudget.workDeadlineAt`; a different
   * explicit `deadlineAt` is a wiring error. */
  invocationBudget?: InvocationBudget
  /** Timer seam for the `deadlineAt` drain race. Absent ⇒ `DEFAULT_TIMERS`
   * (real, unref'd timers); tests inject a manual scheduler to drive both
   * race outcomes deterministically and to assert no expiry handle outlives
   * the invocation. */
  timers?: TimerScheduler
  /** Interactive-watch-only release courtesy seams. The supervised kernel
   * publishes results durably; direct plain/noninteractive and one-pass
   * dispatch never consult them. */
  availableReleaseProbe?: AvailableReleaseProbe
  upgradeNoticeScheduler?: UpgradeNoticeScheduler
  /** False when this dispatcher cannot run repository-configured local
   * commands (the hosted dispatcher): a configured command hook is then a
   * config error at startup and on reload, never silently ignored. URL hooks
   * are delivered either way. */
  localCommands?: false
  /** Where `[orchestrator].enabled` is resolved (`orchestratorEnabled`): an
   * unset value is enabled for `hosted` and disabled for `local`. Default
   * `local`; the hosted dispatcher passes `hosted`. */
  orchestratorHost?: OrchestratorHost
  /** Test seam for configured hook delivery; defaults to running the hook's
   * command or POSTing to its URL (`processes/hook-webhook.ts`). */
  invokeHook?: HookInvoke
  /** `--web`: serve the read-only web UI from this process. It binds before
   * the repository lease and serves `ab web`'s overview over the store once
   * it is open, reading nothing while no browser is connected. `start`
   * (the socket bind), `scheduler`, `clock` and `runtime` (the runtime record)
   * are test seams. */
  web?: DispatchWebArgs & {
    start?: WebServerStarter
    runtime?: WebRuntimePort
    scheduler?: RefreshScheduler
    clock?: () => Date
  }
  /** Private: closes this generation's web server. `abDispatch` sets it; the
   * loop awaits it before `dispatcher.terminal-released`, so a successor can
   * bind the same port. */
  releaseWeb?: () => Promise<void>
}

/** Reject hooks this dispatcher cannot deliver: command hooks where local
 * commands cannot run, and URL hooks whose signing-secret variable is unset
 * or blank in the dispatcher environment. Errors name the variable, never
 * its value. */
export function assertHooksDeliverable(
  config: Config,
  opts: Pick<DispatchOpts, 'localCommands' | 'env'>,
): void {
  for (const [name, hook] of Object.entries(config.hooks ?? {})) {
    if (hook.command !== undefined && opts.localCommands === false)
      throw new ConfigError(
        `autobuild.toml: [hooks.${name}] is a command hook, which needs a dispatcher that can run local commands; the hosted dispatcher cannot — use a url hook, remove it, or dispatch locally`,
      )
    if (hook.url !== undefined && hook.secretEnv !== undefined) {
      const value = opts.env[hook.secretEnv]
      if (value === undefined || value.trim() === '')
        throw new ConfigError(
          `autobuild.toml: [hooks.${name}].secretEnv names ${hook.secretEnv}, which is unset or empty in the dispatcher environment`,
        )
    }
  }
}

/** setTimeout that also resolves the moment ANY stop signal aborts, so OS
 * SIGINT and raw-mode Ctrl-C share the same watch-loop boundary. */
function interruptibleSleep(
  ms: number,
  signals: readonly (AbortSignal | undefined)[],
): Promise<void> {
  return new Promise<void>((resolveSleep) => {
    const live = signals.filter((signal): signal is AbortSignal => signal !== undefined)
    if (live.some((signal) => signal.aborted)) return resolveSleep()
    let settled = false
    const finish = (): void => {
      if (settled) return
      settled = true
      clearTimeout(timer)
      for (const signal of live) signal.removeEventListener('abort', finish)
      resolveSleep()
    }
    const timer = setTimeout(finish, ms)
    for (const signal of live) signal.addEventListener('abort', finish, { once: true })
  })
}

/** Production wiring: the local (or remote) store, configured adapters,
 * git worktrees, and shipped runtimes. Forge construction deliberately happens
 * before store opening so a plugin factory failure cannot precede a claim. */
async function defaultWire(
  config: Config,
  opts: DispatchOpts,
  state: RepoStatePaths,
  plugins: PluginRegistry,
): Promise<DispatchWiring> {
  // Origin mode: no checkout exists, so the provider's host git seams are
  // replaced by the injected origin and the forge's remote reads.
  const originMode = opts.repository !== undefined
  // Bounded invocation (hosted cron): every builtin adapter request, and the
  // plugin factory context's fetch, is cancelled at the current phase's
  // deadline. Unbounded dispatch passes nothing and keeps global fetch.
  const budgetSeams =
    opts.invocationBudget !== undefined ? { fetchFn: budgetedFetch(), invocationSignal } : undefined
  await validateWorkspaceDispatchConfiguration(config, opts, plugins)
  // The builtin GitHub forge resolves its credential lazily on its first
  // request (GITHUB_TOKEN, GH_TOKEN, then the gh CLI login) and names the
  // miss reason on any request that had to go out anonymously; nothing is
  // probed here, so a dispatcher that never publishes spawns nothing.
  const forge = await createForge({
    name: config.forge,
    registry: plugins,
    env: opts.env,
    repoRoot: state.checkout,
    ...(opts.repository !== undefined ? { repository: opts.repository } : {}),
    // Origin mode runs kernel Git through the caller's exec seam (the hosted
    // dispatcher routes it to its shipped Git), as `fetchOriginModeConfig`
    // already does; a checkout dispatcher keeps finding Git on its PATH.
    ...(originMode ? { exec: opts.exec } : {}),
    ...budgetSeams,
  })
  // Checkout-less provider seams: the sandbox provider derives its origin and
  // remote branch heads from these instead of host `git` — every host-exec
  // call site in the provider is bypassed in origin mode.
  const providerSeams = originMode
    ? {
        origin: async (): Promise<string> => opts.repository!,
        remoteBranchHead: async (branch: string): Promise<string | undefined> => {
          const remoteBranchSha = forge.remoteBranchSha
          if (remoteBranchSha === undefined) return undefined
          // The provider pushes through the guest, bypassing the forge's read
          // invalidation, so each head read takes a fresh scope: a post-push
          // readback must never replay the tick's pre-push answer.
          const read = () => remoteBranchSha.call(forge, branch)
          try {
            return await (forge.withReadScope ? forge.withReadScope(read) : read())
          } catch (error) {
            if (error instanceof GitHubApiError && error.status === 404) return undefined
            throw error
          }
        },
      }
    : {}
  // A guest whose archive push is refused falls back to the forge's REST
  // creation on the host, in checkout and origin mode alike.
  const refusedArchive = refusedArchiveFallback(forge)
  const opened = openStoreForRepoState(state, {
    env: opts.env,
    ...(budgetSeams !== undefined
      ? { openStore: budgetedProductionStore(budgetSeams.fetchFn) }
      : {}),
  })

  const { tickets, prepare: prepareTickets } = await dispatcherTicketSource(
    config.tickets,
    opts,
    state,
    opened.localStateRoot,
    plugins,
    budgetSeams ?? {},
  )
  // Once, before the loop: whatever a readyAssignee or createAssignee value
  // needs is resolved here so neither a tick nor a reload ever spends a
  // request on it.
  await prepareReadyAssigneeForDispatch(tickets, config.tickets, (line) => {
    if (opts.silent !== true) opts.stderr(`warning: ${line}`)
  })
  const { createProductionRuntimes } = await import('../ports/runner/production')
  const { runtimes } = createProductionRuntimes()
  if (opts.env.AB_PROJECT_SECRETS_FAILED === '1')
    for (const name of JSON.parse(opts.env.AB_PROJECT_SECRETS_UNAVAILABLE ?? '[]') as string[])
      delete opts.env[name]
  let allAccounts = config.accounts
  let accounts = selectedExecutionAccounts(config)
  // Origin execution accepts only the project snapshot, including an empty one.
  if (originMode) {
    const snapshot = JSON.parse(opts.env.AB_PROJECT_ACCOUNT_ENV ?? '{}') as Record<string, string>
    applyProjectAccountSnapshot(allAccounts, opts.env, snapshot)
  }
  const credentials = new LocalCredentials(join(state.checkout, '.autobuild'))
  const owner = new LocalAccountOwner(credentials)
  const claimed = new Set<string>()
  let renewal: Promise<void> | undefined
  let accountTimer: ReturnType<typeof setInterval> | undefined
  const renewAccounts = async (authority?: { repo: string; run: string }) => {
    if (opts.repository || !Object.values(accounts).some((a) => a.kind === 'chatgpt-subscription'))
      return
    if (authority && !accountTimer) {
      accountTimer = setInterval(() => {
        void (async () => {
          const held = await opened.store.getRepo(authority.repo)
          if (
            held?.lease?.holder !== authority.run ||
            Date.parse(held.lease.expiresAt) <= Date.now()
          ) {
            await releaseAccounts()
            return
          }
          await renewAccounts(authority)
        })().catch(() => {})
      }, 15000)
      accountTimer.unref()
    }
    if (renewal) return renewal
    renewal = renewLocalAccounts(owner, accounts, opts.env, claimed).finally(() => {
      renewal = undefined
    })
    return renewal
  }
  const releaseAccounts = async () => {
    if (accountTimer) clearInterval(accountTimer)
    accountTimer = undefined
    await renewal
    for (const name of claimed) owner.release(name)
    claimed.clear()
  }
  opened.store = redactAccountStore(
    opened.store,
    accountRedactor(() => allAccounts, opts.env),
  )
  let runtimeReferences = effectiveRuntimeReferences(config, { includeUnusedAccounts: false })
  // The builtin provider places build worktrees outside the checkout's
  // package ancestry: the state tree's own worktrees/ when that resolves
  // outside the checkout, else the per-checkout isolated root. Plugin
  // factories receive only their explicit config plus repository/environment
  // context.
  const workspaceRuntime = await createWorkspaceRuntime(config.workspace, {
    registry: plugins,
    worktreeRoot: opened.worktreeRoot,
    isolatedWorktreeRoot: opened.isolatedWorktreeRoot,
    // Plugin factories always get the filesystem checkout (the physical path
    // or the origin-mode scratch root) — never the store identity.
    repoRoot: state.checkout,
    env: opts.env,
    storeRef: opened.storeRef,
    runtimeReferences: () => runtimeReferences,
    accounts: () => allAccounts,
    executionAccounts: () => accounts,
    sandboxSetupCommand: config.commands.setup,
    sandboxRoot: resolve(join(opened.localStateRoot, 'orchestrator-sandboxes')),
    sandboxEnvironmentVariables: config.orchestrator.sandbox.environmentVariables,
    sandboxIdleMinutes: config.orchestrator.sandbox.idleMinutes,
    orchestratorSandboxEnabled: orchestratorEnabled(config, opts.orchestratorHost ?? 'local'),
    ...providerSeams,
    ...(refusedArchive !== undefined ? { refusedArchive } : {}),
    ...(opened.token !== undefined ? { storeToken: opened.token } : {}),
    ...budgetSeams,
    ...(opts.deadlineAt !== undefined ? { invocationDeadlineAt: opts.deadlineAt } : {}),
  })

  // Builds provisioned before this repository switched providers still hold
  // local worktrees; the builtin can release them when they finish.
  const retiredWorkspaces: WorkspaceRuntime[] =
    config.workspace.provider === 'git-worktree'
      ? []
      : [
          {
            provider: new GitWorktreeProvider({
              root: resolve(opened.worktreeRoot),
              isolatedRoot: opened.isolatedWorktreeRoot,
            }),
            execution: new LocalBuildExecution({ env: opts.env }),
          },
        ]

  // Once per process start, a few lstat calls and no store reads: a host with
  // no isolated destination is told why at startup. Never a gate — fresh
  // provisioning fails per build, and recorded or legacy worktrees continue.
  const isolationNotice =
    !originMode &&
    config.workspace.provider === 'git-worktree' &&
    workspaceRuntime.provider instanceof GitWorktreeProvider
      ? await worktreeIsolationNotice(workspaceRuntime.provider, state.checkout)
      : undefined

  return {
    store: opened.store,
    renewAccounts,
    inspectAccounts: () =>
      inspectLocalAccountEnvironment(credentials, accounts, opts.env, undefined, true),
    releaseAccounts,
    tickets,
    ...(prepareTickets !== undefined ? { prepareTickets } : {}),
    forge,
    workspaces: workspaceRuntime.provider,
    retiredWorkspaces,
    buildExecution: workspaceRuntime.execution,
    ...(isolationNotice !== undefined ? { startupNotices: [isolationNotice] } : {}),
    // Shipped registrations are shared with other non-phase judgment paths.
    // Model ids stay in config; production.ts owns adapter compatibility data.
    runtimes,
    storeRef: opened.storeRef,
    ...(opened.token !== undefined ? { token: opened.token } : {}),
    ids: randomIds(),
    uuids: randomUuids(),
    clock: systemClock,
    plugins,
    ...(budgetSeams !== undefined ? { budgetSeams } : {}),
    updateRuntimeReferences: (effectiveConfig) => {
      allAccounts = effectiveConfig.accounts
      accounts = selectedExecutionAccounts(effectiveConfig)
      if (originMode) {
        const snapshot = JSON.parse(opts.env.AB_PROJECT_ACCOUNT_ENV ?? '{}') as Record<
          string,
          string
        >
        applyProjectAccountSnapshot(allAccounts, opts.env, snapshot)
      }
      runtimeReferences = effectiveRuntimeReferences(effectiveConfig, {
        includeUnusedAccounts: false,
      })
    },
  }
}

interface ActiveBuildExecution {
  reservation: symbol
  instance: string
  handle?: BuildExecutionHandle
  settled?: Promise<void>
  stopping: boolean
  /** Set at teardown of an environment-supervised execution: the guest keeps
   * running, so the completion chain must append no `execution.ended`, release
   * no lease, settle no publication, and record no wait failure. */
  detaching?: boolean
  /** A wait failure being recorded; teardown lets it finish rather than drop it. */
  recording?: Promise<void>
  /** Set immediately before the provider start is requested: from here a
   * deadline-cut launch may have a guest running and must be fenced. */
  startRequested?: boolean
}

/** The dispatch loop owns deterministic decisions and supervises one
 * workspace-adjacent process per build. Build outcomes flow only through the
 * Store; child completion is liveness evidence used for reaping/single-flight. */
/** A ticket preparation failure that is not transient (authentication, a
 * service predating the policy, validation): the run stops abnormally with
 * `cause`, exactly as a construction-time failure always did. */
export class FatalTicketPreparationError extends Error {
  override readonly name = 'FatalTicketPreparationError'
  constructor(override readonly cause: unknown) {
    super(cause instanceof Error ? cause.message : String(cause), { cause })
  }
}

/** A `--once` tick failed and its `dispatcher.tick-failed` is durable: the run
 * records a normal stop with exit code 1 and `abDispatch` rethrows `cause`. */
export class DispatchTickFailedError extends Error {
  override readonly name = 'DispatchTickFailedError'
  constructor(override readonly cause: unknown) {
    super(cause instanceof Error ? cause.message : String(cause), { cause })
  }
}

/** One hosted harvest launch's repository write fence. Every repository
 * stream or lease-affecting operation the launch makes runs through `run`:
 * once `releaseRepoLease()` closes the fence, `run` refuses synchronously
 * (as an authority lapse) without issuing the operation, and `settled()`
 * joins every operation issued before the close. Provider calls stay
 * outside it so a late guest can still be torn down. Per launch, never per
 * process: closing one never blocks a successor launch. */
class HostedHarvestFence {
  open = true
  private readonly pending = new Set<Promise<unknown>>()

  run<T>(op: () => Promise<T>): Promise<T> {
    if (!this.open)
      throw new RepositoryAuthorityLapsed(
        'repository lease released; hosted harvest write not started',
      )
    const promise = op()
    this.pending.add(promise)
    const forget = (): void => {
      this.pending.delete(promise)
    }
    promise.then(forget, forget)
    return promise
  }

  close(): void {
    this.open = false
  }

  async settled(): Promise<void> {
    while (this.pending.size > 0) await Promise.allSettled([...this.pending])
  }
}

/** The daily webhook ping's origin (SPEC §8.10): a hosted store's own
 * HTTPS face, the same origin its key route advertises. Anything else,
 * including a malformed reference, means no ping. */
function webhookOriginOf(storeRef: string): { webhookOrigin?: string } {
  if (!/^https?:/i.test(storeRef)) return {}
  try {
    return { webhookOrigin: new URL(storeRef).origin }
  } catch {
    return {}
  }
}

class DispatchLoop {
  private readonly dispatcher: Dispatcher
  /** The incremental repository view (AUT-647) the dispatcher and this
   * frontend's tick-path journal reads and writes share. Resident for a
   * watch loop; `--once` builds it cold for its single tick. */
  private readonly repoView: RepoViewStore
  /** This loop's adapters, with every effect fenced on repository authority. */
  private readonly wiring: DispatchWiring
  /** `opts.exec` with `git push` fenced on repository authority. */
  private readonly exec: Exec
  private readonly host = hostname()
  private readonly maxHarvestRecoveryAttempts = DEFAULT_MAX_HARVEST_RECOVERY_ATTEMPTS
  /** In-flight build and harvest runs (fire-and-forget) — awaited before a
   * `--once` exit so every visible workflow reaches a durable boundary.
   * Environment-supervised executions are tagged and deliberately NOT drained:
   * their guests keep running and the next invocation settles them. */
  private readonly inFlight = new Set<Promise<void>>()
  private readonly inFlightKinds = new Map<Promise<void>, 'local-parent' | 'environment'>()
  /** One active execution per slug in this kernel. Reservations are acquired
   * before awaits; the durable lease remains the cross-kernel exclusion gate. */
  private readonly activeBuildRuns = new Map<string, ActiveBuildExecution>()
  private acceptingBuildLaunches = true
  /** Process-local fast path; the repository lease is the cross-process gate.
   * Also cancels hosted harvest pre-launch: a hosted launch captures this
   * signal once, when it starts, and stops at its next boundary once it is
   * aborted, so a later re-creation never un-cancels a joined launch. */
  private localHarvestShutdown = new AbortController()
  private localHarvestFailure: unknown
  private harvestInFlight: Promise<void> | undefined
  /** Live hosted-harvest execution: the environment-supervised handle whose
   * completion chain classifies, releases, and journals the close fact.
   * Teardown detaches it — the guest keeps running and the next invocation
   * settles the execution from the Store plus provider liveness. The detach
   * flag is a shared cell also closed over by the completion chain, so the
   * chain still observes the detach after this field is cleared. */
  private hostedHarvest:
    | { execution: string; handle: BuildExecutionHandle; detached: { value: boolean } }
    | undefined
  /** Resolves once an in-flight hosted harvest launch has durably recorded
   * its guest (`harvest.execution.started`) or ended without one. Teardown
   * awaits it before lease release. Never rejects. */
  private hostedHarvestPrelaunch: Promise<void> | undefined
  /** The current hosted harvest launch's repository write fence, closed by
   * `releaseRepoLease()` before the store release is issued. */
  private hostedHarvestFence: HostedHarvestFence | undefined
  /** Execution ids THIS process supervises; the dispatcher's harvest
   * settlement stage skips them (their completion chain owns the facts). */
  private readonly hostedHarvestExecutions = new Set<string>()
  /** Outcomes settle outside Dispatcher.tick(), then merge into the next
   * report publication (or a settlement-only publication during teardown). */
  private pendingHarvest = {
    harvestStarted: 0,
    harvestResumed: 0,
    harvestCompleted: 0,
    harvestEscalated: 0,
    harvestFailed: 0,
  }
  /** Settlement-only publications carry the latest standing status instead of
   * manufacturing a zero queue measurement or losing diagnostics. */
  private lastTickStatus: {
    queued: number
    triage?: number
    blockedDiagnostics: string[]
    janitorDiagnostics: string[]
    ticketDiagnostics: string[]
    creationDiagnostics: string[]
    dependencyDiagnostics: string[]
  } = {
    queued: 0,
    blockedDiagnostics: [] as string[],
    janitorDiagnostics: [] as string[],
    ticketDiagnostics: [] as string[],
    creationDiagnostics: [] as string[],
    dependencyDiagnostics: [] as string[],
  }
  /**
   * Interactive dashboard on. `opts.terminal?.interactive === true` — an
   * absent terminal yields `undefined === true` ⇒ false ⇒ today's exact
   * behavior, which is what keeps every existing dispatch test passing
   * untouched and makes plain the default rather than a mode.
   */
  private readonly dashboard: boolean
  private readonly keyboard: KeyboardProtocol | undefined
  private readonly region: LiveRegion | undefined
  /** One display-only incremental build cache for this dispatch process. */
  private readonly dashboardBuilds: DashboardBuildPollCache
  private refresh: DashboardRefresh | undefined
  private suspension: ReturnType<typeof installPresentationSuspension> | undefined
  private readonly presentationStore: BuildStore
  /** Watch-mode paint timer (AC 8): repaints the CACHED model against a fresh
   * clock so running elapsed ticks between store reads. Absent in `--once`. */
  private tickTimer: ReturnType<typeof setInterval> | undefined
  /** The last projected model, repainted by `paint()` against a moving clock.
   * Read from the store by `renderOnce`; timing is now-independent so the same
   * model ticks without a re-read. */
  private model: DashboardModel | undefined
  /** Ephemeral per-process presentation controls. Dispatcher settings are
   * projected from the repository journal and never cached here. */
  private selection: DashboardSelection | undefined = { kind: 'global' }
  /** Read-only nested UI state. Omission is the top-level list. */
  private view: DashboardView | undefined
  /** The session view's live-read cycle, created with the view it serves and
   * discarded on Escape. All read semantics live in the shared feed module. */
  private sessionFeed: SessionStreamFeed | undefined
  private warningLine: string | undefined
  /** Invocation-local ownership; independent of every notice slot. */
  private standby: string | undefined
  private standbyResolver: StandbyIdentityResolver | undefined
  /** Process-local, persistent release notice. It never shares the replaceable
   * warning slot and is re-applied to every store projection. */
  private availableUpgrade: string | undefined
  private upgradeController?: DispatchUpgradeController
  private cutoverRequested = false
  private handoffCompleted = false
  private stopUpgradeNotice: (() => void) | undefined
  /** Startup, configuration-level notices — constant for the life of the
   * process. Rendered ABOVE the transient warning line and never overwritten by
   * it: `setWarning` replaces the transient slot outright, so sharing it would
   * let the first tick's janitor notice erase a startup diagnostic for good. */
  private forgeWarnings: string[] = []
  private forgeInspected = false
  private forgePublicationFailed = false
  private readonly startupRootBranch: string
  private configWarnings: readonly string[] = []
  /** Deprecation notices of an autobuild.toml change that is not adopted. */
  private candidateWarnings: readonly string[] = []
  /** Display-only triage count, sampled between ticks at most once per
   * `TRIAGE_COUNT_REFRESH_MS`. Present only for interactive dashboards and
   * frontend-status kernels; its value is undefined until a read succeeds. */
  private readonly triageSampler: TriageCountSampler | undefined
  /** A slug/id-bound blocked-resume field. The model receives only slug/value;
   * captured escalation ids stay controller-private. */
  private resumePrompt: ResumePrompt | undefined
  private resumeSubmitting = false
  /** First `a` captures identity only; Enter performs the shared control. */
  private abortConfirmation: { slug: string } | undefined
  /** One queue defines order between ticks and mutating keys. */
  private operationTail: Promise<void> = Promise.resolve()
  private acceptingKeys = false
  private cleanupInput: (() => void) | undefined
  /** Raw Ctrl-C does not raise SIGINT; this wakes the same watch loop. */
  private readonly inputStop = new AbortController()
  /** Repository supervisor lease (§12 serialization): this invocation's holder
   * id while it holds the repo lease, else undefined. A losing invocation
   * records `dispatcher.tick-yielded` and performs no claims, launches, or
   * publications. */
  private repoLeaseValidUntil = 0
  private repoLeaseHolder: string | undefined
  private repoLeaseHeartbeat: ReturnType<typeof setInterval> | undefined
  /** The timing pair the last successful repository-lease claim stored. Set
   * only by a claim, so the local deadline, the beat cadence and the store's
   * renewal TTL always agree. */
  private heldLease: RepoLeaseTiming | undefined
  /** Advances whenever the stored lease timing may change or the lease is
   * released. A beat answers for the timing it was sent under, so a response
   * from an older generation is discarded rather than trusted. */
  private leaseGeneration = 0
  /** Serializes lease claims and timing adoption, so a claim never captures a
   * timing pair that a concurrent claim is replacing. */
  private leaseMutation: Promise<unknown> = Promise.resolve()
  /** Set only when the lease resolver proves another run took the repository
   * lease: stop accepting launches, detach/reap, signal continuations, and
   * exit watch mode cleanly. An expired lease of our own is never proof. */
  private superseded = false
  /** Public teardown fact for the durable `dispatcher.run-stopped` reason. */
  get supersededByPeer(): boolean {
    return this.superseded
  }

  /** Invocation bound (hosted cron): true once `deadlineAt` has passed. An
   * absent deadline is never past, so every existing caller is unchanged. */
  private pastDeadline(): boolean {
    return (
      (this.opts.deadlineAt !== undefined &&
        this.wiring.clock().getTime() >= this.opts.deadlineAt) ||
      this.budgetStopped()
    )
  }

  /** Bounded invocation: true once the budget's work deadline has passed. */
  private budgetStopped(): boolean {
    return this.opts.invocationBudget?.work.aborted === true
  }

  private deadlineStop = false
  /** True when a bounded invocation stopped its work pass at the deadline. */
  get stoppedAtDeadline(): boolean {
    return this.deadlineStop
  }

  /** Set when an initial repository-lease claim request failed: the server
   * may have committed it, so a bounded invocation releases exactly its own
   * holder before exiting. Cleared by a later successful claim. */
  private repoLeaseClaimAmbiguous = false

  /** The work-deadline listener: synchronously stop launches, mark every
   * environment-supervised execution and the hosted harvest as detaching,
   * and signal provisioning continuations, so a request the deadline aborts
   * is classified as teardown, never as a wait or provisioning failure. */
  private readonly onWorkDeadline = (): void => {
    this.acceptingBuildLaunches = false
    for (const entry of this.activeBuildRuns.values()) {
      if (entry.handle?.supervision === 'environment') entry.detaching = true
    }
    if (this.hostedHarvest !== undefined) this.hostedHarvest.detached.value = true
    this.dispatcher.abortProvisioning()
  }
  /** The holder id this invocation already recorded a `tick-yielded` for. */
  private yieldedTo: string | undefined
  /** The invocation's durable journaling identity: every repository-lease
   * claim and every `dispatcher.*` journal payload carries exactly this
   * string. Computed once in the constructor (see above). */
  private readonly runId: string
  /** Repository identity (§12): the normalized origin, or the checkout path
   * when there is no origin. Every Store-keyed key uses this; filesystem
   * consumers keep using `opts.targetRepo` (the checkout or scratch root). */
  private get repoIdentity(): string {
    return this.opts.repo ?? this.opts.targetRepo
  }

  constructor(
    private readonly liveConfig: LiveConfig,
    wiring: DispatchWiring,
    private readonly opts: DispatchOpts,
    /** The view `abDispatch` already used for its lifecycle appends. */
    view?: RepoViewStore,
  ) {
    // Every effect this loop or its Dispatcher calls is fenced where it
    // happens: a continuation that resumes after this run's repository lease
    // lapsed throws `RepositoryAuthorityLapsed` instead of starting it. The
    // caller's wiring object is never mutated, so a second loop over the same
    // wiring cannot inherit this loop's guard.
    const guard = () => this.requireRepoAuthority()
    const fencedWorkspaces = (provider: WorkspaceProvider): WorkspaceProvider =>
      fenceEffects(
        provider,
        {
          methods: ['provision'],
          nested: {
            publication: { methods: ['recoverCandidate', 'preserve', 'rewrite', 'publish'] },
            buildExecution: { methods: ['start'] },
            harvestExecution: { methods: ['start'] },
          },
        },
        guard,
      )
    wiring = {
      ...wiring,
      tickets: fenceEffects(
        wiring.tickets,
        {
          methods: [
            'claim',
            'comment',
            'transition',
            'create',
            'update',
            'addBlocker',
            'removeBlocker',
            'addState',
            'mutateIfRevision',
          ],
        },
        guard,
      ),
      workspaces: fencedWorkspaces(wiring.workspaces),
      buildExecution: fenceEffects(wiring.buildExecution, { methods: ['start'] }, guard),
      ...(wiring.retiredWorkspaces === undefined
        ? {}
        : {
            retiredWorkspaces: wiring.retiredWorkspaces.map((runtime) => ({
              provider: fencedWorkspaces(runtime.provider),
              execution: fenceEffects(runtime.execution, { methods: ['start'] }, guard),
            })),
          }),
    }
    this.wiring = wiring
    this.exec = meterExec(fenceExec(opts.exec, guard))
    const config = liveConfig.current().config
    this.startupRootBranch = config.baseBranch
    // Minted exactly once per invocation: `wiring.ids` is `randomIds()` and a
    // fresh id per access would split the journal run from the lease holder.
    // abDispatch always passes `runId`, so the fallback only covers direct
    // DispatchLoop constructions (tests).
    this.runId = opts.runId ?? opts.kernelRunId ?? `${this.host}-dispatch-${wiring.ids('inst')}`
    this.dashboard = opts.terminal?.interactive === true && opts.plain !== true
    this.triageSampler =
      this.dashboard || opts.frontendStatus === true
        ? new TriageCountSampler(
            triageReader(wiring.tickets, () => defaultTriageState(this.currentConfig().config)),
            wiring.clock,
          )
        : undefined
    this.keyboard =
      this.dashboard && opts.terminal !== undefined && opts.input !== undefined
        ? createKeyboardProtocol((chunk) => opts.terminal!.write(chunk), opts.terminal.modes)
        : undefined
    this.region =
      this.dashboard && opts.terminal !== undefined
        ? new LiveRegion(opts.terminal, this.keyboard)
        : undefined
    this.presentationStore = presentationReader(
      wiring.store,
      () => this.opts.once === true || (this.refresh?.admitted ?? true),
    )
    this.dashboardBuilds = new DashboardBuildPollCache(
      this.presentationStore,
      this.repoIdentity,
      config,
    )

    // `slug` is an internal pre-build role on the same runtime/model resolver. A
    // runtime without the optional capability is normal: omit the seam and let
    // the dispatcher take its deterministic title fallback.
    const nameSlug = async (spec: string, signal: AbortSignal): Promise<string | null> => {
      const resolvedSlug = this.liveConfig.current().resolver.resolve(SLUG_ROLE)
      const oneShot = wiring.runtimes[resolvedSlug.runtime]?.oneShot
      if (oneShot === undefined) return null
      const result = await oneShot.complete({
        prompt: slugNamingPrompt(spec),
        cwd: opts.targetRepo,
        env: definedEnv(opts.env),
        signal,
        ...(resolvedSlug.model !== undefined ? { model: resolvedSlug.model } : {}),
        args: resolvedSlug.args,
        account: resolvedSlug.account,
      })
      return result.text
    }

    // `abDispatch` hands over a view it already used for the lifecycle appends,
    // so those rows are folded, not re-read, and one flush covers them all.
    this.repoView = fenceEffects(
      view ??
        new RepoViewStore(wiring.store, {
          repo: this.repoIdentity,
          resident: opts.once !== true,
        }),
      { methods: ['createBuild', 'claimLease'] },
      guard,
    )
    // The fence sits under the health guard, so the Dispatcher's own
    // `guardForge` call recognises this object and adds no second wrapper.
    // The janitor meter (#1481) sits above the guard, and the Dispatcher
    // unmeters before guarding; every session path below reads the same
    // metered handles the Dispatcher holds.
    const metered = meterDispatchHandles({
      forge: guardForge(fenceForge(wiring.forge, guard), {
        store: this.repoView,
        repo: this.repoIdentity,
        name: config.forge,
        now: wiring.clock,
      }),
      workspaces: wiring.workspaces,
      tickets: wiring.tickets,
      exec: this.exec,
    })
    wiring.forge = metered.forge
    wiring.workspaces = metered.workspaces
    wiring.tickets = metered.tickets
    if (wiring.retiredWorkspaces !== undefined)
      wiring.retiredWorkspaces = wiring.retiredWorkspaces.map((runtime) => ({
        ...runtime,
        provider: meterWorkspaces(runtime.provider),
      }))
    this.dispatcher = new Dispatcher({
      store: this.repoView,
      tickets: wiring.tickets,
      workspaces: wiring.workspaces,
      ...(wiring.retiredWorkspaces === undefined
        ? {}
        : { retiredWorkspaces: wiring.retiredWorkspaces.map((runtime) => runtime.provider) }),
      forge: wiring.forge,
      ...webhookOriginOf(wiring.storeRef),
      config,
      getConfig: () => this.liveConfig.current().config,
      missingAccounts: () => this.missingAccounts(),
      accountCredentialSource: opts.repository ? 'project-secrets' : 'environment',
      repairBuildConfig: (slug) => this.publishBuildConfig(slug),
      ...(opts.orchestratorHost !== undefined ? { orchestratorHost: opts.orchestratorHost } : {}),
      repo: this.repoIdentity,
      // Origin mode: the forge answers remote base-branch questions; no
      // checkout git is probed for the served repository's origin.
      ...(opts.repository !== undefined
        ? { repoOrigin: normalizeGitRemoteUrl(opts.repository) }
        : {}),
      checkout: opts.targetRepo,
      exec: this.exec,
      holdsRepoAuthority: () => this.holdsRepoAuthority(),
      launchRunner: (slug) => this.launchRunner(slug),
      startHarvest: () => this.launchHarvest(),
      nameSlug,
      ids: wiring.ids,
      clock: wiring.clock,
      activeHarvestExecutions: () => this.hostedHarvestExecutions,
      // Durable supervision: settle publication from the log-backed guard and
      // skip foreign-execution settlement for builds this process supervises.
      settlePublication: (slug) => this.settlePendingPublication(slug),
      activeExecutions: () => new Set(this.activeBuildRuns.keys()),
      // Both modes read the base branch through the forge, so a checkout
      // dispatcher and an origin-mode one record the same agent context.
      agentContext: new AgentContextCapture({
        store: this.repoView,
        repo: this.repoIdentity,
        forge: wiring.forge,
        now: () => wiring.clock().getTime(),
      }),
      opts: {
        maxHarvestRecoveryAttempts: this.maxHarvestRecoveryAttempts,
      },
    })
  }

  private missingAccounts(env = this.opts.env) {
    return missingAccountCredentials(
      selectedExecutionAccounts(this.currentConfig().config),
      env,
      this.opts.repository ? 'project-secrets' : 'environment',
      this.currentConfig().config.workspace.provider,
    )
  }

  private currentConfig(): ConfigSnapshot {
    return this.liveConfig.current()
  }

  /** Resolve this build's pinned pipeline source (SPEC §16.1). Never throws:
   * every failure — missing build record, absent forge capability, unreadable
   * branch/base, malformed TOML, store read failure — degrades to `source:
   * undefined` with the failed attempts classified, never failing the
   * deposit. The failures feed the caller's fallback diagnostic. */
  private async resolveBuildPipeline(slug: string): Promise<{
    source: Awaited<ReturnType<typeof resolvePipelineSource>>
    failures: PipelineSourceFailure[]
    observations: BuildState['observations']
  }> {
    const failures: PipelineSourceFailure[] = []
    try {
      // The workspace event carries the branch the build was provisioned on;
      // the record's `branch` (when present) is the same fact. Using the event
      // keeps this read to the events the caller already needs and avoids an
      // extra build-record lookup on the hot launch path.
      const facts = (await readBuildFacts(this.repoView, slug)).value
      const workspace = facts.workspace
      const source = await resolvePipelineSource({
        slug,
        record: { ...(workspace !== null ? { branch: workspace.branch } : {}) },
        recordedBase: await readBuildSelector(this.repoView, slug, 'recordedBaseSha'),
        mode: this.opts.repository !== undefined ? 'origin' : 'checkout',
        forge: this.wiring.forge,
        checkout: this.opts.targetRepo,
        exec: this.exec,
        ...(workspace !== null ? { workspacePath: workspace.path } : {}),
        onFailure: (failure) => failures.push(failure),
      })
      return { source, failures, observations: facts.observations }
    } catch (error) {
      failures.push({
        kind: 'store',
        detail: `build-event read failed: ${error instanceof Error ? error.message : String(error)}`,
      })
      return { source: undefined, failures, observations: [] }
    }
  }

  /** Publish the exact composed snapshot into one build-owned namespace. The
   * child samples only this artifact and never receives config over IPC.
   *
   * Build-owned sections (verify/finalize/commands/workspace) come from the
   * build's own branch at its recorded pipeline-source commit; every other
   * section comes from the live dispatcher snapshot. The source commit travels
   * in the artifact metadata so status can report which autobuild.toml the
   * build runs under (SPEC §16.1).
   *
   * A failed resolution never rewrites a pinned pipeline: when the build
   * already has a deposit, its build-owned sections are reused verbatim (the
   * reload path's rule), because depositing the live base-branch snapshot on a
   * transient forge/store/git failure is exactly the AUT-366 poisoning. Only
   * a build with no pinned artifact at all (legacy build, or a first deposit
   * during an outage) takes the live snapshot. An actionable degradation — a
   * missing forge capability, a build-branch source that resolved but cannot
   * be read or parsed, a store failure — files a build-scoped observation
   * naming the failed attempts; the documented fallbacks (an unpublished
   * branch, an unreadable legacy base) stay quiet. */
  private async publishBuildConfig(slug: string, snapshot = this.currentConfig()): Promise<void> {
    const state = (await readBuildFacts(this.wiring.store, slug)).value.state
    if (state.verify.configPin) {
      const config = await capturedBuildConfig(this.wiring.store, slug, state, snapshot.config)
      await this.depositBuildConfig(slug, snapshot, config, state.verify.configPin.source)
      return
    }
    const { source, failures, observations } = await this.resolveBuildPipeline(slug)
    if (source !== undefined) {
      await this.depositBuildConfig(
        slug,
        snapshot,
        composeBuildConfig(source.config, snapshot.config),
        source.meta,
      )
      return
    }
    let reused: PipelineSourceMeta | undefined
    try {
      const artifact = await this.wiring.store.getArtifact(slug, BUILD_EFFECTIVE_CONFIG_ARTIFACT)
      if (artifact !== null) {
        const pinned = parseEffectiveBuildConfig(artifact)
        reused = parseBuildConfigMetadata(artifact).pipelineSource
        await this.depositBuildConfig(
          slug,
          snapshot,
          composeBuildConfig(pinned, snapshot.config),
          reused,
        )
      } else {
        await this.depositBuildConfig(slug, snapshot, snapshot.config)
      }
    } catch {
      // Even the artifact read failed; the live snapshot deposit is the only
      // option left that keeps the launch alive.
      await this.depositBuildConfig(slug, snapshot, snapshot.config)
    }
    await this.filePipelineFallbackObservation(slug, reused, failures, observations)
  }

  /** File a build-scoped observation when a deposit hit an actionable
   * pipeline-source failure (SPEC §16.1): the operator must know the deposit
   * degraded to the last good pipeline or the live snapshot, and why. The
   * documented fallbacks (unpublished branch, unreadable legacy base) are
   * normal resolution order and stay quiet. A diagnostic, never a launch
   * dependency. */
  private async filePipelineFallbackObservation(
    slug: string,
    reused: PipelineSourceMeta | undefined,
    failures: PipelineSourceFailure[],
    observations: BuildState['observations'],
  ): Promise<void> {
    const actionable = failures.filter(isActionablePipelineFailure)
    if (actionable.length === 0) return
    const degradedTo =
      reused !== undefined
        ? 'kept the last pinned pipeline' +
          (reused.commit !== undefined ? ` at ${reused.ref}@${reused.commit}` : ` (${reused.ref})`)
        : 'deposited the live dispatcher snapshot (legacy fallback)'
    const summary =
      `pipeline-source resolution failed; ${degradedTo}. ` +
      `Failed attempts: ${
        actionable.map((failure) => `${failure.kind}: ${failure.detail}`).join('; ') ||
        'none recorded'
      }`
    // Deduplicated against the build's log: a parked build re-attaches every
    // sweep, and an outage must not harvest one identical diagnostic per tick.
    if (observations.some((observation) => observation.summary === summary)) {
      return
    }
    try {
      await this.wiring.store.append(slug, {
        // The catalog admits kernel/agent actors for observations (§8.2); the
        // dispatcher's system-side diagnostic rides the kernel actor, like the
        // finalize-failure and auto-merge-deferral observations.
        actor: KERNEL,
        type: 'observation.recorded',
        payload: {
          id: this.wiring.ids('obs'),
          kind: 'followup',
          summary,
          files: ['autobuild.toml'],
        },
      })
    } catch {
      // The build's pipeline is already deposited; the observation is best-effort.
    }
  }

  private async depositBuildConfig(
    slug: string,
    snapshot: ConfigSnapshot,
    config: Config,
    pipelineSource?: PipelineSourceMeta,
  ): Promise<void> {
    await this.wiring.store.putArtifact(slug, {
      kind: BUILD_EFFECTIVE_CONFIG_ARTIFACT,
      content: effectiveBuildConfigContent(config),
      metadata: {
        revision: snapshot.revision,
        run: this.runId,
        ...(pipelineSource !== undefined ? { pipelineSource } : {}),
      },
    })
  }

  /** Re-deposit deployment-owned sections to active builds on a reload. The
   * build-owned sections are reused verbatim from the build's last deposit, so
   * a base-branch reload can never retarget an in-flight build's pipeline; a
   * runner refreshes the execution checkout at settled verification boundaries.
   * A cycle capture's exact revision outranks latest-artifact races (SPEC §16.1). */
  private async publishActiveBuildConfigs(snapshot: ConfigSnapshot): Promise<void> {
    await Promise.all(
      [...this.activeBuildRuns.keys()].map(async (slug) => {
        const artifact = await this.wiring.store.getArtifact(slug, BUILD_EFFECTIVE_CONFIG_ARTIFACT)
        if (artifact === null) {
          await this.publishBuildConfig(slug, snapshot)
          return
        }
        let existing: Config
        try {
          existing = parseEffectiveBuildConfig(artifact)
        } catch {
          // A corrupt or pre-pin artifact cannot pin a pipeline; fall back to
          // the launch-path resolution instead of failing the reload.
          await this.publishBuildConfig(slug, snapshot)
          return
        }
        const meta = parseBuildConfigMetadata(artifact)
        const state = (await readBuildFacts(this.wiring.store, slug)).value.state
        await this.depositBuildConfig(
          slug,
          snapshot,
          await capturedBuildConfig(
            this.wiring.store,
            slug,
            state,
            composeBuildConfig(existing, snapshot.config),
          ),
          state.verify.configPin?.source ?? meta.pipelineSource,
        )
      }),
    )
  }

  /** Status telemetry is new work: a run that held the repository lease
   * writes none once a peer replaced it, and a lapsed holder resolves its
   * lease first. A standby that never held it reports as before. */
  private async appendStatus(event: RepositoryEventWrite): Promise<void> {
    if (this.superseded) return
    if (
      this.repoLeaseHolder !== undefined &&
      !this.holdsRepoAuthority() &&
      !(await this.reconfirmRepoLease())
    )
      return
    await this.repoView.appendRepo(this.repoIdentity, event)
  }

  private async refreshConfig(): Promise<void> {
    if (this.opts.once === true) return
    // Origin mode reloads from the forge: autobuild.toml at the CURRENT
    // effective base branch (hot — a rename converges within two ticks). This
    // read feeds the dispatcher's own snapshot; a reload re-deposits only the
    // deployment-owned sections to active builds (build-owned pipeline
    // sections stay pinned to each build's own branch, SPEC §16.1).
    // Restart-required changes keep startup-built adapters and file the
    // existing restart-required observation (LiveConfig semantics).
    const outcome =
      this.opts.repository !== undefined && typeof this.wiring.forge.readFile === 'function'
        ? await this.liveConfig.refreshFrom(async () => {
            const baseBranch = this.liveConfig.current().config.baseBranch
            return await this.wiring.forge.readFile!(
              'autobuild.toml',
              baseBranch !== undefined && baseBranch !== '' ? baseBranch : undefined,
            )
          })
        : await this.liveConfig.refreshFromDisk()
    if (outcome.kind === 'unchanged') {
      if (this.candidateWarnings.length > 0) this.reportCandidateDeprecations([])
      return
    }
    if (outcome.kind === 'rejected') {
      if (outcome.notify) {
        await this.appendStatus({
          actor: DISPATCHER,
          type: 'dispatcher.config-rejected',
          payload: { run: this.runId, error: outcome.error },
        })
        this.warn(`config reload rejected: ${outcome.error}`)
      }
      // LiveConfig returns these once per distinct candidate content.
      if (outcome.deprecations !== undefined && outcome.deprecations.length > 0)
        this.reportCandidateDeprecations(outcome.deprecations)
      return
    }
    if (outcome.kind === 'publication-failed') {
      await this.appendStatus({
        actor: DISPATCHER,
        type: 'dispatcher.config-publication-failed',
        payload: { run: this.runId, error: outcome.error },
      })
      this.warn(`config reload not applied because its durable trace failed: ${outcome.error}`)
      if (outcome.deprecations.length > 0) this.reportCandidateDeprecations(outcome.deprecations)
      return
    }

    await this.publishActiveBuildConfigs(outcome.snapshot)
    this.upgradeController?.changed()
    this.announce(`autobuild.toml reloaded (revision ${outcome.snapshot.revision})`)
    if (outcome.restartRequired.length > 0) {
      this.warn(
        `autobuild.toml reload requires dispatch restart for: ${outcome.restartRequired.join(', ')}`,
      )
    }
    // The adopted file's deprecations now arrive as accepted-config notices.
    if (this.candidateWarnings.length > 0) this.candidateWarnings = []
    this.reportRoleDiagnostics()
  }

  /** Append one operation after every previously observed tick/key action. */
  private serialize<T>(operation: () => Promise<T> | T): Promise<T> {
    const result = this.operationTail.then(operation)
    this.operationTail = result.then(
      () => undefined,
      () => undefined,
    )
    return result
  }

  private async readDispatchSettings(): Promise<ReturnType<typeof reduceDispatchSettings>> {
    // The view's bounded subset (AUT-489): the settings reducer consumes
    // durable types only. `refresh()` ran first in the tick, so this is the
    // delta-current journal, never a store read.
    return this.repoView.repositoryFacts().settings
  }

  private tickStartedAt: string | undefined

  private dispatcherTick(resumeCurrent: boolean): Promise<Awaited<ReturnType<Dispatcher['tick']>>> {
    return this.serialize(async () => {
      this.stagesPrinted = false
      this.janitorPrinted = false
      // The yield observer may have accepted while this tick was queued.
      if (this.retirement !== undefined) return emptyTickReport()
      // Refresh before every watch decision. The owner publishes atomically;
      // everything below captures the resulting one snapshot for this tick.
      await this.flushPendingTickFailure()
      await this.refreshConfig()
      if (await this.acceptUpgradeYield()) return emptyTickReport()
      // Every tick verifies local lease currency, reclaiming when necessary. Without it,
      // this invocation records the yield and performs no claims, launches,
      // or publications — including no tick-completed status publication.
      if (!(await this.ensureRepoLease(this.repoLeaseHolder ?? this.runId))) {
        await this.recordTickYielded()
        return emptyTickReport()
      }
      // A reloaded `[policy]` lease pair takes effect here, through a claim.
      await this.adoptConfiguredLease()
      if (this.superseded) return emptyTickReport()
      // Initialization can read/write the store. Retry it at the tick boundary
      // after a transient failure, even while our repository lease stays valid.
      await this.initializeAutomaticUpgrade()
      await this.reportForgeReadiness()
      let startedAt = await this.repoView.beginRepoTick(this.repoIdentity, this.runId)
      // The store refuses a boundary on an expired lease. Ours may only have
      // lapsed: reclaim it and retry once; the resolver decides supersession.
      if (startedAt === null && (await this.reconfirmRepoLease()))
        startedAt = await this.repoView.beginRepoTick(this.repoIdentity, this.runId)
      if (startedAt === null) return emptyTickReport()
      this.tickStartedAt = startedAt

      // Refresh inside the serialized tick so claims and the display both see
      // the latest repository facts. Shared refresh failures still fail the tick.
      await this.repoView.refresh()
      const digests = await this.repoView.getRepoBuildDigests(this.repoIdentity)
      const executionSlugs = new Set(
        [...digests].filter(([, digest]) => digest.executionOpen).map(([slug]) => slug),
      )
      await authorizeRemoteHandoffs(
        this.wiring.store,
        this.repoIdentity,
        this.repoView.repositoryFacts().upgrades,
        executionSlugs,
      )
      const settings = await this.readDispatchSettings()
      const readyObservation =
        settings.intake || (!this.dashboard && this.opts.kernelRunId === undefined)
          ? undefined
          : await this.dispatcher.observeReady({
              viewRefreshed: true,
              ...(this.opts.deadlineAt !== undefined ? { deadlineAt: this.opts.deadlineAt } : {}),
            })
      await this.wiring.renewAccounts?.({ repo: this.repoIdentity, run: this.runId })
      const report = await this.dispatcher.tick({
        resumeCurrent,
        viewRefreshed: true,
        acceptNewWork: settings.intake,
        observationOnly: this.opts.env.AB_PROJECT_SECRETS_FAILED === '1',
        defaultAutoMerge: settings.defaultAutoMerge,
        autoMergeUser: buildControlUser(this.opts.env),
        // Invocation bound forwarded into the tick: per-item loops inside the
        // dispatcher stop starting new forge/store transport calls once the
        // remaining budget cannot cover them (bounded overrun, one in-flight
        // transport call). Watch mode has no deadline ⇒ absent ⇒ unbounded.
        ...(this.opts.deadlineAt !== undefined ? { deadlineAt: this.opts.deadlineAt } : {}),
        ...(this.opts.invocationBudget !== undefined
          ? {
              workSignal: this.opts.invocationBudget.work,
              teardownWrite: this.teardownWrite(this.opts.invocationBudget),
              // Bounded teardown writes the pass state once, after cut starts
              // and provisioning abandonment settle (#1493).
              ...(this.opts.once === true ? { passStateInTeardown: true } : {}),
            }
          : {}),
      })
      const publishedReport: TickReport = {
        ...report,
        queued: readyObservation?.queued ?? report.queued,
        invalidTickets: readyObservation?.invalidTickets ?? report.invalidTickets,
        ticketDiagnostics: readyObservation?.ticketDiagnostics ?? report.ticketDiagnostics,
      }
      const triage = this.triageSampler?.value
      this.lastTickStatus = {
        queued: publishedReport.queued,
        ...(triage !== undefined ? { triage } : {}),
        blockedDiagnostics: [...publishedReport.blockedDiagnostics],
        janitorDiagnostics: [...publishedReport.janitorDiagnostics],
        ticketDiagnostics: [...publishedReport.ticketDiagnostics],
        creationDiagnostics: [...publishedReport.creationDiagnostics],
        dependencyDiagnostics: [...publishedReport.dependencyDiagnostics],
      }
      return (await this.publishTickReport(publishedReport))!
    })
  }

  /** Overlay process-local presentation controls and normalize the exact model
   * the renderer will receive. Detail bounds depend on modal control height, so
   * composition must precede clamping rather than measuring the durable base. */
  private syncModelControls(): void {
    if (this.model === undefined) return
    const {
      selection: _oldSelection,
      warningLines: _oldWarningLines,
      availableUpgrade: _oldAvailableUpgrade,
      standby: _oldStandby,
      resumeInput: _oldResumeInput,
      abortConfirmation: _oldAbortConfirmation,
      view: _oldView,
      ...base
    } = this.model
    // Composed at PROJECTION time, on every projection, so the sticky config
    // diagnostic reaches the first painted frame and every frame after it with
    // no dependence on emission order relative to `startRendering()`.
    const warningLines = [
      ...this.configWarnings,
      ...this.candidateWarnings,
      ...this.forgeWarnings,
      ...(this.warningLine !== undefined ? [this.warningLine] : []),
    ]
    let effective: DashboardModel = {
      ...base,
      ...(this.standby !== undefined ? { standby: this.standby } : {}),
      ...(this.availableUpgrade !== undefined ? { availableUpgrade: this.availableUpgrade } : {}),
      ...(warningLines.length > 0 ? { warningLines } : {}),
      ...(this.selection !== undefined ? { selection: this.selection } : {}),
      ...(this.resumePrompt !== undefined
        ? {
            resumeInput: {
              slug: this.resumePrompt.slug,
              value: this.resumePrompt.value,
              cursor: this.resumePrompt.cursor,
            },
          }
        : {}),
      ...(this.abortConfirmation !== undefined
        ? { abortConfirmation: this.abortConfirmation }
        : {}),
      ...(this.view !== undefined ? { view: this.view } : {}),
    }
    if (this.view?.kind === 'detail') {
      const terminal = this.opts.terminal
      const normalized = {
        ...this.view,
        scroll:
          terminal === undefined
            ? 0
            : Math.max(
                0,
                Math.min(
                  this.view.scroll,
                  detailScrollLimit(
                    effective,
                    dashboardContentWidth(terminal.columns),
                    paintableRows(terminal.rows),
                  ),
                ),
              ),
      }
      this.view = normalized
      effective = { ...effective, view: normalized }
    }
    this.model = effective
  }

  /** Session-view Up/Down: follow-and-pause. Scrolling up off the bottom
   * pauses tail-following; landing back on the last content row resumes it.
   * While following, the render pins the offset to the limit, so the effective
   * current position before a move is that limit. */
  private moveSessionView(delta: number): void {
    const view = this.view
    if (view?.kind !== 'session') return
    const terminal = this.opts.terminal
    const upgrade = this.availableUpgrade !== undefined
    const limit =
      terminal === undefined
        ? 0
        : sessionScrollLimit(
            view,
            terminal.columns,
            paintableRows(terminal.rows),
            upgrade,
            this.standby !== undefined,
          )
    const current = view.follow ? limit : view.scroll
    const scroll =
      terminal === undefined
        ? 0
        : moveSessionScroll(
            view,
            terminal.columns,
            paintableRows(terminal.rows),
            current,
            delta,
            upgrade,
            this.standby !== undefined,
          )
    let follow = view.follow
    if (delta < 0 && follow && scroll < limit) follow = false
    if (delta > 0 && !follow && scroll >= limit) follow = true
    this.view = { ...view, scroll, follow }
    this.syncModelControls()
    this.paint()
  }

  /** Clamp a session view's offset against the current viewport and pin it to
   * the tail while following. Called at feed-apply time, where new content may
   * have grown (or shrunk) the scrollable range. */
  private clampSessionView(view: DashboardView): DashboardView {
    if (view.kind !== 'session') return view
    const terminal = this.opts.terminal
    if (terminal === undefined) return { ...view, scroll: 0 }
    const limit = sessionScrollLimit(
      view,
      terminal.columns,
      paintableRows(terminal.rows),
      this.availableUpgrade !== undefined,
      this.standby !== undefined,
    )
    return { ...view, scroll: view.follow ? limit : Math.min(view.scroll, limit) }
  }

  /** Fire-and-forget live-read cycle for an open session view (or one whose
   * last read failed). The apply goes through the serialize queue under the
   * feed's identity+cursor fence, mirroring the transcript read's pattern. */
  private pollSessionFeed(): void {
    if (this.refresh !== undefined && !this.refresh.admitted) return
    const view = this.view
    if (view?.kind !== 'session') return
    if (view.status !== 'open' && view.error === undefined) {
      // A closed view is final once its content is in hand; an unloaded one
      // (a closed session just opened, empty chunk log so far) still needs
      // its read — which is where the artifact fallback happens too.
      if (view.source.kind !== 'parts' || view.source.lastSeq !== 0) return
    }
    const feed = this.sessionFeed
    if (feed === undefined) return
    void feed
      .poll(view)
      .then((update) => {
        if (update === undefined) return
        return this.serialize(() => {
          // The fence rejects anything but the exact session view (and
          // cursor) this update was polled from.
          const next = applySessionFeedUpdate(
            this.view?.kind === 'session' ? this.view : undefined,
            update,
          )
          if (next === undefined) return
          this.view = this.clampSessionView(next)
          this.syncModelControls()
          this.paint()
        })
      })
      .catch(() => {
        // The feed contains its own failures; the next poll retries.
      })
  }

  private moveSelection(delta: number): void {
    if (this.view?.kind === 'session') {
      this.moveSessionView(delta)
      return
    }
    if (this.view?.kind === 'transcript') {
      const terminal = this.opts.terminal
      this.view = {
        ...this.view,
        scroll:
          terminal === undefined
            ? 0
            : moveTranscriptScroll(
                this.view.transcript,
                terminal.columns,
                paintableRows(terminal.rows),
                this.view.scroll,
                delta,
                this.availableUpgrade !== undefined,
                this.standby !== undefined,
              ),
      }
      this.syncModelControls()
      this.paint()
      return
    }
    if (this.view?.kind === 'detail') {
      const terminal = this.opts.terminal
      this.view = {
        ...this.view,
        scroll:
          terminal === undefined || this.model === undefined
            ? 0
            : moveDetailScroll(
                this.model,
                dashboardContentWidth(terminal.columns),
                paintableRows(terminal.rows),
                this.view.scroll,
                delta,
              ),
      }
      this.syncModelControls()
      this.paint()
      return
    }

    // Input starts before the first asynchronous store projection. The global
    // row exists independently of that projection, so startup navigation must
    // clamp on it rather than letting the generic empty-list helper clear it.
    const rows =
      this.model === undefined ? [{ kind: 'global' } as const] : dashboardSelections(this.model)
    this.selection = moveSelection(rows, this.selection, delta)
    this.syncModelControls()
    this.paint()
  }

  private selectedBuildSlug(
    action: 'auto-merge' | 'pause' | 'resume' | 'discard',
  ): string | undefined {
    if (this.view !== undefined) return this.view.slug
    const selection = this.selection
    if (selection === undefined) {
      this.warn('dashboard action ignored: no active row is selected')
      return undefined
    }
    if (selection.kind !== 'build') {
      const subject = selection.kind === 'harvest' ? 'Harvest' : 'Dispatcher'
      this.say(
        action === 'auto-merge'
          ? `${subject} auto-merge unavailable: select a build`
          : action === 'discard'
            ? `${subject} discard unavailable: select a queued build`
            : `${subject} ${action} unavailable: select a build`,
      )
      return undefined
    }
    return selection.slug
  }

  private async ignoreControlError(surface: 'action' | 'resume', error: unknown): Promise<boolean> {
    if (!(error instanceof BuildControlError)) return false
    this.warn(`dashboard ${surface} ignored: ${error.message}`)
    await this.renderOnce()
    return true
  }

  private async toggleIntake(): Promise<void> {
    if (this.selection?.kind !== 'global') return

    const event = await toggleRepositorySetting({
      store: this.wiring.store,
      repo: this.repoIdentity,
      user: buildControlUser(this.opts.env),
      setting: 'intake',
      run: this.runId,
    })
    this.say(`dispatcher intake ${event.enabled ? 'ON' : 'OFF'}`)
    await this.renderOnce()
  }

  /** Repository-wide quiescence from the always-present global row: park every
   * pausable build and stop intake, or reverse both. Unlike the per-build keys
   * this never toggles — it is an absolute request in one direction, so a build
   * already pausing keeps its single pending pause. A store failure propagates
   * to `queueAction`'s catch, which reports it on the same notice row. */
  private async bulkControl(direction: BulkDirection): Promise<void> {
    // The key routing already guards; keeping it with the action means the
    // invariant travels with the write rather than only with the keypress.
    if (this.view !== undefined || this.selection?.kind !== 'global') return

    const summary = await bulkControlRepository({
      store: this.wiring.store,
      repo: this.repoIdentity,
      env: this.opts.env,
      direction,
    })
    this.announce(bulkControlReport(summary))
    await this.renderOnce()
  }

  private selectedDashboardBuild(): DashboardBuild | undefined {
    const slug =
      this.view?.kind === 'detail'
        ? this.view.slug
        : this.view === undefined && this.selection?.kind === 'build'
          ? this.selection.slug
          : undefined
    return this.model?.builds.find((candidate) => candidate.slug === slug)
  }

  private async dashboardPause(): Promise<void> {
    const slug = this.selectedBuildSlug('pause')
    if (slug === undefined) return

    let result: BuildControlResult
    try {
      result = await controlBuild({
        store: this.wiring.store,
        ticketSource: async () => this.wiring.tickets,
        repo: this.repoIdentity,
        slug,
        env: this.opts.env,
        action: { kind: 'dashboard-pause' },
      })
    } catch (error) {
      if (await this.ignoreControlError('action', error)) return
      throw error
    }

    if (result.kind !== 'command' || (result.command !== 'pause' && result.command !== 'resume')) {
      throw new Error('build-control returned an invalid dashboard pause result')
    }
    this.say(
      result.command === 'resume'
        ? `build ${slug}: pending pause cancelled`
        : `build ${slug}: pause requested`,
    )
    await this.renderOnce()
  }

  private async dashboardResume(): Promise<void> {
    const slug = this.selectedBuildSlug('resume')
    if (slug === undefined) return

    let result: BuildControlResult
    try {
      result = await controlBuild({
        store: this.wiring.store,
        ticketSource: async () => this.wiring.tickets,
        repo: this.repoIdentity,
        slug,
        env: this.opts.env,
        action: { kind: 'dashboard-resume' },
      })
    } catch (error) {
      if (await this.ignoreControlError('action', error)) return
      throw error
    }

    if (result.kind === 'answer-required') {
      this.resumePrompt = {
        slug,
        escalationIds: result.escalationIds,
        value: '',
        cursor: 0,
      }
      this.syncModelControls()
      this.paint()
      return
    }
    if (result.kind !== 'command' || result.command !== 'resume') {
      throw new Error('build-control returned an invalid dashboard resume result')
    }
    this.say(`build ${slug}: resume requested`)
    await this.renderOnce()
  }

  private async abortConfirmed(): Promise<void> {
    const confirmation = this.abortConfirmation
    if (confirmation === undefined) return
    this.abortConfirmation = undefined
    this.syncModelControls()
    try {
      const result = await controlBuild({
        store: this.wiring.store,
        ticketSource: async () => this.wiring.tickets,
        repo: this.repoIdentity,
        slug: confirmation.slug,
        env: this.opts.env,
        action: { kind: 'abort' },
      })
      if (result.kind !== 'command' || result.command !== 'abort') {
        throw new Error('build-control returned an invalid abort result')
      }
      this.say(`build ${confirmation.slug}: abort requested`)
      await this.renderOnce()
    } catch (error) {
      if (await this.ignoreControlError('action', error)) return
      throw error
    }
  }

  private async discardSelected(): Promise<void> {
    const slug = this.selectedBuildSlug('discard')
    if (slug === undefined) return
    try {
      const result = await controlBuild({
        store: this.wiring.store,
        ticketSource: async () => this.wiring.tickets,
        repo: this.repoIdentity,
        slug,
        env: this.opts.env,
        action: { kind: 'discard' },
      })
      if (result.kind !== 'command' || result.command !== 'discard') {
        throw new Error('build-control returned an invalid discard result')
      }
      this.say(`build ${slug}: discard requested`)
      await this.renderOnce()
    } catch (error) {
      if (await this.ignoreControlError('action', error)) return
      throw error
    }
  }

  /** Toggle the durable repository gate from the always-present header. The
   * latest pending command is the effective requested target, while rendering
   * remains acknowledged-only. */
  private async toggleHarvestGate(): Promise<void> {
    if (this.selection?.kind !== 'global') {
      const subject = this.selection?.kind === 'harvest' ? 'Harvest' : 'Build'
      this.say(`${subject} harvest gate unavailable: select Dispatcher`)
      return
    }

    const result = await applyHarvestGateToggle({
      store: this.wiring.store,
      repo: this.repoIdentity,
      user: buildControlUser(this.opts.env),
    })
    this.say(`harvest gate: ${result.command} requested`)
    await this.renderOnce()
  }

  /** `p` on Harvest acts only on the concrete run captured at keypress time.
   * It never toggles the repository gate and never retargets a replacement run
   * that appeared while the action waited in the serialized queue. */
  private async controlHarvestRun(expectedRun: string | undefined): Promise<void> {
    const { store } = this.wiring
    const repo = this.repoIdentity
    await store.ensureRepo(repo)
    const events = (await readRepositoryFacts(store, repo)).value
    const state = events.harvest
    const projected = projectHarvest(events)
    if (expectedRun === undefined || projected === undefined || projected.run !== expectedRun) {
      this.say('harvest run action ignored: selected run is no longer active')
      await this.renderOnce()
      return
    }

    if (state.paused) {
      this.say('harvest run action unavailable while harvest is OFF; select Dispatcher and press h')
      await this.renderOnce()
      return
    }
    if (state.pendingCommands.some((command) => command.command === 'resume')) {
      this.say('harvest run: resume acknowledgement pending')
      await this.renderOnce()
      return
    }
    if (projected.action === undefined) {
      this.say('harvest run has no available action')
      await this.renderOnce()
      return
    }

    await applyHarvestRunControl({
      store,
      repo,
      user: buildControlUser(this.opts.env),
      run: projected.run,
    })
    const selectedRun = state.runs.find((run) => run.run === projected.run)
    this.say(
      projected.action === 'resume'
        ? 'harvest: error resume requested'
        : selectedRun?.recoveryExhaustion !== undefined
          ? 'harvest: exhausted recovery attention acknowledgement requested'
          : 'harvest: escalation acknowledgement requested',
    )
    await this.renderOnce()
  }

  private clearResumePrompt(slug: string): void {
    if (this.resumePrompt?.slug !== slug) return
    this.resumePrompt = undefined
    this.syncModelControls()
    this.paint()
  }

  /** Submit the prompt through the shared build-control service. Empty input
   * is a retry; nonempty input is authoritative guidance. */
  private async submitResume(prompt: ResumePrompt): Promise<void> {
    let result: BuildControlResult
    try {
      result = await controlBuild({
        store: this.wiring.store,
        ticketSource: async () => this.wiring.tickets,
        repo: this.repoIdentity,
        slug: prompt.slug,
        env: this.opts.env,
        action: {
          kind: 'answer',
          text: prompt.value,
          escalationIds: prompt.escalationIds,
        },
      })
    } catch (error) {
      if (error instanceof BuildControlError) {
        this.clearResumePrompt(prompt.slug)
      }
      if (await this.ignoreControlError('resume', error)) return
      throw error
    }
    if (result.kind !== 'answered') {
      throw new Error('build-control returned an invalid answer result')
    }

    this.clearResumePrompt(prompt.slug)
    this.say(
      `build ${prompt.slug}: blocked resume requested${
        result.resolution === 'guidance' ? ' with guidance' : ' without feedback'
      }`,
    )
    await this.renderOnce()
  }

  private async toggleAutoMerge(kind: 'hold' | 'land' = 'land'): Promise<void> {
    const slug = this.selectedBuildSlug('auto-merge')
    if (slug === undefined) return

    let result: BuildControlResult
    try {
      result = await controlBuild({
        store: this.wiring.store,
        ticketSource: async () => this.wiring.tickets,
        rejectedState: async () => ticketLifecycle(this.currentConfig().config.tickets).rejected,
        repo: this.repoIdentity,
        slug,
        env: this.opts.env,
        action: { kind },
      })
    } catch (error) {
      if (await this.ignoreControlError('action', error)) return
      throw error
    }
    if (result.kind !== 'command' || (result.command !== 'land' && result.command !== 'hold')) {
      throw new Error('build-control returned an invalid auto-merge toggle result')
    }
    this.say(
      `build ${slug}: merge ${result.command === 'hold' ? 'hold requested' : 'consent requested'}`,
    )
    await this.renderOnce()
  }

  private moveDetailSession(delta: number): void {
    if (this.view?.kind !== 'detail') return
    const build = this.model?.builds.find((candidate) => candidate.slug === this.view!.slug)
    const sessions = build?.sessions ?? []
    if (sessions.length === 0) return
    const current = sessions.findIndex((session) => session.id === this.view!.sessionId)
    const index = Math.max(0, Math.min(sessions.length - 1, (current < 0 ? 0 : current) + delta))
    const next = { ...this.view, sessionId: sessions[index]!.id }
    const terminal = this.opts.terminal
    const nextModel = this.model === undefined ? undefined : { ...this.model, view: next }
    this.view = {
      ...next,
      scroll:
        terminal === undefined || nextModel === undefined
          ? 0
          : revealDetailFocus(
              nextModel,
              dashboardContentWidth(terminal.columns),
              paintableRows(terminal.rows),
              'session',
              next.scroll,
            ),
    }
    this.syncModelControls()
    this.paint()
  }

  private detailMessage(
    view: Extract<DashboardView, { kind: 'detail' }>,
    message: string,
    messageWhileSessionOpen?: string,
  ): Extract<DashboardView, { kind: 'detail' }> {
    const { message: _priorMessage, messageWhileSessionOpen: _priorFence, ...stable } = view
    const next = {
      ...stable,
      message,
      ...(messageWhileSessionOpen !== undefined ? { messageWhileSessionOpen } : {}),
    }
    const terminal = this.opts.terminal
    const nextModel = this.model === undefined ? undefined : { ...this.model, view: next }
    return {
      ...next,
      scroll:
        terminal === undefined || nextModel === undefined
          ? 0
          : revealDetailFocus(
              nextModel,
              dashboardContentWidth(terminal.columns),
              paintableRows(terminal.rows),
              'message',
              next.scroll,
            ),
    }
  }

  private async openSelected(): Promise<void> {
    if (this.view === undefined) {
      if (this.selection?.kind !== 'build') return
      const selectedSlug = this.selection.slug
      const build = this.model?.builds.find((candidate) => candidate.slug === selectedSlug)
      if (build === undefined) return
      this.view = {
        kind: 'detail',
        slug: build.slug,
        scroll: 0,
        ...(build.sessions?.[0] !== undefined ? { sessionId: build.sessions[0].id } : {}),
      }
      this.syncModelControls()
      this.paint()
      return
    }
    if (this.view.kind === 'transcript' || this.view.kind === 'session') return

    const captured = this.view
    const build = this.model?.builds.find((candidate) => candidate.slug === captured.slug)
    const session = build?.sessions?.find((candidate) => candidate.id === captured.sessionId)
    if (session === undefined) {
      this.view = this.detailMessage(captured, 'No session is selected.')
      this.syncModelControls()
      this.paint()
      return
    }
    // The stream branch outranks every transcript outcome: a session with a
    // stream — open or closed — opens the read-only live view. Sessions
    // without a stream fall through to the existing branches unchanged.
    if (session.stream !== undefined) {
      this.view = {
        kind: 'session',
        slug: captured.slug,
        sessionId: session.id,
        stream: session.stream,
        status: session.streamStatus,
        source: { kind: 'parts', parts: [], lastSeq: 0 },
        follow: true,
        scroll: 0,
      }
      this.sessionFeed = new SessionStreamFeed(this.presentationStore, captured.slug)
      this.syncModelControls()
      this.paint()
      // Kick the first read immediately rather than waiting one interval.
      this.pollSessionFeed()
      return
    }
    if (session.status === 'open') {
      this.view = this.detailMessage(
        captured,
        'Transcript unavailable while this session is still open.',
        session.id,
      )
      this.syncModelControls()
      this.paint()
      return
    }
    if (session.status === 'reclaimed') {
      this.view = this.detailMessage(
        captured,
        'This session was reclaimed by a recovering runner; transcript unavailable.',
      )
      this.syncModelControls()
      this.paint()
      return
    }
    if (session.transcript === undefined) {
      this.view = this.detailMessage(captured, 'This session ended without a transcript deposit.')
      this.syncModelControls()
      this.paint()
      return
    }

    const ref = session.transcript
    try {
      const artifact = await this.wiring.store.getArtifact(captured.slug, ref.kind, ref.rev)
      // Reads race polling, terminalization, and Escape. Apply only to the exact
      // detail/session that initiated the pinned read.
      if (
        this.view?.kind !== 'detail' ||
        this.view.slug !== captured.slug ||
        this.view.sessionId !== session.id
      ) {
        return
      }
      if (artifact === null) {
        this.view = this.detailMessage(
          captured,
          `Transcript ${ref.kind}@${ref.rev} is not retrievable.`,
        )
      } else {
        this.view = {
          kind: 'transcript',
          slug: captured.slug,
          sessionId: session.id,
          transcript: parseTranscript(new TextDecoder().decode(artifact.content)),
          scroll: 0,
        }
      }
    } catch (error) {
      if (
        this.view?.kind === 'detail' &&
        this.view.slug === captured.slug &&
        this.view.sessionId === session.id
      ) {
        this.view = this.detailMessage(
          captured,
          `Transcript read failed: ${error instanceof Error ? error.message : String(error)}`,
        )
      }
    }
    this.syncModelControls()
    this.paint()
  }

  private leaveView(): void {
    if (this.view?.kind === 'session') {
      this.sessionFeed = undefined
      this.view = {
        kind: 'detail',
        slug: this.view.slug,
        sessionId: this.view.sessionId,
        scroll: 0,
      }
    } else if (this.view?.kind === 'transcript') {
      this.view = {
        kind: 'detail',
        slug: this.view.slug,
        sessionId: this.view.sessionId,
        scroll: 0,
      }
    } else if (this.view?.kind === 'detail') {
      this.view = undefined
    } else {
      return
    }
    this.syncModelControls()
    this.paint()
  }

  private async handleAction(action: DashboardAction): Promise<void> {
    if (typeof action !== 'string') {
      await this.controlHarvestRun(action.run)
      return
    }
    switch (action) {
      case 'up':
        this.moveSelection(-1)
        return
      case 'down':
        this.moveSelection(1)
        return
      case 'left':
        this.moveDetailSession(-1)
        return
      case 'right':
        this.moveDetailSession(1)
        return
      case 'enter':
        await this.openSelected()
        return
      case 'intake':
        await this.toggleIntake()
        return
      case 'pause':
        await this.dashboardPause()
        return
      case 'resume':
        await this.dashboardResume()
        return
      case 'bulk-pause':
        await this.bulkControl('pause')
        return
      case 'bulk-resume':
        await this.bulkControl('resume')
        return
      case 'hold':
        await this.toggleAutoMerge('hold')
        return
      case 'auto-merge':
        await this.toggleAutoMerge()
        return
      case 'discard':
        await this.discardSelected()
        return
      case 'abort-confirm':
        await this.abortConfirmed()
        return
      case 'harvest-gate':
        await this.toggleHarvestGate()
        return
    }
  }

  private queueAction(action: DashboardAction): void {
    void this.serialize(() => interactionRead(() => this.handleAction(action))).catch(
      (error: unknown) => {
        const name = typeof action === 'string' ? action : action.kind
        this.warn(
          `dashboard ${name} action failed: ${error instanceof Error ? error.message : String(error)}`,
        )
      },
    )
  }

  /** Modal edits are synchronous and never enter the dispatcher operation
   * queue. Only Enter serializes a store write, so polling/ticks continue while
   * an operator thinks and types. */
  private handleResumeInput(input: TerminalInputEvent): void {
    const prompt = this.resumePrompt
    if (prompt === undefined || this.resumeSubmitting) return
    const edit = (next: { value: string; cursor: number }): void => {
      this.resumePrompt = { ...prompt, ...next }
      this.syncModelControls()
      this.paint()
    }
    const move = (motion: ComposerMotion): void => {
      this.resumePrompt = { ...prompt, cursor: moveCursor(prompt.value, prompt.cursor, motion) }
      this.syncModelControls()
      this.paint()
    }
    switch (input.type) {
      // A paste is one insertion, not a burst of keystrokes: no part of it can
      // be interpreted as submit, and none of it is dropped.
      case 'text':
      case 'paste':
        edit(insertText(prompt.value, prompt.cursor, input.text))
        return
      case 'newline':
        edit(insertText(prompt.value, prompt.cursor, '\n'))
        return
      case 'backspace':
        edit(deleteBefore(prompt.value, prompt.cursor))
        return
      case 'left':
      case 'right':
      case 'up':
      case 'down':
      case 'home':
      case 'end':
        // Up/Down move the CARET while the prompt is open; the dashboard's row
        // selection deliberately does not follow.
        move(input.type)
        return
      case 'escape':
        this.clearResumePrompt(prompt.slug)
        return
      case 'enter':
        this.resumeSubmitting = true
        void this.serialize(() => interactionRead(() => this.submitResume(prompt)))
          .catch((error: unknown) => {
            this.warn(
              `dashboard resume action failed: ${
                error instanceof Error ? error.message : String(error)
              }`,
            )
          })
          .finally(() => {
            this.resumeSubmitting = false
            this.syncModelControls()
            this.paint()
          })
        return
      case 'interrupt':
        return
    }
  }

  private onInput(input: TerminalInputEvent): void {
    this.refresh?.interaction()
    if (!this.acceptingKeys) return
    if (input.type === 'interrupt') {
      this.acceptingKeys = false
      this.inputStop.abort()
      return
    }
    if (this.resumePrompt !== undefined) {
      this.handleResumeInput(input)
      return
    }
    // The session view is strictly read-only: before the abort-confirmation
    // and enterLike branches can be reached, every key except Up/Down (scroll)
    // and Escape (back) returns without queueing any action. No key handled in
    // the session view can append an event or open the abort confirmation.
    if (this.view?.kind === 'session') {
      if (input.type === 'up' || input.type === 'down') {
        this.moveSelection(input.type === 'up' ? -1 : 1)
      } else if (input.type === 'escape') {
        this.leaveView()
      }
      return
    }
    // Outside the resume prompt `newline` is handled identically to `enter`.
    // That is the structural mitigation for splitting CR from LF: only the
    // composer can tell the two apart, so a terminal that reports Return as LF
    // cannot make Enter stop working anywhere else.
    const enterLike = input.type === 'enter' || input.type === 'newline'
    if (this.abortConfirmation !== undefined) {
      if (enterLike) this.queueAction('abort-confirm')
      else if (input.type === 'escape') {
        this.abortConfirmation = undefined
        this.syncModelControls()
        this.paint()
      }
      return
    }

    if (
      input.type === 'up' ||
      input.type === 'down' ||
      input.type === 'left' ||
      input.type === 'right'
    ) {
      this.queueAction(input.type)
      return
    }
    if (enterLike) {
      this.queueAction('enter')
      return
    }
    if (input.type === 'escape') {
      this.leaveView()
      return
    }
    // A stray paste outside the prompt is a no-op, not a burst of command keys;
    // directional motions were routed above.
    if (input.type !== 'text') return
    switch (input.text.toLowerCase()) {
      case 'o':
        this.queueAction('hold')
        return
      case 'l':
        // Defense in depth: the session-view gate above already returns for a
        // session view, and the transcript guard below predates it.
        if (this.view?.kind !== 'transcript') {
          this.queueAction('auto-merge')
        }
        return
      case 'i':
        if (this.view === undefined && this.selection?.kind === 'global') this.queueAction('intake')
        return
      case 'p':
        if (this.view === undefined && this.selection?.kind === 'global') {
          this.queueAction('bulk-pause')
          return
        }
        if (this.view === undefined && this.selection?.kind === 'harvest') {
          this.queueAction({ kind: 'harvest-run', run: this.model?.harvest?.run })
          return
        }
        if (dashboardBuildControl(this.selectedDashboardBuild()?.status ?? 'queued')?.key === 'p') {
          this.queueAction('pause')
        }
        return
      case 'r':
        if (this.view === undefined && this.selection?.kind === 'global') {
          this.queueAction('bulk-resume')
          return
        }
        if (dashboardBuildControl(this.selectedDashboardBuild()?.status ?? 'queued')?.key === 'r') {
          this.queueAction('resume')
        }
        return
      case 'd': {
        const slug =
          this.view?.slug ?? (this.selection?.kind === 'build' ? this.selection.slug : undefined)
        const build = this.model?.builds.find((candidate) => candidate.slug === slug)
        if (build?.status === 'queued') this.queueAction('discard')
        return
      }
      case 'a': {
        // Same defense as `m`: the session-view gate above already made this
        // unreachable from a session view, so the abort confirmation can never
        // open from one.
        if (this.view?.kind === 'transcript') return
        const slug =
          this.view?.slug ?? (this.selection?.kind === 'build' ? this.selection.slug : undefined)
        const build = this.model?.builds.find((candidate) => candidate.slug === slug)
        if (build === undefined || build.status === 'aborting' || build.status === 'cleaning') {
          return
        }
        this.abortConfirmation = { slug: build.slug }
        this.syncModelControls()
        this.paint()
        return
      }
      case 'h':
        if (this.view === undefined && this.selection?.kind === 'global')
          this.queueAction('harvest-gate')
        return
      default:
        return
    }
  }

  private startInput(): void {
    if (!this.dashboard || this.opts.input === undefined) return
    this.acceptingKeys = true
    this.cleanupInput = this.opts.input.start((input) => this.onInput(input), {
      onListening: () => this.keyboard?.query(),
      onKeyboardFlags: (flags) => this.keyboard?.reported(flags),
      onDeviceAttributes: () => this.keyboard?.deviceAttributes(),
      onFocus: (focused) => {
        if (this.opts.once !== true) this.refresh?.focus(focused)
      },
      onInteraction: () => this.refresh?.interaction(),
      onSuspend: () => this.suspension?.suspend(),
    })
  }

  private stopInput(): void {
    this.acceptingKeys = false
    const cleanup = this.cleanupInput
    this.cleanupInput = undefined
    cleanup?.()
  }

  /** Start one repository workflow without blocking the dispatcher tick.
   * Process-local tracking prevents redundant contenders and lets `--once`
   * drain it; the repository lease excludes other dispatch processes.
   * With a provider `harvestExecution` capability the same workflow is
   * launched in a disposable guest environment instead: still fire-and-forget
   * within the tick and single-flight, and still drained by `--once` (the
   * existing drain semantics), so one invocation reaches a durable boundary.
   * Watch teardown detaches the local wait — the guest keeps running and a
   * later invocation settles the execution from the Store plus provider
   * liveness. */
  private launchHarvest(): void {
    // Do not even start a second local contender while one is active. A second
    // dispatch process is independently excluded by the repository lease.
    if (this.stopped || this.harvestInFlight !== undefined || this.missingAccounts().length) return

    // Hosted pre-launch is joined by teardown: the window opens here,
    // synchronously, before the first await of the continuation.
    const hosted =
      this.wiring.workspaces.harvestExecution !== undefined
        ? {
            prelaunch: Promise.withResolvers<void>(),
            fence: new HostedHarvestFence(),
            shutdown: this.localHarvestShutdown.signal,
          }
        : undefined
    if (hosted !== undefined) {
      this.hostedHarvestPrelaunch = hosted.prelaunch.promise
      this.hostedHarvestFence = hosted.fence
    }
    let tracked: Promise<void>
    tracked = this.launchHarvestIfNeeded(hosted)
      .catch((error: unknown) => {
        if (isRepositoryAuthorityLapse(error)) return
        if (this.stopped || this.localHarvestShutdown.signal.aborted)
          this.localHarvestFailure = error
        // The gate may read the backing store after tick work dirties the view.
        // Contain that failure too, without relying on another store write.
        if (!this.stopped) {
          this.warn(
            `harvest launch failed: ${error instanceof Error ? error.message : String(error)}`,
          )
        }
      })
      .finally(() => {
        this.inFlight.delete(tracked)
        if (this.harvestInFlight === tracked) this.harvestInFlight = undefined
        if (hosted !== undefined) {
          hosted.prelaunch.resolve()
          if (this.hostedHarvestPrelaunch === hosted.prelaunch.promise)
            this.hostedHarvestPrelaunch = undefined
          if (this.hostedHarvestFence === hosted.fence) this.hostedHarvestFence = undefined
        }
      })
    this.harvestInFlight = tracked
    this.inFlight.add(tracked)
  }

  private async launchHarvestIfNeeded(hostedLaunch?: {
    prelaunch: { resolve: () => void }
    fence: HostedHarvestFence
    shutdown: AbortSignal
  }): Promise<void> {
    const state = this.repoView.repositoryFacts().harvest
    const control = decideHarvestControl(state, this.maxHarvestRecoveryAttempts)
    if (control.kind === 'park') return
    if (control.kind === 'proceed' && actionableHarvestRun(state) === undefined) {
      const pressure = evaluateHarvestPressureFromDigests({
        digests: await this.repoView.getRepoBuildDigests(this.repoIdentity),
        harvestEvents: state,
        policy: this.currentConfig().config.policy,
      })
      if (pressure.trigger === undefined) return
    }
    if (this.stopped || hostedLaunch?.shutdown.aborted === true) return
    const hosted = this.wiring.workspaces.harvestExecution
    if (hosted !== undefined && hostedLaunch !== undefined) {
      const execution = `${this.host}-harvest-${this.wiring.ids('inst')}`
      this.hostedHarvestExecutions.add(execution)
      try {
        await this.launchHostedHarvest(hosted, execution, hostedLaunch)
      } finally {
        this.hostedHarvestExecutions.delete(execution)
      }
      return
    }

    const { store, tickets, runtimes, ids, uuids, clock, storeRef, token } = this.wiring
    const fetchFn = this.wiring.budgetSeams?.fetchFn
    const harvestDeps = {
      shutdownSignal: AbortSignal.any([
        this.localHarvestShutdown.signal,
        this.inputStop.signal,
        ...(this.opts.signal ? [this.opts.signal] : []),
      ]),
      shutdownCause: (): 'cutover' | 'shutdown' => (this.cutoverRequested ? 'cutover' : 'shutdown'),
      store,
      tickets,
      config: this.currentConfig().config,
      getConfig: () => this.currentConfig().config,
      runtimes,
      repo: this.repoIdentity,
      workspacePath: this.opts.targetRepo,
      ids,
      uuids,
      clock,
      instance: `${this.host}-harvest-${ids('inst')}`,
      ...(fetchFn !== undefined ? { fetchFn } : {}),
      ...(this.repoLeaseHolder !== undefined ? { leaseHolder: this.repoLeaseHolder } : {}),
      holdsAuthority: () => this.holdsRepoAuthority(),
      sessionEnv: {
        AB_STORE: storeRef,
      },
      opts: {
        maxRecoveryAttempts: this.maxHarvestRecoveryAttempts,
        // Harvest renews this loop's lease; it must never rewrite its TTL.
        ...(this.heldLease !== undefined ? { leaseTtlMs: this.heldLease.ttlMs } : {}),
      },
    }

    await (async () => {
      const ticketUrl =
        harvestDeps.config.tickets.source === 'hosted'
          ? (harvestDeps.config.tickets.url ?? (/^https?:/i.test(storeRef) ? storeRef : undefined))
          : undefined
      if (ticketUrl && ticketUrl.replace(/\/+$/, '') !== storeRef.replace(/\/+$/, '')) {
        const ticketToken = projectToken(ticketUrl, this.repoIdentity, {
          ...this.opts.env,
          AB_TOKEN: undefined,
        })
        if (!ticketToken)
          throw new Error('Independent hosted harvest requires a ticket-service project credential')
        const issued = await issueTicketGrant(
          ticketUrl,
          ticketToken,
          this.repoIdentity,
          harvestDeps.instance,
          'runner',
          fetchFn,
        )
        let remoteRunnerStore: RemoteBuildStore | undefined
        let preparedRun: { run: string } | undefined
        let buildScoped: string | undefined
        let renew: ReturnType<typeof setInterval> | undefined
        try {
          if (/^https?:/i.test(storeRef)) {
            const prepared = await new HarvestRunner(harvestDeps).run(true)
            if (prepared.outcome !== 'prepared') {
              return prepared
            }
            preparedRun = { run: prepared.run }
            this.requireRepoAuthority()
            await this.repoView.appendRepo(this.repoIdentity, {
              actor: DISPATCHER,
              type: 'harvest.execution.authorized',
              payload: {
                execution: harvestDeps.instance,
                run: prepared.run,
                launch: prepared.launch,
                leaseHolder: this.repoLeaseHolder ?? harvestDeps.instance,
              },
            })
            buildScoped = await (this.wiring.credentialIssuer ?? delegateCredential)(
              storeRef,
              token,
              {
                kind: 'harvest-runner',
                execution: harvestDeps.instance,
                repo: this.repoIdentity,
                id: prepared.run,
                leaseHolder: this.repoLeaseHolder ?? harvestDeps.instance,
              },
              fetchFn,
            )
            remoteRunnerStore = new RemoteBuildStore({
              url: storeRef,
              token: buildScoped,
              ...(fetchFn !== undefined ? { fetchFn } : {}),
              // Its ending append and close run after the runner returns.
              caller: harvestRunnerCaller(prepared.run, harvestDeps.instance),
            })
          }
          const sessionEnv = {
            ...harvestDeps.sessionEnv,
            ...(buildScoped ? { AB_TOKEN: buildScoped } : {}),
            AB_TICKET_URL: ticketUrl,
            AB_TICKET_TOKEN: issued.token,
          }
          let renewalFailure: unknown
          renew = setInterval(() => {
            void ticketGrantRequest(
              ticketUrl,
              issued.token,
              { action: 'renew', repo: this.repoIdentity, id: issued.grant.id },
              fetchFn,
            ).catch((error) => {
              renewalFailure = error
            })
          }, 60_000)
          const runnerTickets = await createTicketSource(
            harvestDeps.config.tickets,
            { ...this.opts.env, ...sessionEnv, AB_TOKEN: undefined },
            this.opts.targetRepo,
            undefined,
            this.wiring.plugins,
            {
              ...(this.opts.repository !== undefined ? { repository: this.repoIdentity } : {}),
              ...this.wiring.budgetSeams,
            },
          )
          const result = await new HarvestRunner({
            ...harvestDeps,
            ...(remoteRunnerStore ? { store: remoteRunnerStore } : {}),
            ...(preparedRun ? { preparedRun } : {}),
            tickets: runnerTickets,
            sessionEnv,
          }).run()
          if (renewalFailure) throw renewalFailure
          return result
        } finally {
          if (renew) clearInterval(renew)
          try {
            if (remoteRunnerStore && preparedRun) {
              await remoteRunnerStore.appendRepo(this.repoIdentity, {
                actor: DISPATCHER,
                type: 'harvest.execution.ended',
                payload: { execution: harvestDeps.instance, run: preparedRun.run },
              })
              await remoteRunnerStore.close()
            }
          } finally {
            // Revocation is compensation, not new work: it keeps global fetch
            // and its own 15 s bound so a work-deadline stop still releases
            // the grant rather than leaving it to expiry.
            await ticketGrantRequest(ticketUrl, ticketToken, {
              action: 'revoke',
              repo: this.repoIdentity,
              id: issued.grant.id,
            })
          }
        }
      }
      if (!/^https?:/i.test(storeRef)) return new HarvestRunner(harvestDeps).run()
      const prepared = await new HarvestRunner(harvestDeps).run(true)
      if (prepared.outcome !== 'prepared') return prepared
      this.requireRepoAuthority()
      await this.repoView.appendRepo(this.repoIdentity, {
        actor: DISPATCHER,
        type: 'harvest.execution.authorized',
        payload: {
          execution: harvestDeps.instance,
          run: prepared.run,
          launch: prepared.launch,
          leaseHolder: this.repoLeaseHolder ?? harvestDeps.instance,
        },
      })
      const scoped = await (this.wiring.credentialIssuer ?? delegateCredential)(
        storeRef,
        token,
        {
          kind: 'harvest-runner',
          execution: harvestDeps.instance,
          repo: this.repoIdentity,
          id: prepared.run,
          leaseHolder: this.repoLeaseHolder ?? harvestDeps.instance,
        },
        fetchFn,
      )
      const runnerStore = new RemoteBuildStore({
        url: storeRef,
        token: scoped,
        ...(fetchFn !== undefined ? { fetchFn } : {}),
        // Its ending append and close run after the runner returns.
        caller: harvestRunnerCaller(prepared.run, harvestDeps.instance),
      })
      try {
        const runnerTickets =
          harvestDeps.config.tickets.source === 'hosted'
            ? await createTicketSource(
                harvestDeps.config.tickets,
                {
                  ...this.opts.env,
                  AB_STORE: storeRef,
                  AB_TOKEN: scoped,
                  AB_HARVEST: prepared.run,
                },
                this.opts.targetRepo,
                resolveRepoStatePaths({
                  repo: this.repoIdentity,
                  checkout: this.opts.targetRepo,
                  storeRef,
                }).localStateRoot,
                this.wiring.plugins,
                {
                  ...(this.opts.repository !== undefined ? { repository: this.repoIdentity } : {}),
                  ...this.wiring.budgetSeams,
                },
              )
            : harvestDeps.tickets
        return await new HarvestRunner({
          ...harvestDeps,
          store: runnerStore,
          tickets: runnerTickets,
          preparedRun: { run: prepared.run },
          sessionEnv: { AB_STORE: storeRef, AB_TOKEN: scoped },
        }).run()
      } finally {
        await runnerStore.appendRepo(this.repoIdentity, {
          actor: DISPATCHER,
          type: 'harvest.execution.ended',
          payload: { execution: harvestDeps.instance, run: prepared.run },
        })
        await runnerStore.close()
      }
    })()
      .then((result) => {
        this.recordHarvestResult(result)
        if (
          !this.stopped &&
          (result.outcome === 'completed' ||
            result.outcome === 'escalated' ||
            result.outcome === 'failed')
        ) {
          const line = `harvest ${result.run} ${result.outcome}`
          if (result.outcome === 'failed') this.failureNotice(line)
          else this.say(line)
        }
      })
      .catch(async (error: unknown) => {
        if (this.stopped || this.localHarvestShutdown.signal.aborted) {
          this.localHarvestFailure = error
          return
        }
        // Nothing started without authority; a later tick retries.
        if (isRepositoryAuthorityLapse(error)) return
        this.pendingHarvest.harvestFailed += 1
        await this.appendStatus({
          actor: DISPATCHER,
          type: 'dispatcher.harvest-runner-failed',
          payload: {
            run: this.runId,
            error: error instanceof Error ? error.message : String(error),
          },
        })
        if (!this.stopped) {
          this.warn(
            `harvest runner failed: ${error instanceof Error ? error.message : String(error)}`,
          )
        }
      })
  }

  /** Hosted harvest lifecycle: threshold gate → provision + launch in the
   * guest → durable execution identity → supervise → classify from the
   * journal → release the environment → durable close. Fire-and-forget by
   * contract: provisioning takes minutes and must never stall a tick; the
   * single-flight guard covers the whole span. Every failure is contained
   * and retried on a later threshold tick. */
  private async prepareHarvest(instance: string): Promise<HarvestRunnerResult> {
    return new HarvestRunner({
      store: this.wiring.store,
      tickets: this.wiring.tickets,
      config: this.currentConfig().config,
      getConfig: () => this.currentConfig().config,
      runtimes: this.wiring.runtimes,
      repo: this.repoIdentity,
      workspacePath: this.opts.targetRepo,
      ids: this.wiring.ids,
      uuids: this.wiring.uuids,
      clock: this.wiring.clock,
      instance,
      ...(this.repoLeaseHolder ? { leaseHolder: this.repoLeaseHolder } : {}),
      holdsAuthority: () => this.holdsRepoAuthority(),
      opts: {
        maxRecoveryAttempts: this.maxHarvestRecoveryAttempts,
        ...(this.heldLease !== undefined ? { leaseTtlMs: this.heldLease.ttlMs } : {}),
      },
    }).run(true)
  }

  private async launchHostedHarvest(
    harvestExecution: HarvestExecution,
    execution: string,
    launch: {
      prelaunch: { resolve: () => void }
      fence: HostedHarvestFence
      shutdown: AbortSignal
    },
  ): Promise<void> {
    const { store, storeRef } = this.wiring
    const repo = this.repoIdentity
    const { fence, shutdown } = launch
    // Teardown requested (or the lease already released): stop at the next
    // boundary, quietly — nothing started, like an authority lapse.
    const cancelled = (): boolean => this.stopped || shutdown.aborted || !fence.open
    let handle: BuildExecutionHandle | undefined
    let startedSeq: number | undefined
    let ticketAuthority: { url: string; token: string; id: string } | undefined
    let renewTickets: ReturnType<typeof setInterval> | undefined
    // Shared with `stopHostedHarvest` through the `hostedHarvest` entry: a
    // detach must stay observable to the completion chain even after the
    // entry is cleared, or the chain would classify and reap a live guest.
    const detached = { value: false }
    try {
      if (cancelled()) return
      // Threshold gate before any provisioning — with resume precedence. The
      // runner's real check runs in the guest after a full provisioning
      // chain, and its order is resume-first, pressure-second: it settles
      // control and resumes an actionable/open run before any pressure
      // check. The host gate replicates that order, or an interrupted run
      // whose unclaimed pressure reads below threshold would never
      // re-provision (durable recovery). Only the no-open-run case pays for
      // the pure Store-read pressure check; the guest rescans authoritatively
      // once provisioned, so a threshold crossing between gate and guest scan
      // is never suppressed by this check.
      // The view's bounded subset (AUT-489): the harvest control decision
      // reduces durable types only. Take the journal delta first — guests and
      // other dispatchers write harvest facts between ticks.
      await this.repoView.refreshJournal()
      if (cancelled()) return
      const events = this.repoView.repositoryFacts().harvest
      const state = events
      const control = decideHarvestControl(state, this.maxHarvestRecoveryAttempts)
      const resumePending =
        actionableHarvestRun(state) !== undefined ||
        state.pendingCommands.length > 0 ||
        control.kind === 'acknowledge' ||
        control.kind === 'request-recovery' ||
        control.kind === 'exhaust-recovery'
      if (!resumePending) {
        // Flat-cost gate (AUT-521): the journal read above plus one
        // repo-scoped digest batch read — no per-build history reads, so the
        // per-evaluation cost no longer grows with accumulated finished
        // builds. The guest rescans authoritatively once provisioned.
        const pressure = await evaluateHarvestPressureFromStore({
          store,
          repo,
          harvestEvents: events,
          policy: this.currentConfig().config.policy,
        })
        if (pressure.trigger === undefined) return
        if (cancelled()) return
      }

      if (cancelled()) return
      this.requireRepoAuthority()
      const prepared = await fence.run(() => this.prepareHarvest(execution))
      if (prepared.outcome !== 'prepared') return
      // An authorized-but-unstarted execution left by a cancellation here is
      // the same state a delegation failure leaves: the next authorization
      // replaces it and the open run resumes.
      if (cancelled()) return
      this.requireRepoAuthority()
      const leaseHolder = this.repoLeaseHolder ?? execution
      await fence.run(() =>
        this.repoView.appendRepo(repo, {
          actor: DISPATCHER,
          type: 'harvest.execution.authorized',
          payload: {
            execution,
            run: prepared.run,
            launch: prepared.launch,
            leaseHolder,
          },
        }),
      )
      const launchAuth = /^https?:/i.test(storeRef)
        ? {
            token: await fence.run(() =>
              (this.wiring.credentialIssuer ?? delegateCredential)(
                storeRef,
                this.wiring.token,
                {
                  kind: 'harvest-runner',
                  execution,
                  repo,
                  id: prepared.run,
                  leaseHolder,
                },
                this.wiring.budgetSeams?.fetchFn,
              ),
            ),
          }
        : undefined
      const ticketConfig = this.currentConfig().config.tickets
      if (
        ticketConfig.source === 'hosted' &&
        ticketConfig.url &&
        ticketConfig.url.replace(/\/+$/, '') !== storeRef.replace(/\/+$/, '')
      ) {
        const ticketToken = projectToken(ticketConfig.url, repo, {
          ...this.opts.env,
          AB_TOKEN: undefined,
        })
        if (!ticketToken || !launchAuth)
          throw new Error('Independent harvest requires scoped build and ticket credentials')
        const issued = await issueTicketGrant(
          ticketConfig.url,
          ticketToken,
          repo,
          execution,
          'runner',
          this.wiring.budgetSeams?.fetchFn,
        )
        ticketAuthority = { url: ticketConfig.url, token: issued.token, id: issued.grant.id }
        renewTickets = setInterval(() => {
          void ticketGrantRequest(
            ticketConfig.url!,
            issued.token,
            { action: 'renew', repo, id: issued.grant.id },
            this.wiring.budgetSeams?.fetchFn,
          ).catch(() => {
            // Expiry fails subsequent reads closed; the guest cannot regain project authority.
          })
        }, 60_000)
      }
      // The provider call stays unfenced so a guest that starts late can
      // still be torn down; no launch begins once teardown has started.
      if (cancelled()) return
      handle = await harvestExecution.start(
        {
          preparedRun: { run: prepared.run },
          storeRef,
          repo,
          instance: execution,
          baseBranch: this.currentConfig().config.baseBranch,
          ...(this.repoLeaseHolder !== undefined ? { leaseHolder: this.repoLeaseHolder } : {}),
        },
        launchAuth && ticketAuthority
          ? { ...launchAuth, tickets: { url: ticketAuthority.url, token: ticketAuthority.token } }
          : launchAuth,
      )
      const identity = handle.identity
      if (
        identity === undefined ||
        identity.provider === undefined ||
        identity.environmentId === undefined ||
        identity.commandId === undefined
      ) {
        throw new Error(
          'harvest execution launch returned no durable identity; refusing to supervise an unobservable execution',
        )
      }
      this.hostedHarvest = { execution, handle, detached }
      const startedPayload = {
        execution,
        provider: identity.provider,
        environmentId: identity.environmentId,
        ...(identity.sessionId !== undefined ? { sessionId: identity.sessionId } : {}),
        commandId: identity.commandId,
      }
      const started = await fence.run(() =>
        this.repoView.appendRepo(repo, {
          actor: DISPATCHER,
          type: 'harvest.execution.started',
          payload: startedPayload,
        }),
      )
      startedSeq = started.seq
      launch.prelaunch.resolve()

      await handle.completion
      if (detached.value) {
        // Teardown detached the local wait; the guest keeps running and the
        // execution stays open for durable settlement by a later invocation.
        // Releasing this invocation's lease does not fence the guest: its
        // authority is the execution's durable authorization.
        return
      }
      // The guest exit code carries no pipeline outcome: classify from the
      // repository journal, feed the same counters a local run reports, then
      // release the environment and journal the close with the snapshot
      // purge outcome. Releasing on every guest exit also covers parked runs
      // — a paused run resumes later in a fresh environment.
      const result = await this.classifyHostedHarvestOutcome(repo, startedSeq!)
      this.recordHarvestResult(result)
      if (
        !this.stopped &&
        (result.outcome === 'completed' ||
          result.outcome === 'escalated' ||
          result.outcome === 'failed')
      ) {
        const line = `harvest ${result.run} ${result.outcome}`
        if (result.outcome === 'failed') this.failureNotice(line)
        else this.say(line)
      }
      await this.releaseHostedHarvest(repo, execution, handle, fence)
    } catch (error) {
      // Launch or wait failure: best-effort release attempt, the existing
      // durable failure event + warn path, retried on a later threshold tick.
      // An unmarked leftover from a mid-provision death is deleted by the
      // next run's get-or-create; a marked-but-unlaunched one is reused.
      if (handle !== undefined) {
        try {
          await this.releaseHostedHarvest(repo, execution, handle, fence)
        } catch {
          // Left open: durable settlement re-proves and reaps it later.
        }
      }
      // Nothing started without authority, or the lease is already released
      // (closed fence): no repository write may follow; a later tick retries.
      if (isRepositoryAuthorityLapse(error) || !fence.open) return
      if (error instanceof MissingAccountCredentialsError) {
        await fence.run(() => this.dispatcher.holdForMissingAccounts(error))
        return
      }
      this.pendingHarvest.harvestFailed += 1
      await fence.run(() =>
        this.appendStatus({
          actor: DISPATCHER,
          type: 'dispatcher.harvest-runner-failed',
          payload: {
            run: this.runId,
            error: error instanceof Error ? error.message : String(error),
          },
        }),
      )
      if (!this.stopped) {
        this.warn(
          `harvest runner failed: ${error instanceof Error ? error.message : String(error)}`,
        )
      }
    } finally {
      if (renewTickets) clearInterval(renewTickets)
      // Compensation keeps global fetch and its own 15 s bound (see above).
      if (ticketAuthority && !detached.value)
        await ticketGrantRequest(ticketAuthority.url, ticketAuthority.token, {
          action: 'revoke',
          repo,
          id: ticketAuthority.id,
        })
      this.hostedHarvest = undefined
    }
  }

  /** Classify the outcome of one finished hosted execution from the
   * repository journal. */
  private async classifyHostedHarvestOutcome(
    repo: string,
    startedSeq: number,
  ): Promise<HarvestRunnerResult> {
    const { store } = this.wiring
    // Bounded subset (AUT-489): classifyHarvestOutcome reduces harvest facts
    // only. A guest wrote the facts through its own handle, so read the delta.
    await this.repoView.refreshJournal()
    const events = this.repoView.repositoryFacts()
    const record = await store.getRepo(repo)
    return classifyHarvestOutcome(events, {
      executionStartedSeq: startedSeq,
      adoptedHolder: this.repoLeaseHolder,
      leaseHolder: record?.lease?.holder,
      maxRecoveryAttempts: this.maxHarvestRecoveryAttempts,
    })
  }

  /** Release the disposable environment through the owning provider's reap
   * path and journal the close fact with the snapshot purge outcome. The
   * provider reap always runs; the journal append goes through the launch's
   * write fence, so it is refused once the repository lease is released. */
  private async releaseHostedHarvest(
    repo: string,
    execution: string,
    handle: BuildExecutionHandle,
    fence?: HostedHarvestFence,
  ): Promise<void> {
    const identity = handle.identity
    const environmentId = identity?.environmentId
    if (identity === undefined || environmentId === undefined) return
    const workspaceHandle: WorkspaceHandle = {
      provider: identity.provider,
      ref: environmentId,
      path: environmentId,
      branch: '',
    }
    const reap = await this.reapHostedWorkspace(workspaceHandle)
    const append = () =>
      this.repoView.appendRepo(repo, {
        actor: DISPATCHER,
        type: 'harvest.execution.released',
        payload: {
          execution,
          environmentId,
          snapshots: {
            outcome: reap.snapshots.outcome === 'unknown' ? 'unknown' : 'confirmed',
            ...(reap.snapshots.deleted !== undefined ? { deleted: reap.snapshots.deleted } : {}),
            ...(reap.snapshots.error !== undefined ? { error: reap.snapshots.error } : {}),
          },
        },
      })
    await (fence !== undefined ? fence.run(append) : append())
  }

  /** Reap through the provider's recovery capability when it reports the
   * snapshot purge outcome; fall back to plain release otherwise (the close
   * fact then carries an unconfirmed purge). */
  private async reapHostedWorkspace(handle: WorkspaceHandle): Promise<WorkspaceReapOutcome> {
    const provider = this.wiring.workspaces
    if (provider.name !== handle.provider) {
      const retired = this.wiring.retiredWorkspaces?.find(
        (candidate) => candidate.provider.name === handle.provider,
      )?.provider
      if (retired === undefined) throw new Error(`no provider owns harvest workspace ${handle.ref}`)
      if (retired.recovery !== undefined) return retired.recovery.reap(handle)
      await retired.release(handle)
    } else if (provider.recovery !== undefined) {
      return provider.recovery.reap(handle)
    } else {
      await provider.release(handle)
    }
    return {
      outcome: 'confirmed',
      snapshots: { outcome: 'unknown', error: 'provider did not report the snapshot purge' },
    }
  }

  /** Suspend local harvest and join its durable shutdown before lease release. */
  private async stopLocalHarvest(): Promise<void> {
    this.localHarvestShutdown.abort()
    if (this.wiring.workspaces.harvestExecution === undefined) await this.harvestInFlight
    if (this.localHarvestFailure !== undefined) throw this.localHarvestFailure
  }

  /** Stop hosted harvest before lease release: cancel any launch still
   * preparing (it stops at its next boundary), join it until its guest is
   * durably recorded or it ends without one, then detach the live wait — the
   * guest keeps running and a later invocation settles it. */
  private async stopHostedHarvest(): Promise<void> {
    this.localHarvestShutdown.abort()
    await this.hostedHarvestPrelaunch
    const entry = this.hostedHarvest
    if (entry === undefined) return
    entry.detached.value = true
    this.hostedHarvest = undefined
    try {
      await entry.handle.detach()
    } catch {
      // Detach is best-effort: an unresolvable wait still exits.
    }
  }

  private recordHarvestResult(result: HarvestRunnerResult): void {
    if ('launch' in result) {
      if (result.launch === 'started') this.pendingHarvest.harvestStarted += 1
      else this.pendingHarvest.harvestResumed += 1
    }
    if (result.outcome === 'completed') this.pendingHarvest.harvestCompleted += 1
    else if (result.outcome === 'escalated') {
      this.pendingHarvest.harvestEscalated += 1
    } else if (result.outcome === 'failed') {
      this.pendingHarvest.harvestFailed += 1
    }
  }

  private hasPendingHarvestResults(): boolean {
    return (
      this.pendingHarvest.harvestStarted > 0 ||
      this.pendingHarvest.harvestResumed > 0 ||
      this.pendingHarvest.harvestCompleted > 0 ||
      this.pendingHarvest.harvestEscalated > 0 ||
      this.pendingHarvest.harvestFailed > 0
    )
  }

  /** Publish one report from one Harvest snapshot. Acknowledgement subtracts
   * only that snapshot after the durable append, preserving outcomes that
   * settle while the Store write is in flight and retaining all counters when
   * publication fails. */
  private async publishTickReport(
    report: TickReport,
    settlementOnly = false,
  ): Promise<TickReport | undefined> {
    const snapshot = { ...this.pendingHarvest }
    if (
      settlementOnly &&
      snapshot.harvestStarted === 0 &&
      snapshot.harvestResumed === 0 &&
      snapshot.harvestCompleted === 0 &&
      snapshot.harvestEscalated === 0 &&
      snapshot.harvestFailed === 0
    ) {
      return undefined
    }

    const merged: TickReport = {
      ...report,
      harvestStarted: report.harvestStarted + snapshot.harvestStarted,
      harvestResumed: report.harvestResumed + snapshot.harvestResumed,
      harvestCompleted: report.harvestCompleted + snapshot.harvestCompleted,
      harvestEscalated: report.harvestEscalated + snapshot.harvestEscalated,
      harvestFailed: report.harvestFailed + snapshot.harvestFailed,
    }
    const {
      queued: _queued,
      janitorDiagnostics: _janitorDiagnostics,
      blockedDiagnostics: _blockedDiagnostics,
      ticketDiagnostics: _ticketDiagnostics,
      creationDiagnostics: _creationDiagnostics,
      dependencyDiagnostics: _dependencyDiagnostics,
      agentContextDiagnostics: _agentContextDiagnostics,
      deferredDiagnostics: _deferredDiagnostics,
      ...counters
    } = merged
    if (counters.places !== undefined) counters.places = boundPlaceRecords(counters.places)
    // The pass's janitor breakdown (#1481): display only, carried by the
    // completion the pass writes anyway, so it costs no write of its own.
    const janitor = settlementOnly ? undefined : this.dispatcher.janitorPassSummary()
    const recorded = { ...counters, ...(janitor !== undefined ? { janitor } : {}) }
    const completed = {
      actor: DISPATCHER,
      type: 'dispatcher.tick-completed' as const,
      payload: { run: this.runId, ...this.lastTickStatus, counters: recorded },
    }
    if (settlementOnly) {
      await this.appendStatus(completed)
    } else {
      const startedAt = this.tickStartedAt!
      const facts = this.repoView.repositoryFacts()
      const recent = facts.recentRuns.find(([run]) => run === this.runId)?.[1]
      const runFacts = recent?.start
        ? recent
        : (await readDispatcherRunFacts(this.repoView, this.repoIdentity, this.runId)).value
      const publish = shouldPublishTickFromFacts(merged, facts, runFacts, startedAt, {
        triage: this.lastTickStatus.triage,
      })
      const events: RepositoryEventWrite[] = publish
        ? [
            {
              actor: DISPATCHER,
              type: 'dispatcher.tick-started',
              payload: { run: this.runId, startedAt },
            },
            completed,
          ]
        : []
      let result = await this.finishTick({ outcome: 'completed', counters: recorded }, events)
      if (result === null && (await this.reconfirmRepoLease()))
        result = await this.finishTick({ outcome: 'completed', counters: recorded }, events)
      if (result === null) throw new Error('repository tick lease lost')
      this.tickStartedAt = undefined
    }

    this.pendingHarvest.harvestStarted -= snapshot.harvestStarted
    this.pendingHarvest.harvestResumed -= snapshot.harvestResumed
    this.pendingHarvest.harvestCompleted -= snapshot.harvestCompleted
    this.pendingHarvest.harvestEscalated -= snapshot.harvestEscalated
    this.pendingHarvest.harvestFailed -= snapshot.harvestFailed
    return merged
  }

  /** A remote finish can commit before its response is lost. Confirm that
   * exact tick through durable telemetry before acknowledging its counters;
   * never try to close an already committed boundary as a second failure. */
  private async finishTick(
    completion: RepoTickCompletion,
    events: RepositoryEventWrite[],
  ): Promise<RepoTickFinish | null> {
    try {
      // Closing a durable boundary must not depend on a subsequent view read.
      // The next operational tick refreshes the view before any decisions.
      return await this.wiring.store.finishRepoTick(
        this.repoIdentity,
        this.runId,
        completion,
        events,
      )
    } catch (error) {
      const observation = (await this.wiring.store.getRepo(this.repoIdentity).catch(() => null))
        ?.tick
      const finished = observation?.finished
      if (
        observation?.run !== this.runId ||
        observation.open ||
        finished?.run !== this.runId ||
        finished.startedAt !== this.tickStartedAt ||
        finished.outcome !== completion.outcome ||
        (finished.outcome === 'failed' &&
          completion.outcome === 'failed' &&
          finished.error !== completion.error) ||
        (finished.outcome === 'completed' &&
          completion.outcome === 'completed' &&
          Object.entries(completion.counters).some(
            ([key, value]) =>
              !isDeepStrictEqual(finished.counters[key as keyof typeof finished.counters], value),
          ))
      )
        throw error
      // Metadata confirms the exact committed boundary. The next operational
      // tick refreshes facts before making decisions.
      return { observation, events: [] }
    }
  }

  private pendingTickFailure:
    | { original: string; first: string; last: string; count: number }
    | undefined

  private ticketsPrepared = false

  /** The ticket source's deferred preparation, at the tick boundary until it
   * succeeds once. A transient failure is an ordinary tick failure (the next
   * tick retries it); any other failure is fatal to the run. */
  private async prepareTickets(): Promise<void> {
    if (this.ticketsPrepared) return
    const prepare = this.wiring.prepareTickets
    if (prepare !== undefined) {
      try {
        await prepare()
      } catch (error) {
        if (isTransientRemoteFailure(error)) throw error
        throw new FatalTicketPreparationError(error)
      }
    }
    this.ticketsPrepared = true
  }

  /** A tick stopped by a fenced effect is not a failed tick: publish no
   * `tick-failed`, abandon the open boundary (a successor's or our own next
   * `beginRepoTick` overwrites it), and resolve the lease. That either stops
   * this run as superseded or reclaims so the next tick runs normally. */
  private async settleAuthorityLapse(): Promise<void> {
    this.tickStartedAt = undefined
    await this.reconfirmRepoLease()
  }

  /** Reporting is diagnostic: its failure must never replace the operational error. */
  private async reportTickFailure(error: unknown): Promise<void> {
    const original = formatDispatcherError(error)
    this.warn(`tick failed: ${original}`)
    try {
      await this.publishTickFailure(error)
    } catch (publicationError) {
      const now = this.wiring.clock().toISOString()
      if (this.pendingTickFailure) {
        this.pendingTickFailure.last = now
        this.pendingTickFailure.count++
      } else {
        this.pendingTickFailure = { original, first: now, last: now, count: 1 }
      }
      // Never reuse an old boundary to close a later tick (or a peer's tick).
      this.tickStartedAt = undefined
      this.warn(`tick failure unreported: ${formatDispatcherError(publicationError)}`)
    }
  }

  private async flushPendingTickFailure(): Promise<void> {
    const pending = this.pendingTickFailure
    if (!pending) return
    try {
      await this.wiring.store.appendRepo(this.repoIdentity, {
        actor: DISPATCHER,
        type: 'dispatcher.tick-failed',
        payload: {
          run: this.runId,
          error:
            `Unreported tick failure window ${pending.first} through ${pending.last} ` +
            `(${pending.count} failures); original tick error: ${pending.original}`,
        },
      })
      this.pendingTickFailure = undefined
    } catch (error) {
      this.warn(`tick failure window still unreported: ${formatDispatcherError(error)}`)
    }
  }

  private async publishTickFailure(error: unknown): Promise<void> {
    const failed = {
      actor: DISPATCHER,
      type: 'dispatcher.tick-failed' as const,
      payload: { run: this.runId, error: formatDispatcherError(error) },
    }
    if (this.tickStartedAt === undefined) {
      await this.wiring.store.appendRepo(this.repoIdentity, failed)
      return
    }
    const completion: RepoTickCompletion = {
      outcome: 'failed',
      error: failed.payload.error,
      forgeRequests: this.dispatcher.failureForgeRequests(),
    }
    const events: RepositoryEventWrite[] = [
      {
        actor: DISPATCHER,
        type: 'dispatcher.tick-started',
        payload: { run: this.runId, startedAt: this.tickStartedAt },
      },
      failed,
    ]
    let result = await this.finishTick(completion, events)
    if (result === null && (await this.reconfirmRepoLease()))
      result = await this.finishTick(completion, events)
    if (result === null) return
    this.tickStartedAt = undefined
  }

  /** Settlement-only completions are serialized after operational ticks. Loop
   * so a result arriving during an awaited status append gets its own report. */
  private publishSettlementReports(): Promise<TickReport[]> {
    return this.serialize(async () => {
      if (this.superseded) return []
      const reports: TickReport[] = []
      while (this.hasPendingHarvestResults()) {
        const report = await this.publishTickReport(emptyTickReport(), true)
        if (report !== undefined) reports.push(report)
      }
      return reports
    })
  }

  private async matchingRunnerDiagnostic(slug: string, instance: string) {
    const metas = await this.wiring.store.listArtifacts(slug, BUILD_RUNNER_DIAGNOSTIC_ARTIFACT)
    for (const meta of metas.toReversed()) {
      if (meta.metadata.instance !== instance) continue
      const artifact = await this.wiring.store.getArtifact(slug, meta.kind, meta.revision)
      if (artifact === null) continue
      const diagnostic = parseDiagnostic(artifact)
      if (diagnostic?.instance === instance) return diagnostic
    }
    return null
  }

  private async settlePendingPublication(slug: string, reservation?: string): Promise<void> {
    // The guest appended through its own handle; settle against fresh state.
    await this.repoView.refreshBuild(slug)
    await sessionPublicationSettler({
      store: this.repoView,
      storeRef: this.wiring.storeRef,
      workspaces: this.wiring.workspaces,
      forge: this.wiring.forge,
      workspacePath: this.opts.targetRepo,
      checkoutless: this.opts.repository !== undefined,
      exec: this.exec,
      ids: this.wiring.ids,
      runId: this.runId,
      clock: this.wiring.clock,
    })(slug, reservation)
  }

  /** A parked publication is durable work for a later tick, not a failed guest. */
  private async settleEndedPublication(slug: string): Promise<void> {
    try {
      await this.settlePendingPublication(slug)
    } catch (error) {
      // A lapsed run publishes nothing; the successor settles from durable facts.
      // A deadline-deferred recovery parks the request for a later invocation.
      if (
        !(error instanceof ForgeRequestDeferred) &&
        !isRecoveryDeferred(error) &&
        !isRepositoryAuthorityLapse(error)
      )
        throw error
    }
  }

  private async recordInfrastructureFailure(input: {
    slug: string
    instance: string
    workspaceRef: string
    operation: 'provision' | 'start' | 'wait' | 'stop' | 'delete' | 'reconcile'
    error: unknown
    cleanupPending: boolean
    identity?: BuildExecutionHandle['identity']
  }): Promise<void> {
    // Work abandoned at a bounded invocation's deadline records no failure:
    // the write would be cancelled anyway, and the abort is not a failure.
    const work = this.opts.invocationBudget?.work
    if (work?.aborted && invocationSignal() === work) return
    if (await this.dispatcher.holdForMissingAccounts(input.error)) return
    // The failed executor may have appended through its own handle.
    await this.repoView.refreshBuild(input.slug)
    await appendInfrastructureFailure(
      { store: this.repoView, ids: this.wiring.ids },
      {
        slug: input.slug,
        events: (await readBuildFacts(this.repoView, input.slug)).value,
        maxAttempts: this.currentConfig().config.policy.maxInfrastructureAttempts,
        provider: input.identity?.provider ?? this.wiring.workspaces.name,
        workspaceRef: input.workspaceRef,
        instance: input.instance,
        ...(input.identity?.environmentId !== undefined
          ? { environmentId: input.identity.environmentId }
          : {}),
        ...(input.identity?.sessionId !== undefined ? { sessionId: input.identity.sessionId } : {}),
        operation: input.operation,
        error: input.error,
        cleanupPending: input.cleanupPending,
      },
    )
  }

  /** Start one workspace-adjacent executor without handing it workspace,
   * config, or outcome channels. Capacity and local single-flight remain
   * kernel decisions; the kernel reserves the durable execution lease before
   * launch and retains it until the executor has reaped its complete tree. */
  private async launchRunner(slug: string): Promise<LaunchRunnerResult> {
    if (this.missingAccounts().length) return 'already-active'
    if (!this.acceptingBuildLaunches || this.activeBuildRuns.has(slug)) return 'already-active'

    const reservation = Symbol(slug)
    const instance = `${this.host}-${slug}-${this.wiring.ids('inst')}`
    const active: ActiveBuildExecution = { reservation, instance, stopping: false }
    this.activeBuildRuns.set(slug, active)
    let leaseClaimed = false
    /** The claim was sent but not acknowledged: it may have committed. */
    let claimUnacknowledged = false
    let cutWorkspace: { provider: string; ref: string } | undefined
    /** Whether the owning provider can fence its workspace (stop a guest
     * that outlives this process). */
    let cutFenceable = false

    try {
      await this.publishBuildConfig(slug)
      claimUnacknowledged = true
      leaseClaimed = await this.repoView.claimLease(slug, instance, BUILD_EXECUTION_LEASE_TTL_MS)
      claimUnacknowledged = false
      if (!leaseClaimed) {
        this.activeBuildRuns.delete(slug)
        await this.appendStatus({
          actor: DISPATCHER,
          type: 'dispatcher.runner-settled',
          payload: { run: this.runId, slug, outcome: 'lease-held' },
        })
        this.failureNotice(`build ${slug} already held by another runner — skipped`)
        return 'already-active'
      }
      const workspace = (await readBuildFacts(this.repoView, slug)).value.workspace
      const workspaceRef = workspace?.ref
      const workspaceProvider = workspace?.provider
      if (workspaceRef === undefined) throw new Error(`build ${slug} has no open workspace`)
      // Execute through the runtime that owns the workspace: a build
      // provisioned before a provider switch still runs where it lives.
      const owning =
        workspaceProvider === undefined || workspaceProvider === this.wiring.workspaces.name
          ? {
              name: this.wiring.workspaces.name,
              execution: this.wiring.buildExecution,
              recovery: this.wiring.workspaces.recovery,
            }
          : (() => {
              const retired = this.wiring.retiredWorkspaces?.find(
                (runtime) => runtime.provider.name === workspaceProvider,
              )
              if (retired === undefined) {
                throw new Error(
                  `build ${slug} workspace ${workspaceRef} belongs to provider "${workspaceProvider}", which is no longer configured`,
                )
              }
              return {
                name: retired.provider.name,
                execution: retired.execution,
                recovery: retired.provider.recovery,
              }
            })()
      cutWorkspace = { provider: owning.name, ref: workspaceRef }
      cutFenceable = owning.recovery !== undefined
      // A prior publication acknowledgement may have been lost after its push
      // reached the durable branch. Reconcile that fact before a replacement
      // runner can rerun the phase and create a non-fast-forward successor.
      await this.settlePendingPublication(slug, instance)
      // Before the guest can run: every unsettled summary request above this
      // fence at completion was written by this execution.
      const launchFenceSeq = await readLaunchFence(this.repoView, slug)
      const launchAuth = /^https?:/i.test(this.wiring.storeRef)
        ? {
            token: await (this.wiring.credentialIssuer ?? delegateCredential)(
              this.wiring.storeRef,
              this.wiring.token,
              { kind: 'build-runner', id: slug },
              this.wiring.budgetSeams?.fetchFn,
            ),
          }
        : undefined
      // No launch starts after the work deadline (teardown's invariant).
      if (!this.acceptingBuildLaunches) throw new InvocationDeadlineError('work')
      active.startRequested = true
      const handle = await owning.execution.start(
        {
          slug,
          storeRef: this.wiring.storeRef,
          instance,
          workspaceRef,
        },
        launchAuth,
      )
      active.handle = handle
      const identity = handle.identity ?? {
        provider: owning.name,
        workspaceRef,
      }
      await this.repoView.append(slug, {
        actor: DISPATCHER,
        type: 'execution.started',
        payload: { ...identity, instance },
      })

      let tracked: Promise<void>
      tracked = handle.completion
        .then(
          async (exit) => {
            // A detached execution's guest keeps running: no `execution.ended`,
            // no lease release, no publication settlement — the next
            // supervisor settles the execution from the Store.
            if (active.detaching) return
            try {
              const request = (await readBuildFacts(this.repoView, slug)).value.state
                .drainingExecutions?.[instance]?.relaunch
              const relaunch = !active.stopping && exit.exitCode === 0 && !!request
              await endTerminalBuildSessions(this.repoView, slug, instance)
              await this.repoView.append(slug, {
                actor: DISPATCHER,
                type: 'execution.ended',
                payload: {
                  instance,
                  workspaceRef,
                  outcome: active.stopping ? 'stopped' : relaunch ? 'relaunch' : 'completed',
                  exitCode: exit.exitCode,
                },
              })
              if (active.stopping) return
              const diagnostic = await this.matchingRunnerDiagnostic(slug, instance)
              if (diagnostic?.outcome === 'lease-held') {
                await this.appendStatus({
                  actor: DISPATCHER,
                  type: 'dispatcher.runner-settled',
                  payload: { run: this.runId, slug, outcome: 'lease-held' },
                })
                this.failureNotice(`build ${slug} already held by another runner — skipped`)
                return
              }

              await this.repoView.refreshBuild(slug)
              const facts = (await readBuildFacts(this.repoView, slug)).value
              const state = facts.state
              if (diagnostic === null && exit.exitCode === 0) {
                if (!relaunch && summaryHandoffPending(facts, launchFenceSeq)) {
                  // The guest yielded only so this host can publish its summary.
                  await this.appendStatus({
                    actor: DISPATCHER,
                    type: 'dispatcher.summary-handoff',
                    payload: { run: this.runId, slug, status: state.status },
                  })
                  this.routineDiagnostic(`build ${slug} handed off its PR summary`)
                  return
                }
                await this.appendStatus({
                  actor: DISPATCHER,
                  type: 'dispatcher.runner-settled',
                  payload: {
                    run: this.runId,
                    slug,
                    outcome: relaunch ? 'relaunch' : 'parked',
                    status: state.status,
                  },
                })
                this.failureNotice(
                  relaunch
                    ? `build ${slug} relaunching on the accepted runtime`
                    : `build ${slug} parked (${state.status})`,
                )
                return
              }

              const detail =
                diagnostic?.error ??
                `child exited ${exit.exitCode ?? 'without status'}${exit.signal ? ` (${exit.signal})` : ''}`
              await this.appendStatus({
                actor: DISPATCHER,
                type: 'dispatcher.runner-settled',
                payload: { run: this.runId, slug, outcome: 'failed', error: detail },
              })
              this.warn(`build ${slug} runner failed: ${detail}`)
            } finally {
              await this.repoView.releaseLease(slug, instance)
              if (!this.retirement) await this.settleEndedPublication(slug)
            }
          },
          async (error) => {
            // A detached wait is teardown of local supervision, not a guest
            // failure; the next supervisor re-observes the execution.
            if (active.detaching) return
            // A rejected executor completion cannot prove the remote VM was
            // stopped. Keep the lease until expiry: recovery fences and reaps
            // the exact recorded identity before authorizing a replacement.
            active.recording = this.recordInfrastructureFailure({
              slug,
              instance,
              workspaceRef,
              operation: 'wait',
              error,
              cleanupPending: true,
              identity,
            })
            await active.recording
          },
        )
        .finally(() => {
          this.inFlightKinds.delete(tracked)
          this.inFlight.delete(tracked)
          if (this.activeBuildRuns.get(slug)?.reservation === reservation) {
            this.activeBuildRuns.delete(slug)
          }
        })
      active.settled = tracked
      this.inFlight.add(tracked)
      this.inFlightKinds.set(tracked, handle.supervision)
      return 'scheduled'
    } catch (error) {
      if (isRepositoryAuthorityLapse(error)) {
        // Nothing was started. Release the execution lease (teardown) so a
        // successor can launch at once, and record no settlement or failure.
        if (leaseClaimed) await this.repoView.releaseLease(slug, instance).catch(() => {})
        if (this.activeBuildRuns.get(slug)?.reservation === reservation)
          this.activeBuildRuns.delete(slug)
        return 'already-active'
      }
      if (error instanceof MissingAccountCredentialsError) {
        await this.dispatcher.holdForMissingAccounts(error)
        if (leaseClaimed) await this.repoView.releaseLease(slug, instance)
        this.activeBuildRuns.delete(slug)
        return 'already-active'
      }
      if (this.activeBuildRuns.get(slug)?.reservation === reservation) {
        this.activeBuildRuns.delete(slug)
      }
      if (error instanceof ForgeRequestDeferred || isRecoveryDeferred(error)) {
        if (leaseClaimed) await this.repoView.releaseLease(slug, instance)
        await this.repoView.refreshBuild(slug)
        // The dispatcher's guarded launch entry records a recovery deferral
        // (its step and build) and reports it as `already-active`.
        if (isRecoveryDeferred(error)) throw error
        return 'already-active'
      }
      if (
        (leaseClaimed || claimUnacknowledged) &&
        this.opts.invocationBudget?.work.aborted === true &&
        (active.handle === undefined || (await this.releaseCutHandle(active.handle, cutFenceable)))
      ) {
        // The work deadline cut the launch after its lease claim — before
        // the claim's acknowledgement (it may have committed; the exact-holder
        // release is a no-op if not), before the provider returned, or
        // before `execution.started` committed.
        // Record nothing here: the dispatcher fences when the start was
        // requested, releases the exact holder in teardown and carries the
        // launch.
        throw new LaunchCutByDeadline({
          slug,
          instance,
          startRequested: active.startRequested === true,
          ...(cutWorkspace !== undefined ? { workspace: cutWorkspace } : {}),
        })
      }
      if (leaseClaimed) {
        // The runner appended through its own handle: take the delta.
        await this.repoView.refreshBuild(slug)
        const workspaceRef = (await readBuildFacts(this.repoView, slug)).value.workspace?.ref ?? ''
        if (workspaceRef !== '') {
          await this.recordInfrastructureFailure({
            slug,
            instance,
            workspaceRef,
            operation: 'start',
            error,
            cleanupPending: this.wiring.workspaces.recovery !== undefined,
          })
        }
        // Local start failures have no possible remote holder. Remote failures
        // retain the lease until its TTL fences an ambiguous start.
        if (this.wiring.workspaces.recovery === undefined) {
          await this.repoView.releaseLease(slug, instance)
        }
      }
      await this.appendStatus({
        actor: DISPATCHER,
        type: 'dispatcher.runner-settled',
        payload: {
          run: this.runId,
          slug,
          outcome: 'launch-failed',
          error: error instanceof Error ? error.message : String(error),
        },
      })
      throw error
    }
  }

  /** A handle whose `execution.started` the work deadline cut: nothing will
   * settle it, so stop supervising it. A guest that outlives this process is
   * detached for the dispatcher's workspace fence; a local child is stopped
   * here. False when neither can prove the execution gone — the ordinary
   * start failure then keeps the lease until its TTL fences it. */
  private async releaseCutHandle(
    handle: BuildExecutionHandle,
    fenceable: boolean,
  ): Promise<boolean> {
    handle.completion.catch(() => {})
    if (handle.supervision === 'environment') {
      if (!fenceable) return false
      await handle.detach().catch(() => {})
      return true
    }
    try {
      return (await handle.stop())?.outcome !== 'unknown'
    } catch {
      return false
    }
  }

  private get stopped(): boolean {
    return (
      this.cutoverRequested || this.opts.signal?.aborted === true || this.inputStop.signal.aborted
    )
  }

  /** An unresolved yield keeps watching until durable state decides it. */
  private get watchStopped(): boolean {
    return this.yieldPending
      ? this.opts.signal?.aborted === true || this.inputStop.signal.aborted
      : this.stopped
  }

  /** `--once` awaits everything in `inFlight` that is not tagged
   * 'environment': `local-parent` build executions, locally run harvest, and
   * hosted harvest. Hosted harvest runs in a disposable guest but carries no
   * 'environment' tag (launchHarvest never sets inFlightKinds), so `--once`
   * awaits it and one invocation reaches a durable boundary — per the
   * launchHarvest doc comment. The provisioning drain is awaited too (a
   * sandbox is created, bootstrapped, and launched by the host, so leaving
   * early would abandon it at teardown and the next invocation would start
   * over). Only build executions launched with environment supervision are
   * excluded (tagged at the build-launch site): they keep running in their
   * guest, and a later invocation settles them from the Store alone. An
   * invocation deadline stops the await loop; the remaining `local-parent`
   * executions are then stopped and reaped by the `stopBuildExecutions()`
   * teardown, exactly as a deliberately stopped watch run, and an unfinished
   * provisioning is recorded as abandoned for the next supervisor to adopt. */
  private async drainInFlight(): Promise<void> {
    for (;;) {
      const pending: Promise<unknown>[] = [...this.inFlight].filter(
        (promise) => this.inFlightKinds.get(promise) !== 'environment',
      )
      if (this.dispatcher.provisioningInFlight()) {
        pending.push(this.dispatcher.drainProvisioning())
      }
      if (pending.length === 0) return
      const deadline = this.opts.deadlineAt
      if (deadline === undefined) {
        await Promise.all(pending)
        continue
      }
      if (this.pastDeadline()) return
      const remainingMs = Math.max(0, deadline - this.wiring.clock().getTime())
      const timers = this.opts.timers ?? DEFAULT_TIMERS
      let expired = false
      // The expiry handle is captured and cleared on BOTH race outcomes: when
      // the build set wins, `clearTimeout` runs here too, so no pending expiry
      // handle outlives the invocation (obs_e7fb42f0). When the timer wins, it
      // has already fired and the clear is a no-op.
      let expiryHandle: unknown
      await Promise.race([
        Promise.all(pending),
        new Promise<void>((resolveRace) => {
          expiryHandle = timers.setTimeout(() => {
            expired = true
            resolveRace()
          }, remainingMs)
        }),
      ])
      timers.clearTimeout(expiryHandle)
      if (expired) return
    }
  }

  /** Teardown distinguishes supervision kinds. A local-parent execution is
   * stopped and reaped exactly as before. An environment-supervised execution
   * is DETACHED: the guest keeps running and heartbeating its lease; the next
   * invocation settles the execution from the Store plus provider liveness
   * (AC: a restarted dispatcher never replaces a healthy environment). */
  private async stopBuildExecutions(supervision?: 'environment'): Promise<void> {
    this.acceptingBuildLaunches = false
    const active = [...this.activeBuildRuns.entries()].filter(
      ([, entry]) => !supervision || entry.handle?.supervision === supervision,
    )
    for (const [, entry] of active) {
      if (entry.handle?.supervision === 'environment') entry.detaching = true
      else entry.stopping = true
    }
    await Promise.all(
      active.map(async ([slug, entry]) => {
        if (entry.handle?.supervision === 'environment') {
          // Abort the local wait only — no command kill, no environment stop,
          // no lease release, no durable end. Drop the tracking so the
          // process can exit while the guest outlives it.
          try {
            await entry.handle.detach()
          } catch {
            // Detach is best-effort: an unresolvable wait still exits.
          }
          // A wait failure already being recorded is durable work, not
          // supervision: let it land before the process exits.
          await entry.recording?.catch(() => {})
          this.activeBuildRuns.delete(slug)
          if (entry.settled !== undefined) {
            this.inFlight.delete(entry.settled)
            this.inFlightKinds.delete(entry.settled)
          }
          return
        }
        const result = await entry.handle?.stop()
        if (result?.outcome === 'unknown') {
          await this.recordInfrastructureFailure({
            slug,
            instance: entry.instance,
            workspaceRef: entry.handle?.identity?.workspaceRef ?? slug,
            operation: 'stop',
            error: result.error,
            cleanupPending: true,
            identity: entry.handle?.identity,
          })
          // Do not wait forever for command.wait after an ambiguous stop. The
          // durable lease intentionally remains until TTL expiry and fencing.
          return
        }
        await entry.settled
      }),
    )
  }

  // ── Message routing ───────────────────────────────────────────────────────
  //
  // The interactive frame is the dashboard's ONLY output surface. Routine
  // notices are intentionally silent there; only warnings/errors become a
  // process-local warning row. A concurrent store poll overlays the latest
  // warning again before painting, so an older projection cannot erase it.
  // Plain/non-interactive mode keeps the existing line sinks exactly.

  private setWarning(line: string): void {
    this.warningLine = line
    this.syncModelControls()
    this.paint()
  }

  /** Plain/non-TTY `--web`: the web UI is the only presentation, so routine
   * line-oriented stdout is suppressed. Warnings and diagnostics stay on
   * stderr. */
  private get webPresents(): boolean {
    return !this.dashboard && this.opts.web !== undefined
  }

  private say(line: string): void {
    if (this.presentationReleased || this.webPresents) return
    if (!this.dashboard && this.opts.silent !== true) this.opts.stdout(line)
  }

  /** Routine acknowledgement: line-oriented stdout, dashboard-silent. */
  private announce(line: string): void {
    if (!this.dashboard && !this.webPresents) this.opts.stdout(line)
  }

  private hooks: HookSupervisor | undefined

  private hookSupervisor(): HookSupervisor {
    this.hooks ??= new HookSupervisor({
      store: this.wiring.store,
      repo: this.repoIdentity,
      storeRef: this.wiring.storeRef,
      checkout: this.opts.targetRepo,
      clock: () => this.wiring.clock(),
      invoke:
        this.opts.invokeHook ??
        hookInvoker({
          checkout: this.opts.targetRepo,
          env: this.opts.env,
          clock: () => this.wiring.clock(),
        }),
      warn: (line) => this.warn(line),
      appendRepo: (event) => this.repoView.appendRepo(this.repoIdentity, event),
      intervalMs: watchSelection(this.wiring.storeRef).intervalMs,
    })
    return this.hooks
  }

  /**
   * Configured hooks run only while this loop holds repository authority and
   * is not yielding or retiring; they run outside the tick serialization, and
   * nothing reads their outcome. Reloads apply here, after each tick's
   * config refresh.
   */
  private async syncHooks(): Promise<void> {
    try {
      const hooks = this.currentConfig().config.hooks ?? {}
      if (
        this.holdsRepoAuthority() &&
        !this.yieldPending &&
        this.retirement === undefined &&
        !this.watchStopped
      ) {
        if (this.hooks === undefined && Object.keys(hooks).length === 0) return
        await this.hookSupervisor().reconcile(hooks)
      } else await this.stopHooks()
    } catch (error) {
      this.warn(`hooks: ${error instanceof Error ? error.message : String(error)}`)
    }
  }

  private async stopHooks(): Promise<void> {
    const hooks = this.hooks
    this.hooks = undefined
    await hooks?.stop()
  }

  private async drainHooksOnce(): Promise<void> {
    const hooks = this.currentConfig().config.hooks ?? {}
    if (Object.keys(hooks).length === 0 || !this.holdsRepoAuthority()) return
    // A one-pass invocation with a deadline (the hosted cron) stops in-flight
    // deliveries when it passes; stopped records are redelivered next time.
    const deadline = this.opts.deadlineAt
    const timers = this.opts.timers ?? DEFAULT_TIMERS
    const controller = new AbortController()
    const handle =
      deadline === undefined
        ? undefined
        : timers.setTimeout(
            () => controller.abort(),
            Math.max(0, deadline - this.wiring.clock().getTime()),
          )
    try {
      await this.hookSupervisor().drainOnce(hooks, controller.signal)
    } catch (error) {
      this.warn(`hooks: ${error instanceof Error ? error.message : String(error)}`)
    } finally {
      if (handle !== undefined) timers.clearTimeout(handle)
    }
  }

  private warn(line: string): void {
    if (this.presentationReleased) return
    if (this.dashboard) this.setWarning(line)
    else if (this.opts.silent !== true) this.opts.stderr(line)
  }

  /** Failure-severity dashboard notice whose historical plain sink is stdout;
   * under `--web` it moves to stderr so stdout carries only the URL. */
  private failureNotice(line: string): void {
    if (this.presentationReleased) return
    if (this.dashboard) this.setWarning(line)
    else if (this.opts.silent === true) return
    else if (this.webPresents) this.opts.stderr(line)
    else this.opts.stdout(line)
  }

  /** Routine diagnostic whose historical line-oriented sink is stderr. */
  private routineDiagnostic(line: string): void {
    if (!this.dashboard && this.opts.silent !== true) this.opts.stderr(line)
  }

  /**
   * Janitor, ticket, and dependency diagnostics are independent notices
   * (line-oriented in plain mode; on a TTY only warning-severity diagnostics
   * are rendered). Contained janitor failures and invalid ticket records use
   * the warning seam so scripted JSON/stdout consumers stay clean; dependency
   * holds retain their ordinary notice seam. In line-oriented mode this is the
   * operator's attributed view of why a build or ready ticket is sitting still,
   * with no provider, filesystem, or database inspection. The counts map
   * guards on `typeof count === 'number'`
   * because a non-numeric TickReport field would otherwise be dropped here
   * silently (`count > 0` is false for an array, with no type error).
   *
   * `say()` is the plain stdout identity and intentionally silent on the
   * dashboard, so line-oriented behavior is unchanged while routine
   * interactive chatter disappears.
   */
  /**
   * A startup, configuration-level notice (§9 role-key consumability) — never a
   * tick outcome, never blocking. Both surfaces get the SAME strings in full:
   * stderr writes each one, the dashboard wraps them into its warning region.
   * No surface gets a digest, a cap, or a truncated tail.
   */
  private async reportForgeReadiness(): Promise<void> {
    if (this.forgeInspected) return
    const checks = await inspectForgeReadiness(this.wiring.forge, {
      rootBranch: this.startupRootBranch,
    })
    const redact = createReadinessRedactor(this.opts.env)
    const status = this.repoView.repositoryFacts().status
    const recorded = new Set(
      status?.run === this.runId
        ? status.forgeReadinessFailures?.map((failure) => failure.check)
        : [],
    )
    for (const check of checks) {
      if (check.status === 'fail' && check.requirement === 'hard') {
        const key = hardReadinessKeys.find((key) => key === check.check)!
        if (!recorded.has(key)) {
          this.forgePublicationFailed = true
          await this.appendStatus({
            actor: DISPATCHER,
            type: 'dispatcher.forge-readiness-failed',
            payload: {
              run: this.runId,
              forge: redact(this.currentConfig().config.forge),
              rootBranch: redact(this.startupRootBranch),
              check: key,
              detail: redact(check.detail),
              remediation: redact(check.remediation),
            },
          })
          this.forgePublicationFailed = false
          recorded.add(key)
        }
      }
      if (check.status !== 'pass') {
        const line = redact(formatForgeReadiness(check))
        this.forgeWarnings.push(line)
        if (!this.dashboard) this.opts.stderr(line)
      }
    }
    this.forgeInspected = true
    this.syncModelControls()
  }

  private reportRoleDiagnostics(): void {
    // The accepted file's deprecations were collected at parse time, never
    // written there, so they reach this surface once per startup or adoption.
    const lines = [
      ...this.liveConfig.deprecations(),
      ...startupWarnings(this.currentConfig().config, this.wiring.forge),
      ...(this.wiring.startupNotices ?? []),
    ]
    if (this.dashboard) {
      this.configWarnings = lines
      this.syncModelControls()
      this.paint()
    } else {
      for (const line of lines) this.opts.stderr(line)
    }
  }

  /**
   * Deprecation guidance for a changed autobuild.toml that was not adopted
   * (rejected after parsing, or its publication failed). Labelled as pending
   * so it cannot be read as the accepted config's state. An empty list clears
   * the dashboard entry.
   */
  private reportCandidateDeprecations(lines: readonly string[]): void {
    this.candidateWarnings = lines.map(
      (line) => `${line} (pending autobuild.toml change, not yet adopted)`,
    )
    if (this.dashboard) {
      this.syncModelControls()
      this.paint()
    } else if (!this.presentationReleased && this.opts.silent !== true) {
      for (const line of this.candidateWarnings) this.opts.stderr(line)
    }
  }

  /** Whether this pass's `stages:` line was printed, by its report or by
   * bounded teardown; a pass prints it once. */
  private stagesPrinted = false
  /** Whether this pass's `janitor:` line was printed; once per pass. */
  private janitorPrinted = false

  private printReport(report: Awaited<ReturnType<Dispatcher['tick']>>, printIdle = true): boolean {
    const printed = this.printReportLines(report, printIdle)
    // A bounded pass's per-place time and started/finished/carried counts (#1495):
    // display only, never a counter.
    if (report.places !== undefined && !this.stagesPrinted) this.printStages(report.places)
    // The janitor's per-operation breakdown (#1481): after the stages line
    // of a bounded pass; an unbounded pass prints it only beside its `tick:`
    // line, so a quiet watch loop stays quiet.
    const janitor = this.dispatcher.janitorPassSummary()
    if (janitor !== undefined && (report.places !== undefined || printed))
      this.printJanitor(janitor)
    return printed
  }

  private printJanitor(janitor: JanitorPassRecord): void {
    if (this.janitorPrinted) return
    this.janitorPrinted = true
    this.say(`janitor: ${formatJanitorPass(janitor)}`)
  }

  /** A bounded pass's deadline line, when the work deadline stopped a place,
   * then its `stages:` line; once per pass. */
  private printStages(places: readonly PassPlaceRecord[]): void {
    this.stagesPrinted = true
    const stop = formatPlaceDeadlineStop(places)
    if (stop !== undefined) this.say(`tick: ${stop}`)
    this.say(`stages: ${formatPassPlaces(places)}`)
  }

  private printReportLines(
    report: Awaited<ReturnType<Dispatcher['tick']>>,
    printIdle: boolean,
  ): boolean {
    // `queued` is a standing depth, not a tick action — the header owns it;
    // repeating it in the notice would make every saturated tick look busy.
    const {
      janitorDiagnostics,
      blockedDiagnostics,
      ticketDiagnostics,
      creationDiagnostics,
      dependencyDiagnostics,
      agentContextDiagnostics,
      deferredDiagnostics,
      queued: _queued,
      places: _places,
      ...counts
    } = report
    for (const line of janitorDiagnostics) this.routineDiagnostic(line)
    for (const diagnostic of agentContextDiagnostics)
      this.routineDiagnostic(formatAgentContextDiagnostic(diagnostic))
    for (const line of blockedDiagnostics) this.say(line)
    for (const line of ticketDiagnostics) this.routineDiagnostic(line)
    for (const line of creationDiagnostics) this.say(line)
    for (const line of dependencyDiagnostics) this.say(line)
    for (const line of deferredDiagnostics) this.say(line)
    const parts = Object.entries(counts)
      .filter(([, count]) => typeof count === 'number' && count > 0)
      .map(([name, count]) => `${name}=${count}`)
    if (parts.length > 0) {
      this.say(`tick: ${parts.join(' ')}`)
      return true
    }
    const reportedDiagnostic =
      janitorDiagnostics.length > 0 ||
      blockedDiagnostics.length > 0 ||
      ticketDiagnostics.length > 0 ||
      creationDiagnostics.length > 0 ||
      dependencyDiagnostics.length > 0 ||
      agentContextDiagnostics.length > 0 ||
      deferredDiagnostics.length > 0
    if (reportedDiagnostic) return true
    // A tick that did something is worth a plain line. Interactive mode
    // suppresses both action counts and the every-10s idle noise.
    if (!this.dashboard && !this.webPresents && printIdle) {
      this.opts.stdout('tick: idle')
      return true
    }
    return false
  }

  // ── The live region ───────────────────────────────────────────────────────

  /**
   * The store READ half of a frame: discover builds, incrementally refresh
   * dashboard-visible streams, combine their cached projections with a fresh
   * repository-journal projection, then paint. Read-only — it appends nothing
   * and decides nothing. Paint is split out so the watch-mode tick timer can
   * repaint cached timing against a moving clock without re-reading.
   */
  private async renderOnce(): Promise<void> {
    if (this.opts.once !== true && this.refresh !== undefined) return this.refresh.request(true)
    return this.readFrame()
  }

  private readonly repositoryPoll = new RepositoryPollCache<{
    buildSnapshot: Awaited<ReturnType<DashboardBuildPollCache['refresh']>>
    repositoryEvents: Awaited<ReturnType<typeof readRepositoryFacts>>['value']
  }>()

  private async readFrame(): Promise<void> {
    if (this.opts.once !== true && this.refresh !== undefined && !this.refresh.admitted) return
    const { terminal } = this.opts
    if (this.region === undefined || terminal === undefined) return
    const configSnapshot = this.currentConfig()
    const snapshot = await this.repositoryPoll.refresh({
      position: () => this.presentationStore.getRepoChangePosition(this.repoIdentity),
      now: () => this.wiring.clock().getTime(),
      revision: configSnapshot.revision,
      enabled: this.opts.once !== true,
      valid: (frame) => this.dashboardBuilds.isCurrent(frame.buildSnapshot),
      admitted: () =>
        this.opts.once === true || this.refresh === undefined || this.refresh.admitted,
      nextPollMs: this.refresh?.intervalMs ?? 0,
      read: async ({ fullEnrichment }) => {
        const buildSnapshot = await this.dashboardBuilds.refresh(
          configSnapshot.config,
          configSnapshot.revision,
          fullEnrichment,
        )
        const repositoryEvents = (
          await readRepositoryFacts(this.presentationStore, this.repoIdentity)
        ).value
        return { buildSnapshot, repositoryEvents }
      },
    })
    if (snapshot === undefined) return
    const { buildSnapshot, repositoryEvents } = snapshot

    // Action-triggered and timer refreshes share the cache but may finish their
    // repository reads out of order. Never let an older build snapshot replace
    // one that committed later.
    if (
      !this.dashboardBuilds.isCurrent(buildSnapshot) ||
      (this.opts.once !== true && this.refresh !== undefined && !this.refresh.admitted)
    )
      return
    if (this.opts.once !== true) this.refresh?.activity(hasActiveBuilds(buildSnapshot))

    // Polling continues while the operator types. Keep the prompt bound to the
    // captured build/escalations, shrink it around externally answered ids, and
    // clear it rather than ever retargeting feedback to a newly selected row.
    if (this.resumePrompt !== undefined) {
      const prompt = this.resumePrompt
      const state = buildSnapshot.states.get(prompt.slug)
      const active = state !== undefined && ['running', 'paused', 'blocked'].includes(state.status)
      const openIds = new Set(state?.openEscalations.map((item) => item.id) ?? [])
      const remaining = prompt.escalationIds.filter((id) => openIds.has(id))
      if (!active || remaining.length === 0) {
        this.resumePrompt = undefined
      } else if (remaining.length !== prompt.escalationIds.length) {
        this.resumePrompt = { ...prompt, escalationIds: remaining }
      }
    }
    if (this.abortConfirmation !== undefined) {
      const state = buildSnapshot.states.get(this.abortConfirmation.slug)
      if (
        state === undefined ||
        !['queued', 'running', 'collecting', 'paused', 'blocked'].includes(state.status) ||
        state.pendingCommands.some((command) => command.command === 'abort')
      ) {
        // Another process may have durably requested the abort while this
        // process-local prompt was open. Never leave a stale confirmation up.
        this.abortConfirmation = undefined
      }
    }

    const previousRows = this.model === undefined ? [] : dashboardSelections(this.model)
    const projected = buildDashboardFromProjected(
      buildSnapshot.builds,
      {
        repo: this.repoIdentity,
        queued: repositoryQueueDepth(repositoryEvents),
        activeCount: [...buildSnapshot.states.values()].filter(
          (state) => state.kind !== 'node' && state.status !== 'done' && state.status !== 'aborted',
        ).length,
        capacity: configSnapshot.config.capacity,
        capacityProjection: dispatchCapacity(
          buildSnapshot.capacityBuilds ?? [],
          configSnapshot.config.capacity,
          this.wiring.clock(),
          {
            claims: claimDemand(repositoryEvents),
            openPrs: {
              policy: configSnapshot.config.policy,
              engaged: repositoryEvents.openPrBackpressure !== undefined,
            },
            startRequests: startClaimDemand(repositoryEvents),
          },
        ),
        ...(this.triageSampler?.value !== undefined ? { triage: this.triageSampler.value } : {}),
      },
      repositoryEvents,
    )
    const nextRows = dashboardSelections(projected)
    this.selection = reconcileSelection(previousRows, nextRows, this.selection)

    if (this.view !== undefined) {
      const build = projected.builds.find((candidate) => candidate.slug === this.view!.slug)
      if (build === undefined) {
        // Detail follows dashboard visibility: acknowledged abort cleanup stays
        // open, and final completion returns the operator to the list.
        this.view = undefined
      } else if (this.view.kind === 'detail') {
        const detail = this.view
        const sessions = build.sessions ?? []
        const selected = sessions.some((session) => session.id === detail.sessionId)
          ? detail.sessionId
          : sessions[0]?.id
        const messageStillValid =
          detail.messageWhileSessionOpen === undefined ||
          sessions.some(
            (session) => session.id === detail.messageWhileSessionOpen && session.status === 'open',
          )
        const {
          message: priorMessage,
          messageWhileSessionOpen: priorMessageFence,
          sessionId: _priorSession,
          ...stableDetail
        } = detail
        this.view = {
          ...stableDetail,
          ...(selected !== undefined ? { sessionId: selected } : {}),
          ...(messageStillValid && priorMessage !== undefined
            ? {
                message: priorMessage,
                ...(priorMessageFence !== undefined
                  ? { messageWhileSessionOpen: priorMessageFence }
                  : {}),
              }
            : {}),
        }
      }
    }

    this.model = projected
    this.syncModelControls()
    this.paint()
    // The session view's live-read cycle rides the poll tick: one immediate
    // read per interval, applied through the serialize queue under the fence.
    this.pollSessionFeed()
  }

  /**
   * The PAINT half: render the cached model against the CURRENT clock and
   * repaint. `now` is what makes a running step's elapsed advance (AC 8); the
   * identical-frame check in `LiveRegion.update` collapses a repaint whose
   * displayed second is unchanged to zero writes. No store I/O.
   */
  private paint(): void {
    if (this.refresh !== undefined && !this.refresh.painting) return
    const { terminal } = this.opts
    if (this.region === undefined || terminal === undefined || this.model === undefined) return
    const renderer = this.opts.resolveDashboardRenderer?.() ?? renderDashboard
    this.region.update(
      renderer(this.model, {
        color: true,
        width: terminal.columns,
        // NOT `terminal.rows` — the region's trailing newline needs a row of
        // its own, so a frame of exactly `rows` scrolls its own header off.
        // See `paintableRows`.
        height: paintableRows(terminal.rows),
        now: this.wiring.clock().getTime(),
      }),
    )
  }

  private startUpgradeChecks(): void {
    if (
      (!this.dashboard && this.opts.kernelRunId === undefined) ||
      this.opts.once === true ||
      this.stopUpgradeNotice !== undefined
    ) {
      return
    }
    const probe =
      this.opts.availableReleaseProbe ?? ((signal: AbortSignal) => availableRelease({ signal }))
    try {
      this.stopUpgradeNotice = startUpgradeNotice({
        probe,
        ...(this.opts.upgradeNoticeScheduler !== undefined
          ? { scheduler: this.opts.upgradeNoticeScheduler }
          : {}),
        onAvailable: (version) => {
          if (this.availableUpgrade !== undefined && !semver.gt(version, this.availableUpgrade)) {
            return
          }
          this.availableUpgrade = version
          void this.appendStatus({
            actor: DISPATCHER,
            type: 'dispatcher.upgrade-available',
            payload: { run: this.runId, version },
          }).catch(() => {
            // Release discovery and publication are a silent courtesy.
          })
          this.syncModelControls()
          this.paint()
        },
      })
    } catch {
      // Timer/probe setup is the same silent courtesy as the check itself.
    }
  }

  private startRendering(): void {
    if (!this.dashboard || this.refresh !== undefined) return
    this.refresh = new DashboardRefresh(
      async () => {
        try {
          await this.readFrame()
        } catch (error) {
          if (this.refresh?.painting)
            this.warn(
              `dashboard render failed: ${error instanceof Error ? error.message : String(error)}`,
            )
          throw error
        }
      },
      this.opts.refreshScheduler,
      this.presentationStore.networkReads,
    )
    if (this.opts.once !== true) {
      if (this.opts.input !== undefined) this.opts.terminal?.modes.enter(FOCUS_REPORTING_MODE)
      if (this.opts.terminal !== undefined && this.opts.input !== undefined) {
        this.suspension = installPresentationSuspension(
          this.opts.terminal.modes,
          () => {
            this.refresh?.suspend()
            this.stopInput()
          },
          () => {
            this.startInput()
            this.region?.invalidate()
            this.refresh?.resume()
          },
        )
      }
      this.tickTimer = setInterval(() => this.paint(), DASHBOARD_TICK_MS)
      this.tickTimer.unref?.()
    }
    void this.refresh.request()
  }

  private async stopRendering(): Promise<void> {
    this.refresh?.stop()
    this.suspension?.close()
    this.opts.terminal?.modes.leave(FOCUS_REPORTING_MODE)
    if (this.tickTimer !== undefined) clearInterval(this.tickTimer)
    this.tickTimer = undefined
    await this.refresh?.join()
  }

  /** Stop polling, paint the truth one last time, release the region. Every
   * exit path runs this — including SIGINT — or the operator's shell is left
   * without a cursor. */
  private async finishRendering(): Promise<void> {
    // Stop network/process discovery synchronously before any final dashboard
    // read. A probe that ignores cancellation is never joined. The private
    // kernel owns this courtesy even though it owns no terminal rendering.
    this.stopUpgradeNotice?.()
    this.stopUpgradeNotice = undefined
    if (!this.dashboard) return
    // No new keys or polls may begin once teardown starts. Already queued
    // actions finish before the final truth is painted and raw mode/cursor are
    // considered released.
    try {
      try {
        this.opts.terminal?.modes.leave(FOCUS_REPORTING_MODE)
        this.stopInput()
      } catch (error) {
        // Cursor restoration must not be skipped just because stdin restoration
        // itself failed. Keep the failure visible in the final warning row when
        // the presentation seam is still usable.
        try {
          this.warn(
            `dashboard input cleanup failed: ${error instanceof Error ? error.message : String(error)}`,
          )
        } catch {
          // Rendering that warning is best-effort too.
        }
      }
      await this.stopRendering()
      await this.operationTail
      try {
        if (this.opts.once === true) await this.readFrame()
        else await this.refresh?.finalRefresh()
      } catch {
        // Best-effort: a failed final frame must not mask the run's outcome.
      }
    } finally {
      // Cursor/normal-screen restoration is unconditional once dashboard
      // teardown begins, including poll and final-read failures.
      this.region?.finish()
    }
  }

  // ── Repository supervisor lease (§12 serialization) ────────────────────────

  /** The timing pair the accepted configuration asks for. */
  private configuredLease(): RepoLeaseTiming {
    const policy = this.currentConfig().config.policy
    return {
      ttlMs: policy.dispatchLeaseTimeoutSeconds * 1000,
      renewalMs: policy.dispatchLeaseRenewalSeconds * 1000,
    }
  }

  /** Whether this run may start an effect now. No I/O: the deadline is the
   * claim or beat request time plus the held TTL, never later than the
   * store's expiry, so no peer can have claimed the lease before it. */
  private holdsRepoAuthority(): boolean {
    return (
      !this.superseded &&
      this.repoLeaseHolder !== undefined &&
      this.wiring.clock().getTime() < this.repoLeaseValidUntil
    )
  }

  /** The synchronous effect fence: throw instead of starting an effect. */
  private requireRepoAuthority(): void {
    if (!this.holdsRepoAuthority()) throw new RepositoryAuthorityLapsed()
  }

  /** Claim an unknown or expired repository lease and start the
   * heartbeat timer. False means this run may not act this tick: another
   * supervisor holds the lease, or our own lapsed lease could not be
   * confirmed yet. The caller yields — no claims, launches, or publications. */
  private async ensureRepoLease(holder: string): Promise<boolean> {
    if (this.superseded) return false
    if (this.repoLeaseHolder === holder) {
      if (this.wiring.clock().getTime() < this.repoLeaseValidUntil) return true
      // Our own deadline lapsed (a stall, or beats lost to a store outage).
      // Only the resolver decides between "reclaim" and "replaced".
      return await this.reconfirmRepoLease()
    }
    const claimed = await this.mutateLease(async () => {
      if (this.superseded) return false
      if (this.repoLeaseHolder === holder) return this.holdsRepoAuthority()
      const lease = this.configuredLease()
      const requestedAt = this.wiring.clock().getTime()
      const granted = await this.wiring.store
        .claimRepoLease(this.repoIdentity, holder, lease.ttlMs)
        .catch(() => {
          // A rejected claim request may still have committed server-side.
          this.repoLeaseClaimAmbiguous = true
          return false
        })
      if (!granted || this.superseded) return false
      this.repoLeaseClaimAmbiguous = false
      this.leaseGeneration++
      this.heldLease = lease
      this.repoLeaseValidUntil = requestedAt + lease.ttlMs
      this.repoLeaseHolder = holder
      this.restartRepoLeaseHeartbeat()
      return true
    })
    if (this.dashboard && !this.opts.once) {
      this.standbyResolver ??= new StandbyIdentityResolver(this.wiring.store, this.repoIdentity)
      this.standby = claimed
        ? undefined
        : await this.standbyResolver.refresh(
            this.runId,
            this.yieldedTo ?? 'another invocation',
            this.wiring.clock(),
          )
      this.syncModelControls()
      this.paint()
    }
    return claimed
  }

  /** Run one lease claim or timing change after every earlier one settles. */
  private mutateLease<T>(mutation: () => Promise<T>): Promise<T> {
    const result = this.leaseMutation.then(mutation)
    this.leaseMutation = result.catch(() => {})
    return result
  }

  /** Resolve a lease that looks lapsed: reclaim it when the record still
   * names this run, stop as superseded when another run took it, and do
   * nothing on a store error (the next beat or tick asks again). True only
   * when this run holds the lease again. A released lease is never
   * resurrected. */
  private reconfirmRepoLease(): Promise<boolean> {
    return this.mutateLease(() => this.reconfirmHeldLease())
  }

  /** `reconfirmRepoLease` for a caller already inside `mutateLease`. */
  private async reconfirmHeldLease(): Promise<boolean> {
    const holder = this.repoLeaseHolder
    if (this.superseded || holder === undefined) return false
    const lease = this.heldLease ?? this.configuredLease()
    const generation = this.leaseGeneration
    const requestedAt = this.wiring.clock().getTime()
    const resolution = await resolveLapsedRepoLease(
      this.wiring.store,
      this.repoIdentity,
      holder,
      lease.ttlMs,
    )
    if (this.superseded || this.repoLeaseHolder !== holder || this.leaseGeneration !== generation)
      return false
    if (resolution === 'held') {
      this.repoLeaseValidUntil = Math.max(this.repoLeaseValidUntil, requestedAt + lease.ttlMs)
      return true
    }
    if (resolution === 'superseded') {
      // A peer holds or held the repository since. Exit watch mode cleanly
      // after the same teardown every stop takes (detach remote / reap local,
      // signal continuations, release the lease).
      this.superseded = true
      this.inputStop.abort()
    }
    return false
  }

  /** Adopt a changed `[policy]` lease pair through a same-holder claim, which
   * rewrites the stored TTL in every adapter. Unchanged configuration costs
   * no store request.
   *
   * While the claim is in flight the stored TTL may be either pair, so the
   * beat stops, the generation advances (an in-flight beat's answer is
   * discarded) and the deadline is held to the shorter TTL. An ambiguous
   * failure keeps the shorter of both pairs until a later claim settles it. */
  private adoptConfiguredLease(): Promise<void> {
    return this.mutateLease(async () => {
      const holder = this.repoLeaseHolder
      const held = this.heldLease
      if (holder === undefined || held === undefined || !this.holdsRepoAuthority()) return
      const wanted = this.configuredLease()
      if (wanted.ttlMs === held.ttlMs && wanted.renewalMs === held.renewalMs) return
      const requestedAt = this.wiring.clock().getTime()
      this.stopRepoLeaseHeartbeat()
      this.leaseGeneration++
      this.repoLeaseValidUntil = Math.min(this.repoLeaseValidUntil, requestedAt + wanted.ttlMs)
      let claimed: boolean
      try {
        claimed = await this.wiring.store.claimRepoLease(this.repoIdentity, holder, wanted.ttlMs)
      } catch {
        // The claim may or may not have landed. The next tick retries.
        claimed = false
        if (!this.superseded && this.repoLeaseHolder === holder) {
          this.heldLease = {
            ttlMs: Math.min(held.ttlMs, wanted.ttlMs),
            renewalMs: Math.min(held.renewalMs, wanted.renewalMs),
          }
          this.restartRepoLeaseHeartbeat()
        }
        return
      }
      if (this.superseded || this.repoLeaseHolder !== holder) return
      if (!claimed) {
        this.restartRepoLeaseHeartbeat()
        await this.reconfirmHeldLease()
        return
      }
      this.heldLease = wanted
      this.repoLeaseValidUntil = requestedAt + wanted.ttlMs
      this.restartRepoLeaseHeartbeat()
    })
  }

  /** (Re)start the beat at the held renewal interval. A beat that finds the
   * lease no longer renewable hands the decision to the resolver; it never
   * concludes takeover by itself. */
  private restartRepoLeaseHeartbeat(): void {
    // In a bounded invocation the timer is created inside the work phase, so
    // its beats inherit the work signal and fail after the work deadline. The
    // unreachable-store branch below tolerates that, the lease TTL far
    // exceeds the teardown reserve, and the release runs under `final`.
    this.stopRepoLeaseHeartbeat()
    const holder = this.repoLeaseHolder
    const lease = this.heldLease
    if (holder === undefined || lease === undefined) return
    this.repoLeaseHeartbeat = setInterval(() => {
      const generation = this.leaseGeneration
      const requestedAt = this.wiring.clock().getTime()
      this.wiring.store.heartbeatRepo(this.repoIdentity, holder).then(
        (alive) => {
          // Released (retirement, shutdown), or the stored timing may have
          // changed, since this beat was sent: its answer no longer applies.
          if (this.repoLeaseHolder !== holder || this.leaseGeneration !== generation) return
          if (alive) {
            this.repoLeaseValidUntil = requestedAt + lease.ttlMs
            return
          }
          void this.reconfirmRepoLease()
        },
        () => {
          // Store unreachable: retry on the next beat. Tick start reclaims
          // once the store answers again.
        },
      )
    }, lease.renewalMs)
    this.repoLeaseHeartbeat.unref?.()
  }

  private stopRepoLeaseHeartbeat(): void {
    if (this.repoLeaseHeartbeat !== undefined) clearInterval(this.repoLeaseHeartbeat)
    this.repoLeaseHeartbeat = undefined
  }

  /** Durable record that this invocation found the repository held and
   * performed no claims, launches, or publications. The holder is resolved
   * from the repository record. Recorded once per yield period, not once per
   * retrying tick. */
  private async recordTickYielded(): Promise<void> {
    try {
      const record = await this.wiring.store.getRepo(this.repoIdentity).catch(() => null)
      const holder = record?.lease?.holder
      // Never a yield to ourselves: our own lapsed lease is resolved, not yielded to.
      if (holder === undefined || holder === this.runId || this.yieldedTo === holder) return
      this.yieldedTo = holder
      await this.repoView.appendRepo(this.repoIdentity, {
        actor: DISPATCHER,
        type: 'dispatcher.tick-yielded',
        payload: {
          run: this.runId,
          holder,
        },
      })
    } catch {
      // Presentation-only durable evidence; the yield behavior is unchanged.
    }
  }

  private async releaseRepoLease(): Promise<void> {
    // Invariant: once the store release is issued, no hosted harvest
    // repository write is issued, and every one issued earlier has settled.
    // Close the launch's fence synchronously, then drain its issued writes.
    const fence = this.hostedHarvestFence
    fence?.close()
    this.stopRepoLeaseHeartbeat()
    const holder = this.repoLeaseHolder
    this.repoLeaseHolder = undefined
    this.repoLeaseValidUntil = 0
    this.leaseGeneration++
    await fence?.settled()
    if (holder === undefined) return
    try {
      await this.wiring.store.releaseRepoLease(this.repoIdentity, holder)
    } catch {
      // Expiry fences an ambiguous release.
    }
  }

  private retirement?: {
    handoff: Handoff
    successor: string
    mode: 'drain' | 'cutover'
    startedAt: string
    deadline: string
    builds: Array<{ slug: string; instance: string }>
  }
  private yieldPending = false
  private presentationReleased = false
  private upgradeRetirementSettled = true
  private handledPreflightFailure?: string

  /** Called only inside the tick serialization boundary, before any new work. */
  private async acceptUpgradeYield(): Promise<boolean> {
    const launch = launchContext(this.opts.env)
    if (
      launch?.overlapVersion !== 1 ||
      this.watchStopped ||
      this.superseded ||
      this.repoLeaseHolder !== this.runId
    )
      return false
    const retirementPredecessor =
      launch.rollback?.predecessor ?? launch.recovery?.predecessor ?? launch.predecessor
    if (retirementPredecessor && !this.upgradeRetirementSettled)
      this.upgradeRetirementSettled = await recoverDispatchDrain(
        this.wiring.store,
        this.repoIdentity,
        retirementPredecessor,
        this.wiring.clock(),
        launch.rollback || launch.recovery ? this.runId : undefined,
      )
    const state = (await readDispatchUpgrade(this.wiring.store, this.repoIdentity)).value.runs[
      this.runId
    ]
    // A prior attempt may have committed acceptance before a read or build
    // authorization failed. Resume that decision before any repository work.
    if (state?.handoff && state.handoff.payload.lineage === launch.lineage)
      return this.adoptUpgradeYield(state.handoff)
    if (
      state?.failure &&
      state.prepared &&
      this.handledPreflightFailure !== state.failure.payload.correlation
    ) {
      this.handledPreflightFailure = state.failure.payload.correlation
      releasePreparedRuntime(state.prepared.payload.root, launch.launcherPid)
      releasePreparedRuntime(state.prepared.payload.root)
      await this.upgradeController?.stop()
      this.upgradeController = undefined
      await this.initializeAutomaticUpgrade()
    }
    const request = state?.request?.payload
    if (
      !request ||
      state.failure ||
      state.handoff ||
      request.lineage !== launch.lineage ||
      !this.currentConfig().config.upgrade.automatic
    ) {
      // A prepared target still awaiting its request: observe for it between
      // ticks. Arming reuses the read above and never accepts by itself.
      if (
        state?.prepared &&
        state.prepared.payload.lineage === launch.lineage &&
        !state.failure &&
        !state.handoff &&
        !state.request
      )
        this.armYieldObservation(state.prepared.payload.correlation, launch.lineage)
      this.abandonUpgradeYield()
      return false
    }
    const facts = (await readDispatcherRunFacts(this.wiring.store, this.repoIdentity, this.runId))
      .value
    if (facts.stopRequest) {
      this.abandonUpgradeYield()
      return false
    }
    if (!(await this.upgradeLeaseCurrent())) return false
    // No launch, claim, tick or target continuation may cross this boundary.
    this.yieldPending = true
    this.acceptingBuildLaunches = false
    this.cutoverRequested = true
    // Suspend local harvest durably before transferring repository authority.
    await this.stopLocalHarvest()
    // Hooks resume from durable progress under the successor.
    await this.stopHooks()
    // A hosted launch can still be provisioning when yield is requested.
    // Keep joining that continuation and detach as soon as its handle exists.
    while (this.harvestInFlight) {
      await this.stopHostedHarvest()
      await Promise.race([
        this.harvestInFlight,
        new Promise<void>((resolve) => setTimeout(resolve, 25)),
      ])
    }
    await this.dispatcher.stopProvisioning()
    if (!(await this.upgradeLeaseCurrent())) {
      if (!this.superseded) this.abandonUpgradeYield()
      return false
    }
    const startedAt = this.wiring.clock().toISOString()
    const deadline = new Date(
      Date.parse(startedAt) + this.currentConfig().config.policy.upgradeDrainSeconds * 1000,
    ).toISOString()
    const builds = [...this.activeBuildRuns]
      .filter(([, entry]) => entry.handle?.supervision === 'local-parent')
      .map(([slug, entry]) => ({ slug, instance: entry.instance }))
    const remoteBuilds = []
    for (const [slug, digest] of await this.repoView.getRepoBuildDigests(this.repoIdentity)) {
      if (!digest.executionOpen) continue
      const facts = (await readBuildFacts(this.wiring.store, slug)).value
      if (!facts.remoteWorkspace || !facts.open) continue
      const instance = facts.open.instance
      const runtime = facts.runnerAttaches.findLast((a) => a.instance === instance)?.runtime
      remoteBuilds.push({ slug, instance, ...(runtime ? { runtime } : {}) })
    }
    const handoff: Handoff = {
      correlation: request.correlation,
      run: request.run,
      lineage: request.lineage,
      from: request.from,
      to: request.to,
      root: request.root,
      cacheId: request.cacheId,
      target: request.target,
    }
    await this.wiring.releaseAccounts?.()
    let acceptanceError: unknown
    try {
      await this.repoView.appendRepo(this.repoIdentity, {
        actor: DISPATCHER,
        type: 'dispatcher.handoff-started',
        payload: {
          ...handoff,
          successor: request.successor,
          mode: request.mode,
          startedAt,
          deadline,
          builds,
          remoteBuilds,
        },
      })
    } catch (error) {
      acceptanceError = error
    }

    // An append can commit before its response is lost. Only durable state
    // decides whether repository authority must transfer. If this read fails,
    // keep admission closed; a later watch attempt adopts the durable acceptance
    // before it can tick, claim or launch again.
    const accepted = (await readDispatchUpgrade(this.wiring.store, this.repoIdentity)).value.runs[
      this.runId
    ]?.handoff
    if (accepted?.payload.correlation !== handoff.correlation) {
      this.abandonUpgradeYield()
      if (acceptanceError !== undefined)
        await this.repoView.appendRepo(this.repoIdentity, {
          actor: DISPATCHER,
          type: 'dispatcher.upgrade-failed',
          payload: {
            correlation: handoff.correlation,
            run: handoff.run,
            lineage: handoff.lineage,
            from: handoff.from,
            target: handoff.target,
            reason: createReadinessRedactor(this.opts.env)(
              acceptanceError instanceof Error
                ? acceptanceError.message
                : 'handoff preparation rejected',
            ),
          },
        })
      return false
    }
    return this.adoptUpgradeYield(accepted)
  }

  private yieldObservation?: { correlation: string; stop: AbortController }
  /** A preparation observed to its step limit is left to ordinary ticks, so
   * re-arming from a tick cannot extend the observation indefinitely. */
  private exhaustedYieldObservation?: string

  /** While this run has a prepared target outstanding, observe durable state
   * for its yield request between ticks at a bounded cadence, and attempt
   * acceptance through the same serialization as ticks. The observation only
   * decides when to call `acceptUpgradeYield()`, which re-reads and validates
   * durable state; ordinary tick cadence is unchanged. */
  private armYieldObservation(correlation: string, lineage: string): void {
    if (
      this.opts.once === true ||
      this.watchStopped ||
      this.superseded ||
      this.retirement !== undefined
    )
      return
    if (
      this.yieldObservation?.correlation === correlation ||
      this.exhaustedYieldObservation === correlation
    )
      return
    this.yieldObservation?.stop.abort()
    const stop = new AbortController()
    const observation = { correlation, stop }
    this.yieldObservation = observation
    // The sleep and the cancellation listen to the same stop sources, so an
    // interrupted sleep never becomes a back-to-back read.
    const signals = [stop.signal, this.opts.signal, this.inputStop.signal].filter(
      (signal): signal is AbortSignal => signal !== undefined,
    )
    void watchForYieldRequest({
      observe: () =>
        observeYield(this.wiring.store, this.repoIdentity, this.runId, correlation, lineage),
      accept: () =>
        this.serialize(async () => {
          if (this.retirement !== undefined || this.watchStopped || this.superseded) return
          await this.refreshConfig()
          await this.acceptUpgradeYield()
        }),
      sleep: (ms) => interruptibleSleep(ms, signals),
      signal: AbortSignal.any(signals),
    })
      .then((outcome) => {
        if (outcome === 'exhausted') this.exhaustedYieldObservation = correlation
      })
      .catch(() => {})
      .finally(() => {
        if (this.yieldObservation === observation) this.yieldObservation = undefined
      })
  }

  /** Repository authority may transfer only from a current holder. A record
   * naming another run, or no record, means a peer replaced us. An expired
   * lease that still names us is resolved like any other lapse. */
  private async upgradeLeaseCurrent(): Promise<boolean> {
    const lease = (await this.wiring.store.getRepo(this.repoIdentity))?.lease
    if (lease?.holder !== this.runId) {
      this.superseded = true
      return false
    }
    if (Date.parse(lease.expiresAt) > this.wiring.clock().getTime()) return true
    return await this.reconfirmRepoLease()
  }

  /** Reopen admission after a yield that did not durably transfer authority. */
  private abandonUpgradeYield(): void {
    if (!this.yieldPending) return
    // The joined local workflow is suspended, but subsequent ticks must be
    // able to resume it with a fresh shutdown signal.
    this.localHarvestShutdown = new AbortController()
    this.yieldPending = false
    this.cutoverRequested = false
    this.acceptingBuildLaunches = true
  }

  /** Enter retirement from the persisted acceptance, which may predate this tick. */
  private async adoptUpgradeYield(accepted: NonNullable<UpgradeRun['handoff']>): Promise<boolean> {
    const handoff = accepted.payload
    // Legacy cutovers do not have the negotiated overlap capture.
    if (
      handoff.run !== this.runId ||
      handoff.successor === undefined ||
      handoff.mode === undefined ||
      handoff.startedAt === undefined ||
      handoff.deadline === undefined ||
      handoff.builds === undefined
    )
      return false
    this.yieldPending = true
    this.acceptingBuildLaunches = false
    this.cutoverRequested = true
    for (const build of handoff.builds)
      await this.repoView.append(build.slug, {
        actor: DISPATCHER,
        type: 'execution.drain-authorized',
        payload: {
          correlation: handoff.correlation,
          run: this.runId,
          runtime: handoff.from,
          targetRuntime: handoff.to,
          instance: build.instance,
        },
      })
    await authorizeRemoteHandoffs(
      this.wiring.store,
      this.repoIdentity,
      undefined,
      new Set((handoff.remoteBuilds ?? []).map((build) => build.slug)),
    )
    this.retirement = {
      handoff: {
        correlation: handoff.correlation,
        run: handoff.run,
        lineage: handoff.lineage,
        from: handoff.from,
        to: handoff.to,
        root: handoff.root,
        cacheId: handoff.cacheId,
        target: handoff.target,
      },
      successor: handoff.successor,
      mode: handoff.mode,
      startedAt: handoff.startedAt,
      deadline: handoff.deadline,
      builds: handoff.builds,
    }
    this.yieldPending = false
    this.inputStop.abort()
    return true
  }

  private async retireGeneration(): Promise<void> {
    const retirement = this.retirement!
    await this.stopBuildExecutions('environment')
    await this.finishRendering()
    this.presentationReleased = true
    if (this.opts.kernelRunId === undefined) releaseDispatchPresentation()
    // Interactive kernels have no terminal authority. Their frontend must
    // acknowledge removal and joining of input/render work itself.
    if (this.opts.kernelRunId === undefined) {
      // Free the web port before the successor may bind it.
      await this.opts.releaseWeb?.()
      await this.repoView.appendRepo(this.repoIdentity, {
        actor: DISPATCHER,
        type: 'dispatcher.terminal-released',
        payload: retirement.handoff,
      })
    } else {
      for (;;) {
        const state = (await readDispatchUpgrade(this.wiring.store, this.repoIdentity)).value.runs[
          this.runId
        ]
        if (state?.released) break
        if (this.opts.signal?.aborted) break
        await new Promise<void>((resolve) => setTimeout(resolve, 50))
      }
    }
    await this.releaseRepoLease()
    const pending = new Map(retirement.builds.map((build) => [build.slug, build.instance]))
    const settle = async (
      slug: string,
      instance: string,
      outcome: 'drained' | 'suspended' | 'unknown',
    ) => {
      await this.repoView.append(slug, {
        actor: DISPATCHER,
        type: 'execution.drain-settled',
        payload: { correlation: retirement.handoff.correlation, instance },
      })
      await this.repoView.appendRepo(this.repoIdentity, {
        actor: DISPATCHER,
        type: 'dispatcher.drain-settled',
        payload: { ...retirement.handoff, slug, instance, outcome },
      })
      pending.delete(slug)
    }
    while (pending.size) {
      for (const [slug, instance] of pending)
        if (this.activeBuildRuns.get(slug)?.instance !== instance)
          await settle(slug, instance, 'drained')
      if (!pending.size) break
      if (
        retirement.mode === 'cutover' ||
        this.opts.signal?.aborted ||
        this.wiring.clock().getTime() >= Date.parse(retirement.deadline)
      )
        break
      // Read-only policy supervision: never another tick or config fan-out.
      try {
        // Deprecations were reported at startup/reload; this re-read stays quiet.
        // Layered with the checkout's local override file, like the snapshot.
        const path = join(this.opts.targetRepo, 'autobuild.toml')
        const config = await loadConfig(path, () => {})
        const { createRuntimeResolver } = await import('../ports/runner/routing')
        createRuntimeResolver(
          this.wiring.runtimes,
          config.roles,
          config.policy.sessionBudgetSeconds,
          config.accounts,
          config.profiles,
        )
        const deadline = new Date(
          Date.parse(retirement.startedAt) + config.policy.upgradeDrainSeconds * 1000,
        ).toISOString()
        if (deadline !== retirement.deadline) {
          await this.repoView.appendRepo(this.repoIdentity, {
            actor: DISPATCHER,
            type: 'dispatcher.drain-deadline',
            payload: { ...retirement.handoff, deadline },
          })
          retirement.deadline = deadline
        }
      } catch {
        /* Retain the last accepted policy. */
      }
      await new Promise<void>((resolve) => setTimeout(resolve, 250))
    }
    // Existing stop orders native suspension before process-group reaping.
    await this.stopBuildExecutions()
    for (const [slug, instance] of pending) {
      const execution = (await readBuildFacts(this.wiring.store, slug)).value.state
        .drainingExecutions?.[instance]
      const suspendedHere = execution?.suspended
      const ended = execution?.ended
      await settle(slug, instance, suspendedHere ? 'suspended' : ended ? 'drained' : 'unknown')
    }
    const settled = (await readDispatchUpgrade(this.wiring.store, this.repoIdentity)).value.runs[
      this.runId
    ]!
    if (settled.completed) return
    await this.repoView.appendRepo(this.repoIdentity, {
      actor: DISPATCHER,
      type: 'dispatcher.handoff-completed',
      payload: {
        ...retirement.handoff,
        successor: retirement.successor,
        mode: retirement.mode,
        startedAt: retirement.startedAt,
        endedAt: this.wiring.clock().toISOString(),
        drained: settled.drained,
        suspended: settled.suspended,
      },
    })
  }

  private async initializeAutomaticUpgrade(): Promise<void> {
    if (this.upgradeController) return
    const launch = launchContext(this.opts.env)
    if (!launch || this.opts.once || this.opts.repository || this.repoLeaseHolder !== this.runId)
      return
    await recordRuntimeRollback(this.wiring.store, this.repoIdentity, launch, this.runId)
    const upgrades = (await readDispatchUpgrade(this.wiring.store, this.repoIdentity)).value
    const hold = upgrades.holds[launch.lineage!]
    syncRollbackRetention(
      runtimeDirname(runtimeDirname(launch.runtimeRoot)),
      launch.lineage!,
      hold?.payload.failedRoot,
    )
    const retirementPredecessor =
      launch.rollback?.predecessor ?? launch.recovery?.predecessor ?? launch.predecessor
    this.upgradeRetirementSettled =
      !retirementPredecessor ||
      !upgrades.runs[retirementPredecessor]?.request ||
      !!upgrades.runs[retirementPredecessor]?.completed
    if (
      !this.handoffCompleted &&
      launch.predecessor &&
      !upgrades.runs[launch.predecessor]?.request
    ) {
      const previous = upgrades.runs[launch.predecessor]
      const handoff = previous?.handoff?.payload
      if (
        !handoff ||
        previous.completed ||
        handoff.lineage !== launch.lineage ||
        handoff.root !== launch.runtimeRoot
      )
        throw new Error('successor has no matching durable handoff')
      await this.repoView.appendRepo(this.repoIdentity, {
        actor: DISPATCHER,
        type: 'dispatcher.handoff-completed',
        payload: { ...handoff, successor: this.runId },
      })
      this.handoffCompleted = true
    }
    if (this.upgradeController) return
    const redact = createReadinessRedactor(this.opts.env)
    const inspectStore = async () =>
      (await this.wiring.store.inspectDispatcherOverlap?.(AbortSignal.timeout(30_000)))?.evidence
    let failedStoreEvidence = Object.values(upgrades.runs).some((state) => state.failure)
      ? await inspectStore().catch(() => undefined)
      : undefined
    this.upgradeController = new DispatchUpgradeController({
      run: this.runId,
      lineage: launch.lineage!,
      from: runtimeIdentity(),
      runningBunTag: (await readDistributionIdentity(distributionRoot())).bunTag,
      reservationOwner: launch.launcherPid,
      resolved: upgrades.runs[this.runId]?.resolved,
      currentKey:
        (launch.recovery?.predecessor ?? launch.predecessor)
          ? upgrades.runs[(launch.recovery?.predecessor ?? launch.predecessor)!]?.handoff?.payload
              .target.key
          : launch.sourceLaunch?.baseline,
      storeChangedSinceFailure: async () => {
        const evidence = await inspectStore().catch(() => undefined)
        const changed =
          failedStoreEvidence !== undefined &&
          evidence !== undefined &&
          evidence !== failedStoreEvidence
        if (evidence !== undefined) failedStoreEvidence = evidence
        return changed
      },
      hold,
      clearHold: () =>
        syncRollbackRetention(runtimeDirname(runtimeDirname(launch.runtimeRoot)), launch.lineage!),
      failedKeys: Object.values(upgrades.runs).flatMap((state) =>
        state.failure && state.failure.payload.lineage === launch.lineage
          ? [state.failure.payload.target.key]
          : [],
      ),
      enabled: () =>
        !this.stopped &&
        this.holdsRepoAuthority() &&
        this.currentConfig().config.upgrade.automatic &&
        this.upgradeRetirementSettled,
      resolve: (signal) =>
        resolveUpgradeTarget({
          checkout: this.opts.targetRepo,
          base: this.currentConfig().config.baseBranch,
          originalInstall: launch.originalInstall!,
          sourceLaunch: launch.sourceLaunch,
          forge: this.wiring.forge,
          exec: this.exec,
          signal,
        }),
      prepare: (target, signal) =>
        prepareUpgrade({ target, checkout: this.opts.targetRepo, signal, env: this.opts.env }),
      redact,
      append: (event) => this.repoView.appendRepo(this.repoIdentity, event),
      cutover: (handoff: Handoff) =>
        this.serialize(async () => {
          if (
            this.stopped ||
            this.superseded ||
            !this.currentConfig().config.upgrade.automatic ||
            this.repoLeaseHolder !== this.runId
          )
            return false
          if (launch.overlapVersion !== 1)
            throw new Error(
              'launcher lacks overlapping preflight supervision; manual restart required',
            )
          await this.repoView.appendRepo(this.repoIdentity, {
            actor: DISPATCHER,
            type: 'dispatcher.target-prepared',
            payload: handoff,
          })
          this.armYieldObservation(handoff.correlation, launch.lineage!)
          return true
        }),
    })
    this.opts.signal?.addEventListener(
      'abort',
      () => {
        void this.upgradeController?.stop()
      },
      { once: true },
    )
    this.upgradeController.start()
  }

  /** The single `--once` pass: one tick, its drain, settlement publication,
   * and one delivery pass per configured hook. */
  private async onePass(): Promise<void> {
    // Prepare tickets before the background triage read and single tick.
    const initial = await this.prepareTickets()
      .then(() => {
        this.triageSampler?.poke()
        return this.dispatcherTick(true)
      })
      .catch(async (error: unknown) => {
        if (isRepositoryAuthorityLapse(error)) {
          await this.settleAuthorityLapse()
          return emptyTickReport()
        }
        // A bounded invocation's work deadline cancelled the tick: a budget
        // stop, never a tick failure.
        if (this.budgetStopped()) return emptyTickReport()
        if (error instanceof FatalTicketPreparationError) throw error.cause
        await this.reportTickFailure(error)
        if (this.forgePublicationFailed || this.pendingTickFailure !== undefined) throw error
        throw new DispatchTickFailedError(error)
      })
    const initialPrinted = this.printReport(initial, false)
    await this.drainInFlight()
    // Tail stage: a spent invocation budget publishes nothing new; the next
    // invocation reports these settlements.
    const settledReports =
      this.opts.invocationBudget !== undefined && this.pastDeadline()
        ? []
        : await this.publishSettlementReports()
    let settledPrinted = false
    for (const report of settledReports) {
      settledPrinted = this.printReport(report, false) || settledPrinted
    }
    // A pass the work deadline cut short is reported by bounded teardown,
    // never as idle.
    if (!initialPrinted && !settledPrinted && !this.budgetStopped()) {
      this.printReport(emptyTickReport())
    }
    // One delivery pass per configured hook; the next invocation retries.
    if (!this.pastDeadline()) await this.drainHooksOnce()
  }

  /** The bounded `--once` pass (hosted cron). The work pass runs under the
   * budget's work signal and is abandoned, not awaited, at the work deadline.
   * Teardown then runs as two independent racers bounded by the cleanup
   * deadline — durable provisioning abandonment beside the optional steps,
   * so a stall in one cannot skip the other — and the repository lease
   * release is bounded by the hard deadline. */
  private async boundedPass(budget: InvocationBudget): Promise<void> {
    try {
      this.startInput()
      this.startRendering()
      if (this.pastDeadline()) {
        this.deadlineStop = true
        return
      }
      const pass = await untilAborted(
        withInvocationSignal(budget.work, () => this.onePass()),
        budget.work,
      )
      if (!pass.settled || this.pastDeadline()) this.deadlineStop = true
    } finally {
      await this.boundedTeardown(budget)
    }
  }

  /** The deferral hint's late-write scope: one write under the cleanup
   * signal, refused once that deadline has passed. */
  private teardownWrite(budget: InvocationBudget) {
    return <T>(write: () => Promise<T>): Promise<T> =>
      budget.cleanup.aborted
        ? Promise.reject(budget.cleanup.reason)
        : withInvocationSignal(budget.cleanup, write)
  }

  private boundedTeardown(budget: InvocationBudget): Promise<void> {
    return withCallerStage('teardown', () => this.boundedTeardownInScope(budget))
  }

  private async boundedTeardownInScope(budget: InvocationBudget): Promise<void> {
    // Whether or not the deadline fired, no launch may start during
    // teardown: provisioning abandonment runs beside execution teardown.
    this.onWorkDeadline()
    // Runner starts the work deadline cut mid-flight settle their execution
    // leases (fence, exact-holder release) and carry the launch in the
    // deferred-work hint while the repository lease is still held.
    const starts = untilAborted(
      withInvocationSignal(budget.cleanup, async () => {
        for (const line of await this.dispatcher.settleCutStarts()) this.say(line)
      }),
      budget.cleanup,
    )
    // The cut pass's lines print now; its advisory writes race beside the
    // other cleanup, so a stalled write never postpones unrelated teardown.
    const summary = this.reportCutPass(budget, starts)
    const provisioning = untilAborted(
      withInvocationSignal(budget.cleanup, () => this.dispatcher.stopProvisioning()),
      budget.cleanup,
    )
    // The pass's one pass-state write (#1493), once every late carry is known.
    const passState = untilAborted(
      withInvocationSignal(budget.cleanup, async () => {
        await Promise.allSettled([starts, provisioning])
        await this.dispatcher.persistPassState()
        const failure = this.dispatcher.passStateFailure()
        if (failure !== undefined) this.warn(`pass state not recorded: ${failure}`)
      }),
      budget.cleanup,
    ).catch((error: unknown) =>
      this.warn(`pass state not recorded: ${formatDispatcherError(error)}`),
    )
    const optional = untilAborted(
      withInvocationSignal(budget.cleanup, async () => {
        this.localHarvestShutdown.abort()
        await this.stopHooks()
        await this.stopBuildExecutions()
        await this.stopLocalHarvest()
        await this.stopHostedHarvest()
        await this.finishRendering()
      }),
      budget.cleanup,
    )
    const cleanup = await Promise.allSettled([provisioning, optional, summary, starts, passState])
    await untilAborted(
      withInvocationSignal(budget.final, () => this.releaseRepoLease()),
      budget.final,
    )
    const failed = cleanup.find((result) => result.status === 'rejected')
    if (failed !== undefined) throw failed.reason
  }

  /** A pass the work deadline abandoned before its report printed (#1409):
   * name the stage and part in flight and print the stages so far, at once;
   * then, as a teardown racer bounded by the cleanup deadline, record where
   * the pass's loops reached and close the still-open tick boundary with
   * that partial summary, so `ab repository status` shows it. Never rejects:
   * a concurrent abandoned publication may already have closed the boundary. */
  private reportCutPass(budget: InvocationBudget, starts: Promise<unknown>): Promise<void> {
    const writes: Promise<void>[] = []
    const write = (what: string, run: () => Promise<unknown>) =>
      writes.push(
        untilAborted(run(), budget.cleanup).then(
          () => undefined,
          (error: unknown) => this.warn(`${what} not recorded: ${formatDispatcherError(error)}`),
        ),
      )
    // Positions and carries reach the pass state teardown writes beside this.
    write('janitor visit samples', () => this.dispatcher.persistJanitorVisits())
    const cut = this.stagesPrinted ? undefined : this.dispatcher.passReport()
    const places = cut?.places
    if (places !== undefined && places.length > 0) {
      this.printStages(places)
      const janitor = this.dispatcher.janitorPassSummary()
      if (janitor !== undefined) this.printJanitor(janitor)
      if (this.tickStartedAt !== undefined) {
        write('partial pass summary', async () => {
          // The closed tick counts the starts teardown carried.
          await starts.catch(() => {})
          const partial = this.dispatcher.passReport()
          if (partial === undefined) return
          const {
            queued: _queued,
            janitorDiagnostics: _janitorDiagnostics,
            blockedDiagnostics: _blockedDiagnostics,
            ticketDiagnostics: _ticketDiagnostics,
            creationDiagnostics: _creationDiagnostics,
            dependencyDiagnostics: _dependencyDiagnostics,
            agentContextDiagnostics: _agentContextDiagnostics,
            deferredDiagnostics: _deferredDiagnostics,
            ...counters
          } = partial
          if (counters.places !== undefined) counters.places = boundPlaceRecords(counters.places)
          const janitor = this.dispatcher.janitorPassSummary()
          await this.teardownWrite(budget)(() =>
            this.finishTick(
              {
                outcome: 'completed',
                counters: { ...counters, ...(janitor !== undefined ? { janitor } : {}) },
              },
              [],
            ),
          )
        })
      }
    }
    return Promise.all(writes).then(() => undefined)
  }

  async run(): Promise<void> {
    // Before the `--once` branch, so both modes report it exactly once.
    this.reportRoleDiagnostics()
    if (!this.opts.repository) {
      const missing = this.missingAccounts(this.wiring.inspectAccounts?.() ?? this.opts.env)
      if (missing.length) throw new MissingAccountCredentialsError(missing)
    }
    const budget = this.opts.once === true ? this.opts.invocationBudget : undefined
    if (budget === undefined) return this.supervise()
    if (budget.work.aborted) this.onWorkDeadline()
    else budget.work.addEventListener('abort', this.onWorkDeadline, { once: true })
    try {
      await this.supervise(budget)
    } finally {
      budget.work.removeEventListener('abort', this.onWorkDeadline)
      // The initial claim request failed, possibly after the server committed
      // it. The release is exact-holder, so it is harmless when nothing was
      // committed and never touches a peer's lease.
      if (this.repoLeaseClaimAmbiguous && this.repoLeaseHolder === undefined) {
        await untilAborted(
          withInvocationSignal(budget.final, () =>
            this.wiring.store.releaseRepoLease(this.repoIdentity, this.runId).catch(() => {}),
          ),
          budget.final,
        )
      }
    }
  }

  private async supervise(budget?: InvocationBudget): Promise<void> {
    // Repository supervisor lease (§12): two invocations for one repository
    // never both act. A losing invocation records the yield and performs no
    // claims, launches, or publications. The holder is the invocation's
    // journaling run id — the same string every journal payload carries.
    const holder = this.runId
    if (!(await this.ensureRepoLease(holder))) {
      if (budget !== undefined && this.budgetStopped()) {
        // The claim was cut off by the work deadline, not refused by a peer.
        this.deadlineStop = true
        return
      }
      await this.recordTickYielded()
      if ((!this.dashboard && this.opts.kernelRunId === undefined) || this.opts.once) {
        const peer = (await this.wiring.store.getRepo(this.repoIdentity).catch(() => null))?.lease
          ?.holder
        const liveness = await readDispatcherLiveness(
          this.wiring.store,
          this.repoIdentity,
          this.wiring.clock(),
        ).catch(() => null)
        const message = `tick yielded: repository held by ${liveness?.dispatcher.holder ? formatDispatcherIdentity(liveness.dispatcher.holder) : (peer ?? 'another invocation')}`
        this.warn(message)
      }
      if (this.opts.once === true) return
      // Watch mode stays alive and retries the claim at every tick.
    }
    const capacity = this.currentConfig().config.capacity
    if (this.opts.once) {
      if (!this.dashboard) {
        this.say(`ab dispatch — one pass over ${this.opts.targetRepo} (capacity ${capacity})`)
      }
      if (budget !== undefined) return this.boundedPass(budget)
      // Render BEFORE the tick and until the drain finishes, so the operator
      // watches the initial pass's builds change state while they run. The
      // render loop only reads: `--once` still calls tick() exactly ONCE, so
      // it never claims a ticket that becomes Ready mid-drain.
      try {
        this.startInput()
        this.startRendering()
        // Invocation bound: an already-passed deadline skips the tick and the
        // drain entirely — teardown in `finally` still runs, so the repository
        // lease and any provisioning state are released for the next
        // invocation.
        if (this.pastDeadline()) return
        await this.onePass()
      } finally {
        this.localHarvestShutdown.abort()
        await this.stopHooks()
        await this.stopBuildExecutions()
        await this.stopLocalHarvest()
        await this.stopHostedHarvest()
        // Signal provisioning continuations and release their leases before
        // the repository lease, so the next supervisor adopts immediately.
        await this.dispatcher.stopProvisioning()
        await this.finishRendering()
        await this.releaseRepoLease()
      }
      return
    }

    const intervalMs = this.opts.intervalMs ?? DEFAULT_INTERVAL_MS
    const delay =
      this.opts.sleep ??
      ((ms: number) => interruptibleSleep(ms, [this.opts.signal, this.inputStop.signal]))
    // Local stores only: between successful ticks, reread the repository wake
    // head once a second and start the next tick early when it moved.
    const wakeCheckMs = localWakeCheckMs({
      storeRef: this.wiring.storeRef,
      sleepInjected: this.opts.sleep !== undefined,
      ...(this.opts.wakeCheckMs !== undefined ? { wakeCheckMs: this.opts.wakeCheckMs } : {}),
    })
    const readWakeHead = () => this.wiring.store.getRepoWakeHead(this.repoIdentity)
    if (!this.dashboard) {
      this.say(
        `ab dispatch — watching ${this.opts.targetRepo} (capacity ${capacity}, ` +
          `every ${Math.round(intervalMs / 1000)}s) — Ctrl-C to stop`,
      )
    }
    try {
      this.startInput()
      this.startRendering()
      this.startUpgradeChecks()
      let startup = true
      // Triage counts are sampled between ticks, never inside one: the read
      // runs in the background and the next publication carries its value.
      // Both wait until the ticket source is prepared.
      if (this.ticketsPrepared || this.wiring.prepareTickets === undefined)
        this.triageSampler?.poke()
      while (!this.watchStopped && !this.superseded) {
        let failed = false
        // Read at tick start, never after it, so a wake that lands mid-tick
        // still ends the following sleep early.
        let baseline: string | undefined
        try {
          await this.prepareTickets()
          if (wakeCheckMs !== undefined) baseline = await readWakeHead().catch(() => undefined)
          const report = await this.dispatcherTick(startup)
          this.printReport(report, this.harvestInFlight === undefined)
          startup = false
        } catch (error) {
          if (this.forgePublicationFailed) throw error
          if (error instanceof FatalTicketPreparationError) throw error.cause
          if (isRepositoryAuthorityLapse(error)) {
            await this.settleAuthorityLapse()
          } else {
            failed = true
            await this.reportTickFailure(error)
          }
        }
        if (this.ticketsPrepared) this.triageSampler?.poke()
        await this.syncHooks()
        if (this.watchStopped || this.superseded) break
        if (failed || this.pendingTickFailure) {
          await delay(Math.max(intervalMs, 1000))
        } else if (wakeCheckMs !== undefined && baseline !== undefined) {
          await sleepUntilWake({
            ms: intervalMs,
            checkMs: wakeCheckMs,
            baseline,
            readHead: readWakeHead,
            delay,
            now: () => Date.now(),
            stopped: () =>
              this.watchStopped ||
              this.superseded ||
              this.opts.signal?.aborted === true ||
              this.inputStop.signal.aborted,
          })
        } else {
          await delay(intervalMs)
        }
      }
      if (this.superseded) {
        this.warn('dispatcher superseded by another invocation — detaching')
      }
    } finally {
      this.localHarvestShutdown.abort()
      this.yieldObservation?.stop.abort()
      await this.upgradeController?.stop()
      await this.stopHooks()
      if (this.retirement) {
        await this.retireGeneration()
      } else {
        await this.stopBuildExecutions()
        await this.stopLocalHarvest()
        await this.stopHostedHarvest()
        // Signal provisioning continuations and release their leases before
        // the repository lease, so the next supervisor adopts immediately.
        await this.dispatcher.stopProvisioning()
        // Stop input and join teardown work first so every result that becomes
        // reportable at that boundary is included. Local harvest suspension
        // is durable before lease release.
        await this.finishRendering()
        for (const report of await this.publishSettlementReports()) {
          this.printReport(report, false)
        }
        await this.releaseRepoLease()
      }
    }
    // The finished interactive frame stays on screen; never append a late line
    // beneath it. Plain mode retains its historical shutdown line.
    if (!this.dashboard) this.say('ab dispatch stopped')
  }
}

/** Origin-mode startup: fetch autobuild.toml from the repository through the
 * forge — the default branch first (baseBranch is itself config), then the
 * configured base branch when one is set. The final parse is the startup
 * Config; both reads share one memoized GitHubForge. */
async function fetchOriginModeConfig(
  opts: DispatchOpts,
  transport?: GitHubRequest,
): Promise<{
  content: string
  config: Config
  /** Deprecation lines of the returned (startup) file, collected unwritten. */
  deprecations: readonly string[]
}> {
  const repository = normalizeGitRemoteUrl(opts.repository!)
  const label = `${repository}/autobuild.toml`
  const forge = new GitHubForge({
    env: opts.env,
    repository,
    exec: opts.exec,
    ...(transport !== undefined
      ? { transport }
      : opts.invocationBudget !== undefined
        ? { fetchFn: budgetedFetch() }
        : {}),
  })
  const readFile = forge.readFile
  if (readFile === undefined) {
    throw new Error('the github forge does not implement readFile — this is a wiring bug')
  }
  const content = await readFile.call(forge, 'autobuild.toml').catch((error: unknown) => {
    if (error instanceof GitHubApiError && error.status === 404) {
      throw new Error(
        `${label}: not found on the repository's default branch — origin-mode dispatch ` +
          'reads autobuild.toml from the forge (SPEC §8.2, §16.1)',
      )
    }
    throw error
  })
  const deprecations: string[] = []
  const parsed = parseConfig(content, label, (line) => deprecations.push(line))
  if (parsed.baseBranch === undefined || parsed.baseBranch === '') {
    return { content, config: parsed, deprecations }
  }
  const branchContent = await readFile
    .call(forge, 'autobuild.toml', parsed.baseBranch)
    .catch((error: unknown) => {
      if (error instanceof GitHubApiError && error.status === 404) {
        throw new Error(
          `${label}: not found at configured baseBranch ${JSON.stringify(parsed.baseBranch)} — ` +
            'commit autobuild.toml to the base branch before dispatching in origin mode',
        )
      }
      throw error
    })
  const branchLabel = `${label}@${parsed.baseBranch}`
  const branchDeprecations: string[] = []
  const config = parseConfig(branchContent, branchLabel, (line) => branchDeprecations.push(line))
  return { content: branchContent, config, deprecations: branchDeprecations }
}

/** Loopback hosts where a plain-http store origin is accepted: it names the
 * operator's own machine (local development, integration harnesses), never a
 * network hop that would carry the bearer token in the clear. */
const LOOPBACK_STORE_HOSTS = new Set(['localhost', '127.0.0.1', '[::1]'])

function acceptableOriginModeStore(storeRef: string): boolean {
  if (/^https:\/\//i.test(storeRef)) return true
  if (!/^http:\/\//i.test(storeRef)) return false
  try {
    return LOOPBACK_STORE_HOSTS.has(new URL(storeRef).hostname)
  } catch {
    return false
  }
}

/** Origin-mode repo state: the identity is the normalized origin; local
 * scratch (state root, worktree root) lives under a per-origin temp directory
 * and the store MUST be remote HTTPS — except a loopback http origin, which
 * names the operator's own machine (local development, integration harnesses).
 * Requirements are validated here so a misconfigured origin-mode launch fails
 * before any side effect. */
async function resolveOriginModeState(
  opts: DispatchOpts,
  configStore?: string,
): Promise<RepoStatePaths> {
  const identity = normalizeGitRemoteUrl(opts.repository!)
  const selectedStore = opts.storeRef?.trim() || opts.env.AB_STORE?.trim() || configStore
  if (selectedStore === undefined || !acceptableOriginModeStore(selectedStore)) {
    throw new Error(
      'origin-mode dispatch requires an HTTPS BuildStore — set AB_STORE (or --store) to the hosted Store URL',
    )
  }
  if (!projectToken(selectedStore, identity, opts.env)) {
    throw new Error(
      'origin-mode dispatch requires a project credential; run ab connect or set AB_TOKEN',
    )
  }
  // Checkout-less hosts (serverless functions, sandboxes) have no gh CLI and
  // no keyring, and the only workspace provider origin mode can run —
  // vercel-sandbox — injects this same credential for publication, so origin
  // mode requires an exported token: the gh fallback is a checkout-mode
  // convenience only.
  if (githubTokenFromEnv(opts.env) === undefined) {
    throw new Error('origin-mode dispatch requires GITHUB_TOKEN or GH_TOKEN for the GitHub API')
  }
  const scratch = join(
    tmpdir(),
    'autobuild',
    createHash('sha256').update(identity).digest('hex').slice(0, 16),
  )
  await mkdir(scratch, { recursive: true })
  return resolveRepoStatePaths({
    repo: identity,
    configStore,
    checkout: scratch,
    ...(opts.storeRef !== undefined ? { storeRef: opts.storeRef } : {}),
    ...(opts.env.AB_STORE !== undefined ? { envStore: opts.env.AB_STORE } : {}),
  })
}

/**
 * Entry point (§8.2). Loads the repo's config — whose required [tickets]
 * table selects the TicketSource and names its ready state. A file source with
 * no `dir` still defaults to `.autobuild/tickets` (§13). Then wires the ports
 * and runs until one pass finishes (`--once`) or `opts.signal` aborts (SIGINT).
 *
 * Origin mode (AUT-302): `opts.repository` (CLI `--repository`, env
 * `AB_REPOSITORY`) serves a repository with NO local checkout. The startup
 * config is fetched from the forge (default branch, then the configured
 * `baseBranch`), the store must be remote HTTPS, and the identity — not a
 * path — is the served repository.
 */
export async function abDispatch(opts: DispatchOpts): Promise<void> {
  // The invocation deadline also bounds every hosted retry this run causes.
  const run = () =>
    opts.deadlineAt === undefined
      ? abDispatchInScope(opts)
      : withRemoteRetryDeadline(opts.deadlineAt, () => abDispatchInScope(opts))
  // Hosted requests name their caller: a viewer is an operator client; a
  // direct kernel entry with no caller yet is a dispatcher.
  if (opts.viewer) return withStoreCaller(DISPATCH_VIEWER_CALLER, run)
  if (currentStoreCaller() === undefined) return withStoreCaller({ kind: 'dispatcher' }, run)
  return run()
}

/** An in-process harvest runner's store, attributed to the execution even
 * for the dispatcher-issued append that ends it. */
const harvestRunnerCaller = (harvest: string, execution: string): StoreCaller => ({
  kind: 'runner',
  runner: 'harvest',
  harvest,
  execution,
})

const DISPATCH_VIEWER_CALLER: StoreCaller = {
  kind: 'operator',
  client: 'cli',
  command: 'dispatch-viewer',
}

async function abDispatchInScope(opts: DispatchOpts): Promise<void> {
  if (opts.kernelRunId === undefined && !launchContext(opts.env)) {
    opts = { ...opts, ...(await selectDispatchMode(opts)) }
  }
  // A viewer is an operator reading another process's run, even when mode
  // selection (dispatcher work) chose it.
  if (opts.viewer) return withStoreCaller(DISPATCH_VIEWER_CALLER, () => runDispatchViewer(opts))
  if (opts.dispatchedBy !== undefined) throw new Error('--dispatched-by requires --viewer')
  const budget = opts.invocationBudget
  if (budget === undefined) return dispatchKernelPath(opts)
  if (opts.once !== true) throw new Error('invocationBudget requires a one-pass (--once) dispatch')
  if (opts.deadlineAt !== undefined && opts.deadlineAt !== budget.workDeadlineAt) {
    throw new Error('invocationBudget: an explicit deadlineAt must equal its work deadline')
  }
  if (budget.work.aborted) throw new InvocationBudgetExhaustedError()
  const bounded: DispatchOpts = { ...opts, deadlineAt: budget.workDeadlineAt }
  try {
    // Startup and the whole work pass carry the work signal: every builtin
    // adapter request they make is cancelled at the work deadline. Teardown
    // re-enters with its own signals.
    await withInvocationSignal(budget.work, () => dispatchKernelPath(bounded))
  } catch (error) {
    // A budget stop after `run-started` returns normally from the kernel, so
    // an error escaping here past the work deadline happened before the run
    // started: nothing durable was claimed.
    if (budget.work.aborted && !(error instanceof InvocationBudgetExhaustedError)) {
      throw new InvocationBudgetExhaustedError(undefined, { cause: error })
    }
    throw error
  }
}

/** The viewer half of `abDispatch`: an operator client reading the run
 * another process dispatches. */
async function runDispatchViewer(opts: DispatchOpts): Promise<void> {
  if (opts.repository !== undefined)
    throw new Error('--viewer requires a local checkout; omit --repository')
  if (opts.intake !== undefined) throw new Error('--viewer cannot set startup intake')
  if (opts.dispatchedBy !== undefined && !opts.dispatchedBy.trim())
    throw new Error('--dispatched-by requires a nonblank label')
  const state = await resolveRepoState({
    targetRepo: opts.targetRepo,
    exec: opts.exec,
    ...(opts.storeRef !== undefined ? { storeRef: opts.storeRef } : {}),
    ...(opts.env.AB_STORE !== undefined ? { envStore: opts.env.AB_STORE } : {}),
  })
  const env = {
    ...opts.env,
    AB_STORE: state.storeRef,
    ...(isRemoteStoreRef(state.storeRef)
      ? { AB_TOKEN: projectToken(state.storeRef, state.repo, opts.env) }
      : {}),
  }
  const web = await startOptionalDispatchWeb(opts, opts.repo ?? state.repo, {
    localStateRoot: state.localStateRoot,
    kind: 'viewer',
  })
  let opened: ReturnType<typeof openStoreForRepoState> | undefined
  try {
    opened = openStoreForRepoState(state, { env })
    const interactive =
      opts.plain !== true && opts.terminal?.interactive === true && opts.input !== undefined
    // Without a TTY the web UI is the only presentation: the viewer reads
    // exactly as it would, and its text frames are discarded.
    const plainOutput = web !== undefined ? () => {} : opts.stdout
    const store = opened
    web?.attachStore(store.store)
    await new DispatchFrontend({
      viewer: { ...(opts.dispatchedBy !== undefined ? { dispatchedBy: opts.dispatchedBy } : {}) },
      repo: opts.repo ?? state.repo,
      checkout: state.checkout,
      store: store.store,
      storeRef: store.storeRef,
      env,
      terminal: opts.terminal ?? {
        columns: 100,
        rows: 24,
        interactive: false,
        write: () => {},
        modes: createTerminalModeController(
          () => {},
          () => {},
        ),
      },
      input: opts.input ?? { start: () => () => {} },
      ...(!interactive ? { plainOutput } : {}),
      ...(web !== undefined ? { web: { dispatch: web } } : {}),
      controlTickets: () =>
        lazyTicketSource(() =>
          openTicketSource(
            {
              targetRepo: state.checkout,
              exec: opts.exec,
              env,
              storeRef: store.storeRef,
              stdout: opts.stdout,
            },
            'ab merge',
          ),
        ),
      once: opts.once === true,
      ...(opts.intervalMs !== undefined ? { intervalMs: opts.intervalMs } : {}),
      ...(opts.signal !== undefined ? { signal: opts.signal } : {}),
      ...(opts.resolveDashboardRenderer !== undefined
        ? { resolveDashboardRenderer: opts.resolveDashboardRenderer }
        : {}),
    }).run()
  } finally {
    await web?.close()
    await opened?.store.close()
  }
}

/** `abDispatch` after the viewer branch: origin config, repository state,
 * the interactive frontend, or the in-process kernel. */
async function dispatchKernelPath(opts: DispatchOpts): Promise<void> {
  if (opts.wire !== undefined && opts.nonStoreWire !== undefined) {
    throw new Error('dispatch wire and nonStoreWire are mutually exclusive')
  }
  const explicitOriginStore = opts.storeRef?.trim() || opts.env.AB_STORE?.trim()
  if (
    opts.repository !== undefined &&
    explicitOriginStore &&
    !acceptableOriginModeStore(explicitOriginStore)
  ) {
    throw new Error(
      'origin-mode dispatch requires an HTTPS BuildStore — set AB_STORE (or --store) to the hosted Store URL',
    )
  }
  const originConfig =
    opts.repository !== undefined
      ? await fetchOriginModeConfig(opts, opts.originConfigTransport)
      : undefined
  const state =
    opts.repository !== undefined
      ? await resolveOriginModeState(opts, originConfig?.config.store?.url)
      : await resolveRepoState({
          targetRepo: opts.targetRepo,
          exec: opts.exec,
          ...(opts.storeRef !== undefined ? { storeRef: opts.storeRef } : {}),
          ...(opts.env.AB_STORE !== undefined ? { envStore: opts.env.AB_STORE } : {}),
        })
  // Normalize once, then use these exact values for config/tickets/repository
  // identity, store wiring, worktrees, and every session's AB_STORE.
  // `targetRepo` stays the FILESYSTEM checkout (or origin-mode scratch root);
  // `repo` is the store-keyed identity.
  const resolvedOpts: DispatchOpts = {
    ...opts,
    targetRepo: state.checkout,
    env: {
      ...opts.env,
      AB_STORE: state.storeRef,
      ...(isRemoteStoreRef(state.storeRef)
        ? { AB_TOKEN: projectToken(state.storeRef, state.repo, opts.env) }
        : {}),
    },
    storeRef: state.storeRef,
    repo: opts.repo ?? state.repo,
  }

  // Interactive production dispatch is two programs. Resolve/open only the
  // Store in the terminal owner; config, plugins, adapters, runners, and ticket
  // I/O are constructed by the supervised private child. Explicit node-land
  // actions lazily open the ticket source to recheck completeness. Injected
  // wiring remains the direct test/embedding seam, and every plain/non-TTY
  // invocation stays on the byte-compatible in-process kernel path below.
  if (
    resolvedOpts.kernelRunId === undefined &&
    resolvedOpts.wire === undefined &&
    resolvedOpts.nonStoreWire === undefined &&
    resolvedOpts.plain !== true &&
    resolvedOpts.terminal?.interactive === true &&
    resolvedOpts.input !== undefined
  ) {
    if (opts.repository !== undefined) {
      throw new Error(
        'origin-mode dispatch (--repository) is a serverless workhorse and cannot run the ' +
          'interactive dashboard: pass --plain or run it without a TTY',
      )
    }
    const web = await startOptionalDispatchWeb(resolvedOpts, state.repo, {
      localStateRoot: state.localStateRoot,
      kind: 'dispatch',
    })
    let opened: ReturnType<typeof openStoreForRepoState> | undefined
    try {
      opened = openStoreForRepoState(state, { env: resolvedOpts.env })
      const store = opened
      web?.attachStore(store.store)
      const frontend = new DispatchFrontend({
        repo: state.repo,
        checkout: state.checkout,
        storeRef: store.storeRef,
        store: store.store,
        ...(web !== undefined ? { web: { dispatch: web } } : {}),
        controlTickets: () =>
          lazyTicketSource(() =>
            openTicketSource(
              {
                targetRepo: state.checkout,
                exec: resolvedOpts.exec,
                env: resolvedOpts.env,
                storeRef: store.storeRef,
                stdout: resolvedOpts.stdout,
              },
              'ab merge',
            ),
          ),
        env: resolvedOpts.env,
        terminal: resolvedOpts.terminal,
        input: resolvedOpts.input,
        once: resolvedOpts.once === true,
        ...(resolvedOpts.intervalMs !== undefined ? { intervalMs: resolvedOpts.intervalMs } : {}),
        ...(resolvedOpts.intake !== undefined ? { intake: resolvedOpts.intake } : {}),
        ...(resolvedOpts.defaultAutoMerge !== undefined
          ? { defaultAutoMerge: resolvedOpts.defaultAutoMerge }
          : {}),
        ...(resolvedOpts.signal !== undefined ? { signal: resolvedOpts.signal } : {}),
        ...(resolvedOpts.resolveDashboardRenderer !== undefined
          ? { resolveDashboardRenderer: resolvedOpts.resolveDashboardRenderer }
          : {}),
      })
      await frontend.run()
    } finally {
      await web?.close()
      await opened?.store.close()
    }
    return
  }

  // The plain kernel's web UI binds before config, wiring and any lease, and
  // is fed by the repository view's own journal refreshes.
  const web = await startOptionalDispatchWeb(
    resolvedOpts,
    state.repo,
    opts.repository === undefined
      ? { localStateRoot: state.localStateRoot, kind: 'dispatch' }
      : undefined,
  )
  if (web !== undefined) resolvedOpts.releaseWeb = web.close
  try {
    await runDispatchKernel(opts, resolvedOpts, state, originConfig, web)
  } finally {
    await web?.close()
  }
}

/** Bind `--web` when requested. `record` publishes the checkout's local web
 * runtime record; origin-mode dispatch passes none. */
async function startOptionalDispatchWeb(
  opts: DispatchOpts,
  repo: string,
  record?: { localStateRoot: string; kind: 'dispatch' | 'viewer' },
): Promise<DispatchWeb | undefined> {
  if (opts.web === undefined) return undefined
  const { start, runtime, scheduler, clock, ...options } = opts.web
  return startDispatchWeb({
    options,
    repo,
    env: opts.env,
    stdout: opts.stdout,
    stderr: opts.stderr,
    ...(start !== undefined ? { start } : {}),
    ...(record !== undefined ? { record } : {}),
    ...(runtime !== undefined ? { runtime } : {}),
    ...(scheduler !== undefined ? { scheduler } : {}),
    ...(clock !== undefined ? { clock } : {}),
  })
}

/** The in-process kernel path of `abDispatch`: plain/non-TTY dispatch,
 * private kernel children and injected wiring. */
async function runDispatchKernel(
  opts: DispatchOpts,
  resolvedOpts: DispatchOpts,
  state: RepoStatePaths,
  originConfig: Awaited<ReturnType<typeof fetchOriginModeConfig>> | undefined,
  web: DispatchWeb | undefined,
): Promise<void> {
  const configPath = join(resolvedOpts.targetRepo, 'autobuild.toml')
  let configContent: string
  let config: Config
  // Checkout mode only: the local override file layered over autobuild.toml.
  let localContent: string | undefined
  let localSource: string | undefined
  let startupLocalOverrides: LocalOverrideRecord | undefined
  // Collected, never written at parse time: the dispatcher reports them once
  // with its other configuration notices (`reportRoleDiagnostics`).
  let startupDeprecations: readonly string[] = []
  if (opts.repository !== undefined) {
    // Origin mode startup config: the base branch's autobuild.toml, fetched
    // through the forge (default branch first — baseBranch itself is config).
    const fetched = originConfig!
    configContent = fetched.content
    config = fetched.config
    startupDeprecations = fetched.deprecations
    if (config.forge !== 'github') {
      throw new Error(
        `origin-mode dispatch requires the builtin github forge, but the fetched autobuild.toml selects ${JSON.stringify(config.forge)}`,
      )
    }
    // Origin mode has no checkout, so repository-path plugin specifiers
    // (relative, absolute, file:) cannot resolve — reject them with the
    // existing remediation tone before any wiring. Bare package specifiers
    // are accepted: the shared loadPlugins below resolves them from the
    // dispatcher's own installation when the scratch root lacks them
    // (AUT-517), which is exactly "resolvable from the dispatcher's own
    // installation". The caller-supplied `targetRepo` is an identity token,
    // not a path, and never reaches plugin resolution: the candidate roots
    // are the scratch checkout and the installation, per the loadPlugins
    // call below (AUT-604).
    const repoPathPlugin = (config.plugins ?? []).find(
      (moduleSpecifier) => pluginResolutionKind(moduleSpecifier) === 'repo-path',
    )
    if (repoPathPlugin !== undefined) {
      throw new Error(
        `origin-mode dispatch cannot load the repository-path plugin ${JSON.stringify(repoPathPlugin)}: ` +
          'plugin code is checkout-relative and there is no checkout. Remove repository-path entries from [plugins] in the base branch autobuild.toml or run from a checkout',
      )
    }
  } else {
    try {
      configContent = await Bun.file(configPath).text()
      localSource = localConfigPath(resolvedOpts.targetRepo)
      const local = await readLocalConfig(resolvedOpts.targetRepo)
      localContent = local?.text
      const deprecations: string[] = []
      const layered = parseLayeredConfig(
        { committed: { text: configContent, source: configPath }, local },
        (line) => deprecations.push(line),
      )
      config = layered.config
      startupLocalOverrides = layered.localOverrides
      startupDeprecations = deprecations
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code === 'ENOENT') {
        throw new Error(
          `${configPath}: not found — 'ab dispatch' reads autobuild.toml from ` +
            'the resolved Git main checkout (SPEC §8.2, §16.1)',
        )
      }
      throw error
    }
  }
  // Configured plugin code is trusted like configured shell commands, but it
  // must resolve, evaluate, validate, and register before production wiring
  // opens a store, claims a ticket, or launches a runner. Skipped-module
  // notices (builtin duplicate-skip, guest tolerance) surface on dispatch's
  // own stderr channel.
  // AUT-604: origin mode's repository candidate root for plugin loading is
  // the per-origin scratch checkout, never the caller-supplied `targetRepo`
  // token (e.g. hosted-dispatcher's `'<hosted-dispatcher>'`) — that token is
  // a caller-facing identity label which `resolveOriginModeState` replaced
  // with `state.checkout` above, so it never participates in cwd-relative
  // disk resolution. `state.checkout` equals `resolvedOpts.targetRepo` in
  // both modes, so passing it as `packageRoot` is behavior-preserving; the
  // installation candidate (AUT-517) and the disk-first EROFS gate (AUT-587)
  // are unchanged.
  assertHooksDeliverable(config, resolvedOpts)
  const plugins = await loadPlugins(config.plugins, resolvedOpts.targetRepo, {
    packageRoot: state.checkout,
    onNotice: (line) => resolvedOpts.stderr(line),
  })
  // Validate the selector against the complete catalog before either custom
  // wiring or production wiring can open state or perform side effects.
  resolveForgeRegistration(config.forge, plugins)
  let wired: DispatchWiring
  const budget = resolvedOpts.invocationBudget
  if (resolvedOpts.nonStoreWire !== undefined) {
    const opened = openStoreForRepoState(state, {
      env: resolvedOpts.env,
      ...(budget !== undefined ? { openStore: budgetedProductionStore(budgetedFetch()) } : {}),
    })
    const ports = await resolvedOpts.nonStoreWire(config, resolvedOpts, state, plugins)
    wired = {
      ...ports,
      store: opened.store,
      storeRef: opened.storeRef,
      ...(opened.token !== undefined ? { token: opened.token } : {}),
    }
  } else {
    const wire = resolvedOpts.wire ?? defaultWire
    wired = await wire(config, resolvedOpts, state, plugins)
  }
  const runtimes = await materializePluginRuntimes(wired.runtimes, plugins, {
    // Filesystem root for plugin runtime code — never the store identity.
    repoRoot: state.checkout,
    env: resolvedOpts.env,
  })
  const wiring: DispatchWiring = {
    ...wired,
    runtimes,
    plugins: wired.plugins ?? plugins,
  }
  // The invocation's durable journaling identity — the single synthesis point
  // for this invocation. Kernel children keep their kernelRunId; every plain
  // invocation mints `<host>-dispatch-<id>` exactly the format the
  // repository-supervisor lease holder already uses. Minted once: `wiring.ids`
  // is `randomIds()`, so a getter re-evaluating it would re-mint per access.
  // Everything below (startup deposits, the loop's journal payloads, both
  // lease sites) carries this one value.
  const runId =
    resolvedOpts.kernelRunId ??
    launchContext(resolvedOpts.env)?.run ??
    `${hostname()}-dispatch-${wiring.ids('inst')}`
  resolvedOpts.runId = runId
  // Every hosted request from here on is attributed to this run; a hosted
  // invocation id survives and its setup stage ends.
  return withDispatcherRun(runId, async () => {
    // Construction eagerly validates every startup role before repository
    // settings or runner work can mutate durable state. The publisher is used
    // only by later watch refreshes.
    const liveConfig = new LiveConfig(
      configPath,
      config,
      localContent === undefined
        ? configContent
        : { committed: configContent, local: localContent },
      wiring.runtimes,
      async ({ content, localOverrides, effectiveConfig, restartRequired, effectiveChanged }) => {
        await wiring.store.appendRepoWithArtifacts(
          state.repo,
          [
            {
              kind: DISPATCHER_CONFIG_ARTIFACT,
              content,
              metadata: {
                restartRequired: [...restartRequired],
                effectiveChanged,
                ...(localOverrides ? { localOverrides } : {}),
              },
            },
            {
              kind: _effectiveConfigKind,
              content: effectiveBuildConfigContent(effectiveConfig),
              metadata: {
                run: runId,
                effectiveChanged,
                ...(localOverrides ? { localOverrides } : {}),
              },
            },
          ],
          (deposited) => {
            const artifact = deposited[0]
            const effectiveArtifact = deposited[1]
            if (artifact === undefined || effectiveArtifact === undefined) {
              throw new Error('config reload deposit returned incomplete artifacts')
            }
            return {
              actor: DISPATCHER,
              type: 'dispatcher.config-reloaded',
              payload: {
                artifact: { kind: artifact.kind, rev: artifact.revision },
                restartRequired: [...restartRequired],
                effectiveChanged,
                run: runId,
                effectiveConfig: {
                  kind: effectiveArtifact.kind,
                  rev: effectiveArtifact.revision,
                },
                roleWarnings: startupWarnings(effectiveConfig, wiring.forge),
              },
            }
          },
        )
        wiring.updateRuntimeReferences?.(effectiveConfig)
      },
      startupDeprecations,
      (next) => {
        assertReadyAssigneeAccepted(next.tickets, wiring.tickets)
        assertCreateAssigneeAccepted(next.tickets, wiring.tickets)
        assertHooksDeliverable(next, resolvedOpts)
      },
      {
        ...(localSource !== undefined ? { localSource } : {}),
        ...(startupLocalOverrides ? { startupLocalOverrides } : {}),
      },
    )

    // Every own lifecycle append goes through one view, restored from snapshots
    // before the first of them, so a quiet invocation reads none of its own
    // rows back and the final flush covers `run-stopped` too.
    const view = new RepoViewStore(wiring.store, {
      // The loop's store-keyed identity (an explicit `repo` pins it).
      repo: resolvedOpts.repo ?? resolvedOpts.targetRepo,
      resident: resolvedOpts.once !== true,
    })
    web?.attachStore(wiring.store)
    let started: Awaited<ReturnType<RepoViewStore['appendRepoWithArtifacts']>>
    try {
      // Launch flags are durable repository setters. Omission writes nothing, so
      // another dispatcher cannot clobber the latest operator choice with a value
      // it inferred at startup. Fresh-repository fallbacks live in the reducer.
      await wiring.store.ensureRepo(state.repo)
      await view.startJournal()
      const actor = humanActor(buildControlUser(resolvedOpts.env))
      if (resolvedOpts.intake !== undefined) {
        await view.appendRepo(state.repo, {
          actor,
          type: 'dispatcher.intake-set',
          payload: { enabled: resolvedOpts.intake, run: runId },
        })
      }

      started = await view.appendRepoWithArtifacts(
        state.repo,
        [
          {
            kind: _effectiveConfigKind,
            content: effectiveBuildConfigContent(config),
            metadata: {
              run: runId,
              revision: 0,
              ...(startupLocalOverrides ? { localOverrides: startupLocalOverrides } : {}),
            },
          },
        ],
        (deposited) => {
          const artifact = deposited[0]
          if (artifact === undefined) throw new Error('startup config deposit returned no artifact')
          return {
            actor: DISPATCHER,
            type: 'dispatcher.run-started',
            payload: {
              run: runId,
              ...(launchContext(resolvedOpts.env)?.lineage
                ? { lineage: launchContext(resolvedOpts.env)!.lineage }
                : {}),
              pid: process.pid,
              host: hostname(),
              effectiveConfig: { kind: artifact.kind, rev: artifact.revision },
              roleWarnings: startupWarnings(config, wiring.forge),
            },
          }
        },
      )
    } catch (error) {
      if (budget === undefined || !budget.work.aborted) throw error
      // The work deadline cut a startup write off. The `run-started` deposit
      // may still have committed with its response lost, so the bounded
      // canonical repository value decides whether this run exists.
      const recordedStart = await stopAmbiguousStart(budget, wiring.store, state.repo, runId)
      await finalStep(budget, async () => {
        await wiring.releaseAccounts?.()
        if (resolvedOpts.wire === undefined) await wiring.store.close()
      }).catch(() => {})
      if (!recordedStart) throw new InvocationBudgetExhaustedError(undefined, { cause: error })
      if (resolvedOpts.silent !== true)
        resolvedOpts.stdout(
          'ab dispatch — invocation work deadline reached during startup; the run stopped, remaining work resumes next invocation',
        )
      return
    }

    try {
      await view.appendRepo(state.repo, {
        actor: DISPATCHER,
        type: 'dispatcher.runtime-recorded',
        payload: { run: runId, startedSeq: started.event.seq, runtime: runtimeIdentity() },
      })

      const loop = new DispatchLoop(liveConfig, wiring, resolvedOpts, view)
      await loop.run()
      if (loop.stoppedAtDeadline && resolvedOpts.silent !== true) {
        resolvedOpts.stdout(
          'ab dispatch — invocation work deadline reached; teardown complete, remaining work resumes next invocation',
        )
      }
      const stopRequest =
        resolvedOpts.kernelRunId && resolvedOpts.signal?.aborted
          ? (await readDispatcherRunFacts(wiring.store, state.repo, runId)).value.stopRequest
          : undefined
      const stoppedSignal =
        stopRequest?.type === 'dispatcher.stop-requested'
          ? stopRequest.payload.signal
          : typeof resolvedOpts.signal?.reason === 'string'
            ? resolvedOpts.signal.reason
            : undefined
      await finalStep(budget, () =>
        view.appendRepo(state.repo, {
          actor: DISPATCHER,
          type: 'dispatcher.run-stopped',
          payload: {
            run: runId,
            outcome: 'normal',
            exitCode: 0,
            ...(stoppedSignal === undefined ? {} : { signal: stoppedSignal }),
            ...(loop.supersededByPeer ? { reason: 'superseded' as const } : {}),
          },
        }),
      )
    } catch (error) {
      // A bounded invocation past its work deadline stopped on budget, however
      // the adapter wrapped the abort: a clean stop, not a loss.
      const budgetStop = budget?.work.aborted === true
      const tickFailed = error instanceof DispatchTickFailedError
      const original = tickFailed ? error.cause : error
      try {
        await finalStep(budget, () =>
          view.appendRepo(state.repo, {
            actor: DISPATCHER,
            type: 'dispatcher.run-stopped',
            payload: budgetStop
              ? { run: runId, outcome: 'normal', exitCode: 0 }
              : {
                  run: runId,
                  outcome: tickFailed ? 'normal' : 'abnormal',
                  exitCode: 1,
                  error: original instanceof Error ? original.message : String(original),
                },
          }),
        )
      } catch {
        // Preserve the kernel failure; the supervising frontend records exit.
      }
      if (!budgetStop) throw original
    } finally {
      // Every append this invocation made, `run-stopped` included, is in the
      // view; leave the reduced state behind so the next cold process reads
      // only what is newer than it.
      await finalStep(budget, async () => {
        await wiring.releaseAccounts?.()
        if (resolvedOpts.wire === undefined) await wiring.store.close()
      })
    }
  })
}

/** A bounded invocation whose startup the work deadline cut off: when the
 * `run-started` deposit committed anyway, record this run's normal stop so
 * the journal never holds a start without a stop. One read of the reduced
 * `repositoryReadFacts` value (its recent runs), never history, then at most
 * one append, all under the final signal. True when the run had started. */
async function stopAmbiguousStart(
  budget: InvocationBudget,
  store: BuildStore,
  repo: string,
  run: string,
): Promise<boolean> {
  let started = false
  await finalStep(budget, async () => {
    const recorded = await readDispatcherRunFacts(store, repo, run, false)
    if (recorded.value.start === undefined) return
    started = true
    await store.appendRepo(repo, {
      actor: DISPATCHER,
      type: 'dispatcher.run-stopped',
      payload: { run, outcome: 'normal', exitCode: 0 },
    })
  }).catch(() => {})
  return started
}

/** Run a final teardown step: under the budget's `final` signal and bounded
 * by it when the invocation is bounded, else exactly as before. A step that
 * misses the hard deadline is abandoned, never awaited past it. */
async function finalStep(
  budget: InvocationBudget | undefined,
  step: () => Promise<unknown>,
): Promise<void> {
  if (budget === undefined) {
    await step()
    return
  }
  await untilAborted(withInvocationSignal(budget.final, step), budget.final)
}
