import { proveTargetLineage } from '../kernel/target-lineage'
import { withCallerStage } from '../store/caller-attribution'
import {
  recordRetention,
  restoreRetainedHead,
  retainCommit,
  type RetentionOutcome,
} from '../kernel/history-retention'
import {
  computeHeadPaths,
  headPathsFor,
  headPathsWrite,
  readHeadPaths,
  type HeadPathsArtifact,
} from '../kernel/head-paths'
import {
  isRepositoryAuthorityLapse,
  RepositoryAuthorityLapsed,
  rethrowAuthorityLapse,
} from '../cli/repo-lease'
import { assertTargetOid, observeTarget } from '../kernel/target-observation'
import {
  MissingAccountCredentialsError,
  missingAccountCredentials,
  reconcileMissingAccounts,
  type MissingAccountCredential,
} from '../accounts/availability'

import {
  preserveWorkspaceBeforeRelease,
  recordAbortPreservationFailure,
  supersedeRestorationHeads,
  WorkspaceLeaseLive,
} from './workspace-preservation'
import { WorkspaceCleanupRequired } from '../ports/types'
import type { AgentContextCapture } from './agent-context'
import type { AgentContextDiagnostic } from '../store/agent-context'
import type { OpenHarvestExecution } from './harvest-execution-state'
import { ArtifactMetaUnsupportedError } from '../store/artifact-meta'
import {
  abandonedPreparationDiagnostic,
  type TicketPreparation,
} from '../kernel/ticket-preparation'
import { sampleTargetDistance } from '../kernel/target-distance'
import { capturedBuildConfig } from './verify-cycle-config'
import { publicationRetryGate } from '../kernel/publication-retry'
import {
  NODE_VERIFICATION_CONTEXT,
  prepareNodeVerificationContext,
} from '../kernel/node-verification-context'
import {
  nodeActivityKey,
  nodePollingSchedule,
  nodePollingCheckpointRequired,
  nodePollingEvidenceValid,
  nodePollingUnsettled,
  nodeTicketObservationKey,
} from '../kernel/node-polling'
import { reportIntegrationFailures } from '../kernel/integration-attention'
import { ticketScanDeferredByJournal, ticketScanSchedule } from './ticket-scan-schedule'
import {
  resolveTicketRef,
  migrationIdentity,
  historicalTicketIdentity,
  ticketIdsResolvingTo,
} from '../kernel/ticket-migrations'
import { suspendNativeLanding } from '../kernel/landing-publication'
import {
  actionableRestackDemand,
  restackAvailabilityFingerprint,
  presenceRestackPath,
} from '../kernel/node-restack-demand'
import {
  deferMixedVersion,
  compatibilityDiagnostic,
  mixedVersionDeferred,
  MixedVersionDeferral,
} from '../kernel/mixed-version'
import {
  PRE_FLOOR_PLACES,
  PassPlaceTracker,
  boundedPassPlan,
  isPreFloorPlace,
  pendingFirst,
  placeCut,
  placeFirstItemAllowed,
  placeHardStop,
  startFit,
  type BoundedPassPlan,
  type PassPlace,
  type PassPlaceRecord,
} from './pass-stages'
import {
  canonicalPassState,
  nextPassState,
  passStateEqual,
  planJanitorSelection,
  previousVisitSeq,
  loadedPassState,
  waitsOnForge,
  webhookPingDue,
  identityCovered,
  type ContinuationPending,
  type IdentityKey,
  type JanitorSelection,
  type JanitorWake,
  type PassState,
  type PlacePending,
  type SettlementPending,
  type StoreSettlementPending,
} from './pass-state'
import { guardForge, ForgeCooldown } from '../kernel/guarded-forge'
import { findHostedWebhook } from '../forge-signals/github'
import {
  CI_FAILURE_PREVIEW,
  ciChecksObservable,
  ciFailureKey,
  failingSetDigest,
} from '../kernel/forge-checks'
import { actionableCommands, leafLandingDeclineReason } from '../kernel/landing-readiness'
import {
  dispatcherAcknowledgesAbort,
  escalationsBeyondJanitor,
  janitorBlocked,
  janitorDeferral,
  janitorDue,
  janitorStatus,
  recordJanitorFailure,
  withoutJanitorEscalation,
  type JanitorOperation,
} from '../kernel/janitor-failure'
import { KernelGitUnavailable, kernelGitUnavailableDetail } from '../kernel/kernel-git'
import {
  WEBHOOK_UNANNOUNCED_THRESHOLD,
  changeKinds,
  forgeSafetyIntervalMs,
  recentUnannounced,
  unmatchedChanges,
  webhookDeliveryHealth,
  type ForgeChange,
  type WebhookDeliveryHealth,
} from '../kernel/webhook-delivery'
import {
  backpressureExplanation,
  backpressureTransition,
  openPrBackpressure,
  openPrBackpressurePolicy,
  openPrCount,
} from '../kernel/open-pr-backpressure'
import { isForgeFailure, isForgeRejection } from '../ports/forge-failure'
import {
  ForgeRequestDeferred,
  withForgeRequestContext,
  forgeRequestContext,
} from '../ports/forge-request-context'
import {
  forgeRateLimitObservationSchema,
  forgeRateLimitSnapshotSchema,
  type ForgeRateLimitSnapshot,
} from '../ports/forge-telemetry'
import {
  admissionBarred,
  buildPriority,
  claimDemand,
  continuationDue,
  dispatchCapacity,
  EARLY_START_TIERS,
  LATE_START_TIERS,
  START_REQUESTS_PER_TICK,
  startBarrier,
  type AdmissionKind,
  epilogueLeaf,
  intakeCapacity,
  leafHoldsSlot,
  escalationCarryInput,
  leafOutsideWait,
  leafSlotRequest,
  legacyNodeRunner,
  legacyNodeRunnerNeed,
  nodeContinuationNeed,
  nodeHoldsSlot,
  nodeRunnerWork,
  nodeSlotNeed,
  nodeSlotTimeDependent,
  occupiesCapacity,
  reservedAhead,
  slotIdle,
  slotIdleRules,
  slotRequest,
  settlementDue,
  settlementKey,
  startCapacity,
  startClaimDemand,
  startDemandOf,
  startReadOrder,
  startsAhead,
  honorableStarts as honorableStartsOf,
  strandedNodeWorkspace,
  type CapacityBuild,
  type ClaimDemand,
  type DispatchCapacity,
  type NodeSlotNeed,
} from '../kernel/dispatch-capacity'
import { launchInFlight } from '../kernel/verify-stage-state'
import { attemptCreationKey } from '../kernel/attempt-creation-key'
import {
  ExecutionFactsMissingError,
  exhaustedStopDue,
  optimizationElapsedHours,
  proposalWithdrawalDue,
  proposeAdmissible,
  proposerAdmissible,
  proposerBlocker,
  proposerRoom,
  proposeRunDue,
  proposeStarted,
  signalDue,
} from '../kernel/optimization'
import { proposalsDocumentSchema } from '../ontology'
import {
  decideSampledMeasurement,
  measurementThreshold,
  nodeMeasurementDue,
  sampledMeasurement,
} from '../kernel/measurement'
import {
  openTicketWait,
  pendingWaitRequest,
  ticketWaitRelease,
  waitParked,
  waitReleasedText,
  waitResumeDue,
  waitUnresolvableQuestion,
} from '../kernel/ticket-wait'
import { changeBlockers } from '../ports/tickets/operations'
import { creationAssignees } from '../ports/tickets/assignees'
import { creationLabels } from '../ports/tickets/labels'
import { evaluateLandingPolicy } from '../kernel/landing-policy'
import { landingPolicyIdentity } from '../kernel/landing-policy-identity'
import {
  currentLandingFallback,
  landingAuthorized,
  nativeLandingApplied,
  sameLandingCandidate,
} from '../kernel/landing-state'
import { sameParentRejection } from '../kernel/node-restack-state'
import { validateNodeParent, nodeParentBusy, type ParentContext } from '../kernel/node-parent'
import { landIntegrationRoot, auditIntegrationLanding } from '../kernel/integration-landing'
import {
  observeIntegration,
  integrationObservationInputs,
  type IntegrationObservationInputs,
} from '../kernel/integration-completeness'
import {
  integrationComplete,
  integrationCurrent,
  integrationConfig,
  integrationFailed,
  integrationVerified,
  integrationHeadVerified,
  integrationAdmissible,
  nodeLanded,
} from '../kernel/integration-state'
import {
  normalizeIdentities,
  blockerBuild,
  missingChanges,
  presenceAncestry,
  landingRevisionKey,
  storeLandingSource,
  probeLandings,
  presenceWitness,
  answers,
  compactProbe,
  projectProbe,
  probeEvidence,
  destinationAliases,
  ownedContribution,
  type ChangeIdentity,
  type PresenceInputs,
  type PresenceProbe,
  type PresenceWitness,
} from '../kernel/change-presence'
import { landIntoNode, settleClosedNode, preflightNodeLanding } from '../kernel/node-landing'
import {
  landingMeasurementGate,
  harnessEscalationId,
  regressionEscalationId,
  selectTurnHolder,
  mergedAttemptMeasurement,
  settlementMeasurement,
  type AttemptStatus,
  type LandingGateVerdict,
  type TurnCandidate,
} from '../kernel/landing-measurement'
import {
  optimizationAttempt,
  optimizationRejection,
  type InFlightAttempt,
  type PendingRejection,
} from '../kernel/optimization'
import {
  attemptBranchPublished,
  markUnmeasuredMerge,
  settleAttempt,
} from '../kernel/attempt-settlement'
import { candidateHead } from '../kernel/head-paths-state'
import { compilePathSelectors } from '../config/path-selectors'
import { moveTicketToRole } from '../ports/tickets/operations'
import { mkdtemp, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { runNodeTransaction } from '../kernel/node-restack-transaction'
import { hasBuildTrailer } from '../kernel/build-identity'
import { BuildDigestCapabilityError, digestNodeTargets, digestOptimization } from '../store/digest'
import { readForgeHealth, readPersistedBuildDigest } from '../store/reduced-reads'
import { buildReadFactsReducer } from '../kernel/read-facts'
import { enforceOptimizationStop } from './optimization-stop'
import { recordOptimizationActivity } from './optimization-activity'
import { reconcileMergedAttempts } from './optimization-merges'
import {
  readBuildSelector,
  readBuildFacts,
  readTerminalGuardBoundary,
  type CurrentBuildFacts,
} from '../store/reduced-reads'
import { ensureExecutionProgress } from './execution-no-progress'
import { ActiveTicketLookup, identityNeed, type ActiveTicketRef } from './active-tickets'
import { holdsState, ticketLifecycle } from '../ports/tickets/lifecycle'
import {
  byPriorityBy,
  createdPriorityFields,
  priorityRank,
  START_TIERS,
  startTierFields,
  startTierOf,
  TICKET_PRIORITIES,
  ticketPriority,
  type StartTier,
} from '../ports/tickets/priority'
import { ensureDispatchBudget } from './dispatch-failure-budget'
import type { TicketSourceDegradation } from '../kernel/ticket-source-health'
/**
 * The dispatcher process (SPEC §3.3, §12): watches the TicketSource for
 * Ready tickets, claims, provisions a workspace, and launches build-runners
 * up to a capacity limit — plus janitor duty over the post-PR epilogue
 * (§15.7, D1) and the stale-lease sweep (§15.6-C). Cron-friendly: one
 * `tick()` does one pass over everything and is safe to re-run — every
 * action is deduped against the reduced event log, and single-writer
 * discipline (§12) means at most one dispatcher runs per repo.
 *
 * Order within a tick (deliberate):
 *   a. JANITOR   — settles finished work first, releasing capacity that the
 *                  dispatch step below can immediately reuse.
 *   b. DISPATCH RECOVERY — completes interrupted pre-run build setup.
 *   c. STARTUP RESUME (first CLI tick only) — attempts every actionable
 *                  current build, including policy-exhausted infra failures.
 *   d. LEASE SWEEP — re-attaches runners to builds whose runner died.
 *   e. DISPATCH  — fills remaining capacity from Ready tickets.
 *   f. HARVEST   — observation back-pressure, independent of build capacity.
 * A build launched in an earlier step is never launched again by a later
 * one (per-tick launch dedupe); a build dispatched in step (d) is not swept
 * in the same tick because the sweep already ran.
 *
 * A repository-wide pause (`dispatcher.pause-set`, written by the dashboard's
 * pause-all) holds every QUEUED build across steps (b)–(e): none of them may
 * attach a runner to a build that has no runner yet, whichever stage reaches
 * it first. The janitor (a) is deliberately NOT gated, so abort and discard
 * still settle while the repository is at rest, and running builds are left to
 * the per-build pauses that pause-all writes alongside the flag. The flag is
 * sampled once per tick, so a pause landing mid-tick takes effect on the next
 * one — the same semantics intake already has.
 *
 * The dispatcher never runs pipeline agents (§15.7) — conflicted PRs and
 * stale leases both resolve by re-attaching a build-runner via
 * `launchRunner`. Optional pre-build judgment (spec authoring and short slug
 * naming) lives behind bounded seams before a build exists; deterministic
 * validation and fallback remain here. The supervising kernel reserves each
 * execution lease before launch; the child renews that same-holder lease.
 */
import { createHash } from 'node:crypto'
import { orchestratorEnabled, type Config, type OrchestratorHost } from '../config/schema'
import { DISPATCHER, KERNEL, agentActor } from '../events/envelope'
import { isRemoteWorkspace } from '../events/workspace-remote'
import type { AbEvent, EventWrite } from '../events/catalog'
import type { AbortDestination, EventPayload, PinnedAsset } from '../events/payloads'
import {
  MAX_PASS_STATE_PENDING,
  type RepositoryEventPayload,
  type TicketStartOutcome,
} from '../events/repository'
import type { JanitorVisitsArtifact } from '../events/repository'
import { JANITOR_VISITS_ARTIFACT } from '../store/retention'
import {
  enterJanitorOperation,
  failJanitorVisit,
  JanitorPassMeter,
  JanitorVisitBuffer,
  meterExec,
  meterForge,
  meterTickets,
  meterWorkspaces,
  noteJanitorCall,
  unmeter,
  type JanitorPassRecord,
} from './janitor-meter'
import { ticketStartKey, type PendingTicketStart, type TicketStarts } from '../kernel/ticket-starts'
import { handbackIdentity } from '../kernel/ticket-handbacks'
import type { IdSource } from '../ids'
import { recordAutoMergeDeferralObservation } from '../kernel/auto-merge'
import type { AutoMergeDefaultFact } from '../kernel/auto-merge-default'
import { decideNextFromFacts, landingRestackDue } from '../kernel/engine'
import {
  endedExecutionSessionSettlement,
  settlementTerminalChecks,
} from '../kernel/session-settlement'
import { composeBuildConfig } from '../config/live'
import { profileConflictDiagnostic, selectProfile } from '../config/profiles'
import {
  BUILD_EFFECTIVE_CONFIG_ARTIFACT,
  EffectivePipelineUnreadable,
  parseEffectiveBuildConfig,
  readEffectivePipeline,
} from './build-execution-state'
import {
  DEFAULT_MAX_HARVEST_RECOVERY_ATTEMPTS,
  decideHarvestControl,
  harvestCreationsFromStates,
} from '../kernel/harvest'
import type { BuildState } from '../kernel/reducer'
import type { ArtifactRef, TicketRef } from '../ontology'
import { BUILD_EXECUTION_LEASE_TTL_MS } from '../ports/workspace/build-execution'
import {
  attributeRecoveryStep,
  isRecoveryDeferred,
  recoveryStepOf,
  type WorkspaceRecoveryStep,
} from '../ports/workspace/recovery-step'
import { isLaunchCutByDeadline, type CutLaunch } from './launch-cut'
import type {
  DependencyState,
  Forge,
  HeadChecks,
  IssueLink,
  PrState,
  BuildPriority,
  Ticket,
  TicketSource,
  WorkspaceProvider,
  WorkspaceProvisionResult,
} from '../ports/types'
import {
  isForgeMergeQueueRejection,
  NoCommitsBetweenBranchesError,
  TicketClaimBlockedError,
  TicketSourceRateLimitError,
} from '../ports/types'
import { issueLinksForForge } from '../kernel/issue-keywords'
import {
  contributedIssueLinks,
  nodeIssueLinksForForge,
  nodeIssueLinksSyncPending,
} from '../kernel/node-issue-links'
import type { Exec, ExecResult } from '../ports/workspace/git-worktree'
import type {
  ArtifactMeta,
  BuildDigest,
  BuildDigestTicketWait,
  BuildRecord,
  BuildStore,
  Clock,
  RelatedBuildQuery,
} from '../store/types'
import { compareChangePositions, type ChangedBuilds } from '../store/build-feed'
import { creationBuildSlug } from '../kernel/build-creation'
import { preparePinnedAssets } from '../store/ticket-assets'
import { resolveRepoOrigin } from '../cli/repo-state'
import { specConformance } from '../spec-standard'
import {
  objectiveBlocks,
  objectiveRefusals,
  objectiveRulerChanged,
  parseObjective,
  type Objective,
} from '../objective'
export { specConformance, type SpecConformance } from '../spec-standard'
import { recordInfrastructureFailure as appendInfrastructureFailure } from './infrastructure-failure-budget'
import { describeProvisionProgress, provisioningAbandonmentMessage } from './provisioning-progress'
import { settleOpenExecution } from './execution-settlement'
import { isWorkDigest, RepoViewStore } from './repo-view'
import type { OpenBuildWorkspace, ProvisionMarker } from './dispatcher-selectors'
import {
  mergedHeadCovers,
  recordPublicationLossBeforeRelease,
  settlePublicationFactsBeforeRelease,
} from './publication-loss'

// ── Readiness resolution (SPEC §3.3) ─────────────────────────────────────────

/**
 * What "ready for dispatch" means, resolved against the ticket source.
 *
 * The state gate is no longer source-defaulted: `readyState` is a required,
 * non-blank config value (src/config/schema.ts), so every source gates on the
 * exact configured state and always return one. The removed branch — where the
 * linear source left `state` unset when `readyState` was absent — was the
 * AUT-10 hole: with no state filter, every labelled ticket was eligible in any
 * workflow state, so a completed ticket still carrying the label got dispatched
 * again. That branch is now unrepresentable.
 *
 * The only per-source difference left is the *label* default. Linear has no
 * `ready/` directory, so a label is the only thing that can mark a ticket
 * dispatchable: the historical `["autobuild"]` default. GitHub shares it, so
 * an issue anyone can file still needs the opt-in label. The file tracker's gate
 * is otherwise the directory, so it defaults to no label gate. Plugin sources
 * likewise receive no host-imposed label convention. An explicit
 * `readyLabels` wins for every source.
 *
 * `[tickets].readyAssignee` adds a third conjunctive gate for any source: the
 * ticket must be assigned to that user. Only sources declaring the capability
 * get this far (`config/ready-assignee.ts`).
 */
export function readyCriteria(config: Config): {
  labels: string[]
  state: string
  assignee?: string
} {
  const { readyLabels, readyState, readyAssignee } = config.tickets
  const source = config.tickets.source
  return {
    labels: readyLabels ?? (source === 'github' || source === 'linear' ? ['autobuild'] : []),
    state: readyState,
    ...(readyAssignee !== undefined ? { assignee: readyAssignee } : {}),
  }
}

/**
 * Where the dispatcher hands work back to a human — spec-gate bounces (§6.3),
 * aborted builds, closed-unmerged PRs. Source-dependent for the same reason
 * readiness is: the file tracker's grooming area IS the `triage/` directory,
 * while a Linear team only has a "Triage" workflow state when the team's
 * triage feature is enabled — Backlog is the state every Linear team has.
 * Hosted projects default to lowercase triage; plugin sources use the neutral
 * `Triage` fallback unless configured.
 */
export function defaultTriageState(config: Config): string {
  return ticketLifecycle(config.tickets).triage
}

/**
 * Where harvest files a synthesized proposal (§12). Defaults to the triage
 * state, so the constitutional gate — nothing auto-generated reaches Ready
 * without a human — holds unless a repository names another state.
 *
 * It is a field of its own rather than a reuse of `triageState` because the
 * two answer different questions. Pointing triage at the ready state to get
 * auto-dispatched proposals would also send spec-gate bounces there, and a
 * bounce that lands back in Ready is claimed and bounced again every tick.
 */
export function defaultProposalState(config: Config): string {
  return config.tickets.proposalState ?? defaultTriageState(config)
}

// ── Spec quality gate (SPEC §6.3, docs/spec-standard.md) ─────────────────────
// Shared with deterministic harvest filing; imported/re-exported above so the
// long-standing dispatcher API remains stable.

// ── Ticket dependency gate (SPEC §13) ────────────────────────────────────────
//
// Division of labor: the TicketSource answers FACTS (does this blocker exist,
// is it resolved by my native lifecycle, what does it declare as its own
// blockers); the dispatcher decides POLICY (an unresolved blocker means don't
// dispatch; a broken graph means skip this ticket, not the tick). Keeping the
// decision here means one tested implementation instead of one per adapter,
// and no adapter's state taxonomy leaks upward.

/** A cached dependency fact with the configured rejected role applied. */
export type DependencyNode = DependencyState & { rejected?: boolean }

/**
 * Apply the configured rejected role over the source's native completion
 * fact: a blocker in the rejected state never resolves, even where the
 * source natively counts it complete (Linear's canceled). An unset role
 * changes nothing. Moving the ticket out of the state restores ordinary
 * gating, because every scan reads the current state afresh.
 */
export function markRejected(node: DependencyState, rejectedState?: string): DependencyNode {
  return node.exists && holdsState(node.state, rejectedState)
    ? { ...node, resolved: false, rejected: true }
    : node
}

/** One destination's in-tick presence answers and the probe behind them. */
interface PresenceObservation {
  branch: string
  destination: string
  head: string
  identities: ChangeIdentity[]
  probe: PresenceProbe
  /** Questions asked this tick. A reused durable probe may cover more, but
   * only these seed a re-compaction, so questions never accumulate across ticks. */
  asked: ChangeIdentity[]
}
export interface DependencyVerdict {
  /** Unresolved blocker ids — nonempty means DO NOT dispatch. */
  unresolved: string[]
  /** Actionable lines naming the affected ticket and the dependency. */
  diagnostics: string[]
}

/**
 * Walks back from `from` looking for a node already on `path`; returns the
 * cycle (first repeated node → … → itself) or null. `explored` prunes nodes
 * proven acyclic on an earlier branch, so a wide graph cannot blow up.
 *
 * Note the repeat test is against `path`, not `nodes` — which is why closing a
 * cycle back onto the ticket under analysis needs no entry for it in `nodes`.
 */
function findCycle(
  from: string,
  path: string[],
  nodes: Map<string, DependencyNode>,
  explored: Set<string>,
): string[] | null {
  const node = nodes.get(from)
  if (!node?.exists || node.resolved) return null
  for (const next of node.blockedBy) {
    const seen = path.indexOf(next)
    if (seen !== -1) return [...path.slice(seen), next]
    if (explored.has(next)) continue
    const cycle = findCycle(next, [...path, next], nodes, explored)
    if (cycle) return cycle
    explored.add(next)
  }
  return null
}

/**
 * Whether the ticket `ticketId`, which declares `blockedBy`, may be
 * dispatched — given `nodes`, closed over its reachable blockers (see
 * `loadDependencyGraph`).
 *
 * The ticket's own blockers are a PARAMETER, not a lookup in `nodes`: they
 * come from the ticket itself, which is authoritative for them. `nodes` holds
 * only facts fetched from the source, so nothing here has to fabricate an
 * entry for the ticket under analysis — a fabrication that, in a cache shared
 * across a tick, is indistinguishable from a fact about a *blocker* when the
 * next ticket looks it up.
 *
 * Pure and total: a node the walk cannot find is treated as
 * already-reported-missing rather than throwing. Exported for testing, like
 * `specConformance`.
 */
export function analyzeDependencies(
  ticketId: string,
  blockedBy: string[],
  nodes: Map<string, DependencyNode>,
): DependencyVerdict {
  const unresolved: string[] = []
  const diagnostics: string[] = []

  for (const blockerId of blockedBy) {
    if (blockerId === ticketId) {
      unresolved.push(blockerId)
      diagnostics.push(`ticket ${ticketId} depends on itself`)
      continue
    }
    const node = nodes.get(blockerId)
    if (!node?.exists) {
      unresolved.push(blockerId)
      diagnostics.push(
        `ticket ${ticketId} blocked by ${blockerId}, which does not exist in ` +
          'this ticket source',
      )
      continue
    }
    if (node.rejected) {
      unresolved.push(blockerId)
      diagnostics.push(`ticket ${ticketId} blocked by ${blockerId}, which was rejected`)
      continue
    }
    // A resolved blocker imposes nothing, and its own history is irrelevant —
    // never walked, so a cycle *behind* completed work is not a diagnostic.
    if (node.resolved) continue

    unresolved.push(blockerId)
    // Gating never needs the transitive walk (an unresolved blocker already
    // holds the ticket); the walk exists only to NAME a cycle, which direct
    // blockers alone cannot express.
    const cycle = findCycle(blockerId, [ticketId, blockerId], nodes, new Set<string>())
    diagnostics.push(
      cycle
        ? `ticket ${ticketId}: dependency cycle ${cycle.join(' → ')}`
        : `ticket ${ticketId} blocked by ${blockerId} (not complete)`,
    )
  }

  return { unresolved, diagnostics }
}

/** `Add rate limiting!` → `add-rate-limiting` (general title normalizer). */
export function kebab(title: string): string {
  const slug = title
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, '-')
    .replace(/^-+|-+$/g, '')
  return slug || 'build'
}

/** Deterministic naming fallback: the first three normalized title tokens. */
export function fallbackSlug(title: string): string {
  return kebab(title).split('-').slice(0, 3).join('-')
}

/**
 * Validate a judgment-produced slug base without repairing model prose. Outer
 * whitespace is harmless; everything else must already be one-to-three
 * lowercase ASCII kebab tokens. Collision suffixes are appended later and are
 * intentionally outside this budget.
 */
export function validateSlugCandidate(candidate: string | null | undefined): string | null {
  if (candidate === null || candidate === undefined) return null
  const trimmed = candidate.trim()
  return /^[a-z0-9]+(?:-[a-z0-9]+){0,2}$/.test(trimmed) ? trimmed : null
}

// ── Tick report ──────────────────────────────────────────────────────────────

/** Counts per action, for observability and tests. An idempotent re-run of
 * `tick()` over unchanged state reports all zeroes — except invalid-record,
 * in-flight-creation, and dependency fields, which are standing queue reports rather than records of
 * action. They repeat between scans and refresh on completed scans, because that is the only
 * place the source problems are visible without provider inspection. */
export interface TickReport {
  forgeRequests?: import('../ports/forge-telemetry').ForgeRequestCounts
  /** Janitor (§15.7): builds completed as merged. */
  merged: number
  /** Janitor: builds completed as closed-unmerged. */
  closed: number
  /** Janitor: `pr.conflicted` emitted + build-runner re-attached. */
  conflicted: number
  /** Janitor: aborted builds cleaned up and completed as abandoned. */
  abandoned: number
  /** Janitor: queued builds explicitly discarded and returned to Ready. */
  discarded: number
  /** Contained build janitor and ticket-preparation recovery failures this pass. */
  janitorFailed: number
  /** One actionable line per contained failure or abandoned ticket preparation,
   * attributed by build, ticket or attempt. */
  janitorDiagnostics: string[]
  /** Ordinary-tick recovery completed an interrupted post-creation dispatch. */
  recovered: number
  /** Post-creation dispatch attempts that durably recorded a failure. */
  dispatchFailed: number
  /** Dispatch-command startup: current builds for which a runner was launched. */
  resumed: number
  /** One line per current build left parked by open escalations on startup. */
  blockedDiagnostics: string[]
  /** Lease sweep (§15.6-C): runners re-attached to stale builds. */
  swept: number
  /** Settlement stage: foreign executions settled from durable facts plus
   * provider liveness (a recorded completion or provider proof of end). */
  settled: number
  /** Builds whose remote workspace provisioning was (re-)kicked as tracked
   * background work this tick. The tick returns without awaiting it; the
   * continuation completes the remaining boundaries and the launch. */
  provisioning: number
  /** Builds whose provisioning start was deferred because the bounded
   * invocation's remaining budget was shorter than the provider's
   * provisioning estimate, including a first provision right after a claim.
   * The build is recorded in `dispatcher.work-deferred` and the next tick
   * provisions it first. */
  provisioningDeferred: number
  /** Builds whose stopped-sandbox recovery, or a launch waiting on one, the
   * invocation budget deferred this tick, or whose launch the work deadline
   * cut after its execution lease was claimed. Nothing is charged; the build
   * is recorded in `dispatcher.work-deferred` and the next tick runs it
   * first. */
  recoveryDeferred: number
  /** Ticket preparations this bounded tick carried to the next invocation
   * (#1431): an admission the work deadline left no time to prepare, or a
   * preparation the deadline cut. Recorded in `dispatcher.work-deferred`;
   * the next tick resumes each first, and none is handed back. Absent when
   * none was carried. */
  preparationsCarried?: number
  /** One line per build whose deadline-gated work (a provision, a cut launch
   * or a recovery step) this tick deferred for budget, naming the step, and
   * one per carried ticket preparation, naming the ticket. */
  deferredDiagnostics: string[]
  /** Dispatch (§12): builds created and launched. With durable supervision
   * this counts ACCEPTED dispatches — durable boundaries recorded — not
   * awaited launches: a dispatch whose remote provisioning continues in the
   * background is still accepted. */
  dispatched: number
  /** Of `dispatched`: specs produced via the authorSpec seam (§6.3). */
  authored: number
  /** Dispatch quality gate (§6.3): tickets bounced back to Triage. */
  bounced: number
  /** Claim-before-launch (§12): claims lost to another dispatcher. */
  claimRaces: number
  /** Invalid source records excluded from this ready listing. Like dependency
   * fields, this is a standing count and is re-reported until repaired. */
  invalidTickets: number
  /** Actionable source diagnostics for each excluded invalid record. */
  ticketDiagnostics: string[]
  /** Standing queue depth: ready tickets still waiting after this tick —
   * excludes tickets already embodied by an active build, and ones that left
   * the queue this tick (dispatched, bounced, or claimed elsewhere). Like the
   * invalid/dependency fields it repeats between completed scans. */
  queued: number
  /** Ready tickets withheld while Autobuild's own external creation is still
   * between durable reservation and settled blocker recording. */
  creationWithheld: number
  /** One line per creation hold, with Harvest run/proposal provenance. */
  creationDiagnostics: string[]
  /** Ready tickets whose dependency reads failed rather than yielding a verdict. */
  dependencyCheckFailed: number
  /** Dependency gate (§13): ready tickets held back by unresolved blockers. */
  dependencyBlocked: number
  /** One line per held ticket naming its unresolved blockers — the operator's
   * only view of the dependency queue short of provider inspection. */
  dependencyDiagnostics: string[]
  /** Repository observation workflow counters (independent of build capacity).
   * The CLI's in-flight coordinator merges these when asynchronous harvest
   * runs settle; Dispatcher.tick itself only initiates the work. */
  harvestStarted: number
  harvestResumed: number
  harvestCompleted: number
  harvestEscalated: number
  harvestFailed: number
  /** Operator sandboxes idly stopped this tick (AUT-340). */
  sandboxIdleStops: number
  /** Contained idle-settlement failures this tick; retried next tick. */
  sandboxSettleFailures: number
  /** Agent-context stage (`processes/agent-context.ts`): typed problems this
   * tick found capturing the base branch's skills and agent instructions. */
  agentContextDiagnostics: AgentContextDiagnostic[]
  /** A bounded pass's time and started/finished/carried counts per place (#1495);
   * absent for an unbounded pass. Display only: never a reason to publish. */
  places?: PassPlaceRecord[]
}

/** Whether the janitor's receipt recovery has work for a build: an opened,
 * unsettled node. Shared by recovery itself and the visit meter (#1481). */
function receiptsDue(digest: BuildDigest): boolean {
  return digest.kind === 'node' && digest.nodeOpened === true && digest.terminal === undefined
}

/** An unbounded (watch or foreground) loop deposits its janitor visit
 * samples at most this often (#1481). */
export const JANITOR_VISITS_DEPOSIT_INTERVAL_MS = 60_000

export function emptyTickReport(): TickReport {
  return {
    merged: 0,
    closed: 0,
    conflicted: 0,
    abandoned: 0,
    discarded: 0,
    janitorFailed: 0,
    janitorDiagnostics: [],
    recovered: 0,
    dispatchFailed: 0,
    resumed: 0,
    blockedDiagnostics: [],
    swept: 0,
    settled: 0,
    provisioning: 0,
    provisioningDeferred: 0,
    recoveryDeferred: 0,
    deferredDiagnostics: [],
    dispatched: 0,
    authored: 0,
    bounced: 0,
    claimRaces: 0,
    invalidTickets: 0,
    ticketDiagnostics: [],
    queued: 0,
    creationWithheld: 0,
    creationDiagnostics: [],
    dependencyCheckFailed: 0,
    dependencyBlocked: 0,
    dependencyDiagnostics: [],
    harvestStarted: 0,
    harvestResumed: 0,
    harvestCompleted: 0,
    harvestEscalated: 0,
    harvestFailed: 0,
    sandboxIdleStops: 0,
    sandboxSettleFailures: 0,
    agentContextDiagnostics: [],
  }
}

/** A settlement `dispatch()` reached for one targeted ticket. */
type TargetedOutcome = {
  outcome: TicketStartOutcome
  slug?: string
  detail?: string
}

/** One targeted admission pass for operator start requests (AUT-1293). */
interface TargetedDispatch {
  tickets: Ticket[]
  /** Active ticket identities, matched without source reads. */
  activeIds: Set<string>
  /** The request each ticket answers, keyed by ticket id. */
  requests: Map<string, PendingTicketStart>
  /** Keyed by ticket id. A ticket without an entry stays pending. */
  outcomes: Map<string, TargetedOutcome>
  /** The capacity inputs the stage measured from this tick's served facts. */
  measured: CapacityBuild[]
  /** Slots left for each start tier (`startCapacity`). A claim spends only
   * its own tier's: lower tiers already reserved it as a pending request. */
  budgets: Record<StartTier, number>
  /** Bounded only (#1460): what `preparationWontFit` measures against, when
   * it differs from the gate deadline of the options the call received. */
  preparationDeadlineAt?: number
  /** Bounded only: ticket ids the claim loop reached and decided (prepared,
   * journaled, or waiting on a gate); a ticket time stopped is removed. */
  reached?: Set<string>
  /** Bounded only: each ticket's measured admission lookup, in ms, charged
   * to the journal budget when its admission is journaled. */
  lookupMs?: Map<string, number>
  /** Bounded only: ticket ids whose slot-taking admission the claim loop
   * journaled as a carried preparation, request still pending. */
  journaled?: Set<string>
}

/** Gate-passing ticket claims one admission scan left waiting for a slot, by
 * the levels that reserve ahead of lower-level parked work. */
type ScanClaimWaiting = { urgent?: number; high?: number; normal?: number }

/** A looked-up start request whose ticket may be claimed. `lookupMs` is its
 * admission lookup, measured with the dispatcher clock. */
interface StartCandidate {
  request: PendingTicketStart
  ticket: Ticket
  lookupMs: number
}

/** What every start lookup of one pass shares, computed once. */
interface StartLookupContext {
  lookup: ActiveTicketLookup
  identified: boolean
  lifecycle: ReturnType<typeof ticketLifecycle>
  migrations: ReturnType<RepoViewStore['repositoryFacts']>['ticketMigrations']
}

/** Every request one start pass settled: its ticket (`source:id`), seq and
 * tier, and whether it started a build; and every request whose admission it
 * journaled as a carried preparation (#1460). That request stays pending, but
 * its attempt already holds a slot, as a start does. */
interface StartPassResult {
  settled: { ticket: string; seq: number; tier: StartTier; started: boolean }[]
  journaled: { seq: number; tier: StartTier }[]
}

/** Hosted build identities one tick resolves live, shared by the janitor's
 * identity duty and the start gate; each build once in its life (#1520). */
const IDENTITY_RESOLUTIONS_PER_TICK = 16
/** Identities and released slugs one projection append carries (the
 * `ticket.identity-recorded` schema's bounds). */
const IDENTITIES_PER_APPEND = 16
const IDENTITY_RELEASES_PER_APPEND = 256

/** A hosted identity gate's answer (#1520): `identified` once every owed
 * open hosted build has a projected identity under earned coverage. */
type IdentityGate = {
  identified: boolean | 'rate-limited'
  /** Owed hosted builds still unprojected, or undefined when coverage
   * itself is missing. */
  left?: number
  identities: TicketStarts['identities']
}

// ── Dispatcher ───────────────────────────────────────────────────────────────

const DEFAULT_SLUG_NAMING_TIMEOUT_MS = 10_000
/** What one ticket preparation (claim, asset pin, spec import, the slug
 * naming ceiling and its store writes) needs, with headroom: a bounded pass
 * with less time left before its work deadline carries the admission
 * instead of starting it (#1431). */
const DEFAULT_PREPARATION_ESTIMATE_MS = 30_000
/** Bound on -2/-3/… candidates one claim may probe for a free slug. */
const MAX_SLUG_CANDIDATES = 100
/** Body of the comment dispatch posts on every claimed ticket. The
 * foreign-target diagnostic parses it to find another store's node branch. */
const dispatchCommentBody = (slug: string) => `build ${slug} dispatched`
const DISPATCH_COMMENT = /^build ([a-z0-9][a-z0-9-]*) dispatched$/
/** Heartbeat cadence of a background provisioning continuation's execution
 * lease. A dead provisioner is therefore adopted within one lease TTL. */
const PROVISION_HEARTBEAT_MS = 15_000
const DEFAULT_PROVISION_STALE_MS = 20 * 60 * 1000
/** Rate-limit readings carried in tick telemetry: resources and age bounds. */
const FORGE_RATE_LIMIT_RESOURCES = 8
const FORGE_RATE_LIMIT_RETENTION_MS = 24 * 60 * 60 * 1000

/** Outcome of one attempt to complete an interrupted dispatch. `deferred`
 * means durable progress was made (background provisioning kicked or already
 * in flight) and a later tick continues; the launch is never awaited here. */
export type DispatchOutcome = 'completed' | 'deferred' | 'parked' | 'failed'

/** One tracked background provisioning continuation (process-local). Its
 * durable residue is the `workspace.provision-started` marker plus the
 * execution lease it claims and heartbeats. */
/** Per-admission-scan inputs for target-node resolution: the ready listing's
 * ids and the memoized foreign-target verdicts, one per distinct target. */
interface TargetScan {
  listed: ReadonlySet<string>
  foreign: Map<string, Promise<string>>
  generation: number
}

interface ProvisionContinuation {
  readonly slug: string
  readonly instance: string
  readonly controller: AbortController
  promise: Promise<void>
  /** The provider's latest reported stage and when it began (clock ms);
   * teardown names it in the abandonment fact. */
  progress?: { label: string; since: number }
  /** When teardown signalled this continuation (clock ms). */
  abortedAt?: number
}

export interface DispatcherOpts {
  /**
   * Grace for builds with NO lease at all: the sweep treats an absent lease
   * as expired only once this long has passed since the build's last store
   * update — a just-launched runner needs time to claim its first lease.
   * Default 0 (the simple predicate: absent ≡ expired). Expired-but-present
   * leases are always swept immediately.
   */
  leaseTtlMs?: number
  /**
   * Ticket state that hands work back to a human. Aborted work and
   * closed-unmerged PRs go back here rather than to a done-state — an abort
   * or close is a human decision that the ticket needs human re-triage, not
   * silent completion. Bounced tickets (§6.3) land here too. Absent =
   * defaultTriageState(config): [tickets].triageState, else 'Backlog'
   * (linear) / 'Triage' (file).
   */
  triageState?: string
  /** Ticket state for merged builds. Default 'Done'. */
  doneState?: string
  /** Internal deadline for the optional pre-build naming seam. Production is
   * fixed; injection exists only so timeout behavior is deterministic in tests. */
  slugNamingTimeoutMs?: number
  /** The time a bounded pass needs left before its work deadline to start a
   * ticket preparation; with less, intake journals the admission and the
   * next invocation prepares it first (#1431). Default 30 s. */
  preparationEstimateMs?: number
  /** Must match the HarvestRunner's durable outer recovery budget. */
  maxHarvestRecoveryAttempts?: number
  /** The janitor meter's time source in epoch milliseconds (#1481). Default
   * `Date.now`: telemetry never reads the injected `clock`, so it cannot move
   * a stepping test clock. Tests that assert on metered time pass their own. */
  janitorClock?: () => number
  /** Backstop for the crash window between a `workspace.provision-started`
   * append and its owner's lease claim: an open marker with NO lease is
   * adopted only once it is older than this. The primary adoption gate is the
   * execution lease itself — a dead heartbeating owner is adopted within one
   * lease TTL (60 s). Default 20 minutes. */
  provisionStaleMs?: number
}

export interface TickOpts {
  /**
   * Attempt every actionable, non-terminal build for this repo before the
   * ordinary stale-lease sweep. `ab dispatch` sets this only on its first
   * tick so crash recovery does not repeatedly probe healthy runners. Open
   * escalations remain human gates and are only reported as parked.
   */
  resumeCurrent?: boolean
  /** The caller refreshed the repository view for this tick already (the CLI
   * does, to sample the repository-wide controls from the same state). The
   * tick then skips its own refresh so one tick performs one discovery read. */
  viewRefreshed?: boolean
  /**
   * Repository-derived intake gate supplied by the CLI for this tick. False
   * skips only the ready-ticket list/claim/dispatch stage; janitor, startup
   * resume, lease sweep, and in-flight runners continue. Absent defaults true.
   */
  acceptNewWork?: boolean
  /** Repair/settle active execution policies only; suppress all intake and launches. */
  observationOnly?: boolean
  /**
   * Repository-derived claim-time default supplied by the CLI for this tick.
   * True records the existing durable auto-merge request only on builds
   * created by this tick's ticket claims. Absent/false preserves the sequence.
   */
  defaultAutoMerge?: boolean
  /** Human attribution for a claim-time auto-merge request. Required when
   * `defaultAutoMerge` is true; the CLI resolves USER/USERNAME/fallback. */
  autoMergeUser?: string
  /** Invocation bound in epoch ms against `deps.clock`. Once the clock reads
   * at or past it, no additional forge/store transport call is STARTED inside
   * the tick: per-item loops gate each new unit of work on the remaining
   * budget, so the tick's overrun past the bound is bounded to the single
   * transport call already in flight when the deadline passed. In-flight
   * calls are deliberately not cancelled — aborting mid-write risks tearing
   * durable store state. Skipped work is simply left un-attempted: ticks are
   * idempotent (§3.3 re-run safety) and the next invocation picks it up,
   * exactly as capacity exhaustion already defers tickets. Absent ⇒ unbounded
   * (today's exact behavior). */
  deadlineAt?: number
  /** Bounded invocation's work signal: once aborted the tick starts no new
   * unit of work, exactly as when the clock passes `deadlineAt`. In-flight
   * requests made through the budgeted adapters are cancelled by the same
   * signal. Absent ⇒ only `deadlineAt` bounds the tick. */
  workSignal?: AbortSignal
  /** Bounded invocation's teardown write scope: runs one write under the
   * cleanup phase's signal. A budget deferral noted after `workSignal`
   * aborted (a recovery whose cleanup stop ran into the work deadline) still
   * records its `dispatcher.pass-state` carry through it, while the
   * repository lease is held, so the next invocation serves it first. Absent
   * ⇒ such a late hint write is skipped. */
  teardownWrite?: <T>(write: () => Promise<T>) => Promise<T>
  /** Bounded teardown writes this pass's `dispatcher.pass-state`
   * (`Dispatcher.persistPassState`) after cut starts and provisioning
   * abandonment settle, so `tick()` writes none itself (#1493). */
  passStateInTeardown?: boolean
}

/** Deadline-gated work a bounded invocation can defer for budget: a
 * provision, a runner launch the work deadline cut, or a stopped-sandbox
 * recovery step. */
export type DeferredWorkStep = 'provision' | 'launch' | WorkspaceRecoveryStep

/** One `dispatcher.work-deferred` entry. `instance` names a deadline-cut
 * execution whose exact-holder lease teardown could not settle. */
interface DeferredWorkEntry {
  slug: string
  step: DeferredWorkStep
  instance?: string
}

/** Most entries one `dispatcher.work-deferred` hint carries. */
const MAX_DEFERRED_WORK = 64

/** One carried ticket-preparation attempt in `dispatcher.work-deferred`. */
interface CarriedPreparation {
  ticket: TicketRef
  attempt: string
}

/** Most ticket-preparation attempts one hint carries. */
const MAX_CARRIED_PREPARATIONS = 8

/** The occupancy a bounded pass measured when it deferred a parked
 * admission (#1435): the repository change position read before the
 * measurement, the builds holding a slot, those requesting one with their
 * level, and the open nodes whose slot state can change without an event
 * (`nodeSlotTimeDependent`). The next pass rebuilds occupancy from it and
 * the builds changed since, without measuring the fleet. */
interface ParkedWitness {
  position: string
  holders: string[]
  waiters: { slug: string; level: BuildPriority }[]
  volatile: string[]
}

/** The hint's carried parked admissions (#1435). */
interface ParkedCarry {
  slugs: string[]
  witness?: ParkedWitness
}

/** Most start requests the hint carries to the next bounded pass (#1460). */
const MAX_CARRIED_STARTS = 8
/** Most parked admissions one hint carries, and the witness bounds past
 * which the next pass falls back to the ordinary sweep visit. */
const MAX_CARRIED_ADMISSIONS = 64
const MAX_WITNESS_HOLDERS = 256
const MAX_WITNESS_WAITERS = 64
const MAX_WITNESS_VOLATILE = 64

function parkedCarryLine(slug: string, level: BuildPriority): string {
  return `build ${slug} (${level}): parked admission carried to the next pass — this pass's intake did not decide claims`
}

/** What one ticket preparation reached: a build `started`; the ticket `left`
 * the queue without a build (claim refused or bounced); it was `blocked` by
 * a blocker the claim found; the work deadline `carried` it to the next
 * invocation; or nothing durable was started and the loop must `stop`. */
type PreparationOutcome = 'started' | 'left' | 'blocked' | 'carried' | 'stop'

/** One ticket preparation's inputs: the ticket sample it prepares from, its
 * attempt, the node target and claim level admission resolved, and how the
 * caller records outcomes. `resume` marks a carried attempt the deferred
 * stage or preparation recovery continues (#1431). */
interface PreparationInput {
  ticket: Ticket
  attempt: TicketPreparation
  target:
    | { target: NonNullable<EventPayload<'build.created'>['target']>; branch: string }
    | undefined
  level: BuildPriority
  report: TickReport
  launched: Set<string>
  settle: (outcome: TargetedOutcome) => void
  resume?: true
  autoMergeUser?: string
  autoMergeSeedFact?: AutoMergeDefaultFact
}

/** Process-local launch coordination result. Durable lease acquisition remains
 * the BuildRunner's responsibility; "scheduled" means only that this process
 * accepted a runner launch rather than suppressing a known in-flight slug. */
export type LaunchRunnerResult = 'scheduled' | 'already-active'

export interface DispatcherDeps {
  /** Where `[orchestrator].enabled` is resolved for idle settlement
   * (`orchestratorEnabled`). Default `local`. */
  orchestratorHost?: OrchestratorHost
  /** Whether this process currently holds repository authority (SPEC §12).
   * Synchronous and without I/O. Absent means always true. When false, the
   * tick starts no further unit of work, and its durable new-work writes are
   * refused with `RepositoryAuthorityLapsed`. */
  holdsRepoAuthority?: () => boolean
  /** Hosted service origin whose `/webhooks/v1/github/` hook the daily
   * webhook ping targets (SPEC §8.10); absent → no ping. */
  webhookOrigin?: string
  /** Current selected-account presence; no store reads. */
  missingAccounts?: () => MissingAccountCredential[]
  accountCredentialSource?: MissingAccountCredential['source']
  store: BuildStore
  tickets: TicketSource
  workspaces: WorkspaceProvider
  /** Providers that owned workspaces recorded under an earlier
   * `[workspace].provider`, so their builds can still be released after a
   * configuration switch. A workspace is only ever reaped or released by the
   * provider named on its provisioned fact. */
  retiredWorkspaces?: readonly WorkspaceProvider[]
  forge: Forge
  config: Config
  /** Configuration-only publication for incompatible pins; never launches a runner. */
  repairBuildConfig?: (slug: string) => Promise<void>
  /** Current process snapshot, captured once at the beginning of each tick.
   * Omission preserves the cron/static-config API. */
  getConfig?: () => Config
  /** The repo this dispatcher serves — a local path (§15.7: `git ls-remote`
   * against it needs no network) or the repository's normalized origin when
   * there is no checkout (origin mode; base facts then come from the forge's
   * `remoteBranchSha`). One dispatcher per repo (§12). */
  repo: string
  /** Explicit normalized origin for the served repository. When set (origin
   * mode), the dispatcher never probes the checkout's git for its origin —
   * there is no checkout — and stamps created builds directly with it. */
  repoOrigin?: string
  /** The physical main checkout when one exists (checkout mode). Local
   * workspace providers (git-worktree) provision FROM it; origin mode has no
   * checkout, and its remote providers never need one. */
  checkout?: string
  exec: Exec
  /** Launch (or re-attach — §15.6-C, §15.7) a build-runner for `slug`. The
   * dispatcher never runs pipeline agents itself. The launcher reports local
   * single-flight suppression so resume/sweep counters describe real schedules. */
  launchRunner: (slug: string) => Promise<LaunchRunnerResult>
  /**
   * Non-interactive spec authoring for thin-but-groomed tickets (§6.3):
   * returns a candidate spec body, or null when the ticket cannot be
   * expanded. Pragmatism, documented: the seam returns only the body — the
   * dispatcher stamps the authoring agent's session id itself (via `ids`)
   * for the `spec.authored` actor/payload, rather than widening the seam to
   * return session metadata the fake would have to invent.
   */
  authorSpec?: (ticket: Ticket) => Promise<string | null>
  /** Start the repository-scoped observation workflow without awaiting it.
   * The owner must single-flight and track the promise; Dispatcher invokes
   * this after ready-ticket dispatch, independent of drain/build capacity.
   * Withheld while a foreign, provider-observable hosted-harvest execution is
   * still open: its guest owns the run's open session. */
  startHarvest?: () => void
  /** Optional one-shot judgment over the final conforming spec. The dispatcher
   * supplies cancellation and treats every absence/failure/invalid result as a
   * local deterministic fallback, so a failed proposal never prevents build
   * creation. Slug deduplication (`uniqueSlug`) can still fail the claim. */
  nameSlug?: (spec: string, signal: AbortSignal) => Promise<string | null>
  /** Settle pending publication for `slug` after durable proof that the
   * guest execution ended. Supplied by the DispatchLoop; the settlement stage
   * invokes it only on a recorded completion. */
  settlePublication?: (slug: string) => Promise<void>
  /** Slugs THIS process supervises in memory. The settlement stage skips
   * them: their completion chain owns the durable facts. */
  activeExecutions?: () => ReadonlySet<string>
  /** Hosted-harvest execution ids THIS process supervises in memory. The
   * harvest settlement stage skips them: their completion chain owns the
   * durable facts. */
  activeHarvestExecutions?: () => ReadonlySet<string>
  /** The agent-context stage, run last on every tick that still has budget
   * and repository authority. Absent: the tick captures nothing. */
  agentContext?: Pick<AgentContextCapture, 'run'>
  ids: IdSource
  clock: Clock
  opts?: DispatcherOpts
}

/** Latest `workspace.provisioned` not followed by a `workspace.released` —
 * the reducer deliberately ignores workspace events (liveness is the
 * dispatcher's concern), so the janitor scans the raw log. */
function openWorkspace(events: CurrentBuildFacts): OpenBuildWorkspace | null {
  return events.workspace
}

/** A conflicted integration node the engine routes to its reconcile runner
 * (#1471): the lease sweep may start it once it holds its slot. A blocked or
 * paused node decides `wait` first and is excluded. */
function nodeConflictRunnerDue(
  state: BuildState,
  decision: ReturnType<typeof decideNextFromFacts>,
): boolean {
  return (
    state.kind === 'node' &&
    state.nodeRestack?.conflict !== undefined &&
    decision.kind === 'run-phase' &&
    decision.phase === 'reconcile'
  )
}

/** The open workspace is the one a provider flagged `cleanup-required`: it
 * must be reaped and replaced, never launched into. */
function cleanupRequiredWorkspace(events: CurrentBuildFacts): boolean {
  return events.workspace !== null && events.latestWorkspace?.type === 'workspace.cleanup-required'
}

/** The build's base branch, from its own `build.created` fact (§15.3);
 * falls back to the repo config for logs missing one. */
function baseBranchOf(events: CurrentBuildFacts, config: Config): string {
  return events.baseBranch ?? config.baseBranch
}

/** An open optimization node whose latest spec revision has not had its
 * objective accepted yet. Read from reduced state alone: zero added reads. */
export function objectiveAcceptancePending(state: BuildState): boolean {
  return (
    state.kind === 'node' &&
    state.nodeOpened !== undefined &&
    state.optimization !== undefined &&
    state.status !== 'done' &&
    state.status !== 'aborted' &&
    (state.specRev ?? 0) > state.optimization.accepted.specRev
  )
}

function artifactRefOf(deposited: ArtifactMeta[]): ArtifactRef {
  const meta = deposited[0]
  if (!meta) throw new Error('spec deposit produced no artifact meta')
  return { kind: meta.kind, rev: meta.revision }
}

/**
 * Whether a repository-wide pause holds this build back from being given a
 * runner. Narrow on purpose, and the narrowness is load-bearing:
 *
 * - `queued` is exactly "a build record exists and no runner is attached" —
 *   the gap the repository pause exists to close. It is also the set bulk
 *   pause eligibility deliberately excludes, so the two halves of the control
 *   cover the whole space with no overlap.
 * - `running` builds are NOT held here. They are parked by the per-build pause
 *   the same keypress writes, and holding them in the dispatcher would strand
 *   `pendingCommands` delivery — the lease sweep is the only thing that
 *   re-attaches a runner so a build whose runner died can receive its abort or
 *   resume (§15.2.7).
 * - `done` / `aborted` / `blocked` / `paused` builds are the janitor's and the
 *   engine's business; the janitor is not gated, so abort and discard keep
 *   settling while the repository is at rest.
 */
export function heldByRepositoryPause(state: BuildState, paused: boolean): boolean {
  return paused && state.status === 'queued'
}

export const SWEEP_PIN_CACHE_CAPACITY = 128

/** Name the recovery step a workspace failure happened in. Missing account
 * credentials stay unwrapped: the dispatcher holds for them by type instead
 * of recording a failure. */
function errorText(error: unknown): string {
  return error instanceof Error ? error.message : String(error)
}

/** The report and dispatch-log line naming one carried ticket preparation. */
function preparationCarryLine(ticket: TicketRef, detail?: string): string {
  return (
    `ticket ${ticket.id}: preparation carried by the invocation budget; the next invocation runs it first` +
    (detail !== undefined ? ` — ${detail}` : '')
  )
}

/** The report and dispatch-log line naming one deferral by build and step. */
function deferralLine(slug: string, deferral: { step: DeferredWorkStep; detail?: string }): string {
  return (
    `build ${slug}: ${deferral.step} deferred by the invocation budget; the next invocation runs it first` +
    (deferral.detail !== undefined ? ` — ${deferral.detail}` : '')
  )
}

function stepAttributed(step: WorkspaceRecoveryStep, error: unknown): unknown {
  return error instanceof MissingAccountCredentialsError
    ? error
    : attributeRecoveryStep(step, error)
}

/** The facts a caller already read for one build's sweep pass. */
interface SweepCarry {
  facts: CurrentBuildFacts
  measured?: CapacityBuild[]
  keepGrace?: true
}

export class Dispatcher {
  // Only scheduling is cached. Eligibility facts still come from durable state,
  // and each admitted verification/publication samples the source this pass.
  private integrationInputs?: Promise<IntegrationObservationInputs>
  private integrationPublicationInputs?: Promise<IntegrationObservationInputs>
  private readonly integrationPolls = new Map<string, { key: string; at: number }>()
  private readonly integrationLandingPolls = new Map<string, { key: string; at: number }>()
  private integrationPollDue(
    polls: Map<string, { key: string; at: number }>,
    slug: string,
    key: string,
  ): boolean {
    const now = this.deps.clock().getTime()
    const previous = polls.get(slug)
    if (previous?.key === key && now - previous.at < 300_000) return false
    polls.set(slug, { key, at: now })
    return true
  }
  // Work targets are frozen; settled activity is refreshed only when its
  // compact readiness digest changes. Neither cache decides eligibility.
  private readonly nodePollingBuilds = new Map<
    string,
    {
      target?: string
      activity: Pick<BuildState, 'pollingActivity'>
      settledKey?: string
    }
  >()
  private readonly nodePollingTickReads = new Map<string, Promise<BuildState>>()
  /** Per-process cache of the foreign-target branch-arm lookup (AUT-1106),
   * keyed by target ticket id and invalidated by the target ticket's revision
   * and foreign dispatch-comment slugs. `scan` is the admission scan that last
   * consulted the entry; entries older than the previous scan are dropped. */
  private readonly foreignBranchCache = new Map<
    string,
    { fingerprint: string; branch: string | null; scan: number }
  >()
  private foreignScanGeneration = 0
  /** Last full in-memory witness per sampled destination, replaced on head
   * moves, so a long-running dispatcher walks Git at most once per head. */
  private readonly presenceWitnesses = new Map<
    string,
    { branch: string; head: string; witness: PresenceWitness }
  >()

  private async integrationClaimKey(slug: string, state: BuildState): Promise<string> {
    return nodeTicketObservationKey(state, await this.nodePollingChildren(slug))
  }
  private async nodePollingChildren(slug: string, refresh = false) {
    const children: {
      slug: string
      state: Pick<BuildState, 'pollingActivity'>
    }[] = []
    // The children index names every build that ever targeted or moved to or
    // from this node (#1512); nothing else is read.
    for (const entry of await this.relatedEntries({ childrenOf: slug })) {
      const { record, digest } = entry
      if (record.slug === slug) continue
      // The digest names every node a build ever targeted, so a build it does
      // not name can never be this node's child and needs no facts read.
      if (!digestNodeTargets(digest).includes(slug)) continue
      // A bounded pass lists unfiltered: a deferred child stays out, as the
      // filtered listing kept it out.
      if (this.boundedListings && (await this.checkCompatibility(entry))) continue
      const known = this.nodePollingBuilds.get(record.slug)
      // Only node relationships can move. Unrelated known work never needs
      // another full-facts read, even while it is running.
      if (digest.kind !== 'node' && known && known.target !== slug) continue
      const settledKey =
        digest.terminal && !digest.executionOpen
          ? JSON.stringify([
              digest.terminal,
              digest.readinessChangeSeq,
              digest.merged,
              digest.prClosed,
            ])
          : undefined
      let current = known
      if (!current || settledKey === undefined || current.settledKey !== settledKey) {
        let read =
          refresh || (known && known.settledKey !== settledKey)
            ? undefined
            : this.nodePollingTickReads.get(record.slug)
        if (!read) {
          read = this.store.buildFacts(record.slug).then((facts) => facts.state)
          this.nodePollingTickReads.set(record.slug, read)
        }
        const state = await read
        current = {
          target: state.target?.build,
          activity: { pollingActivity: state.pollingActivity },
          settledKey,
        }
        if (state.lastSeq > 0) this.nodePollingBuilds.set(record.slug, current)
      }
      if (current.target === slug) children.push({ slug: record.slug, state: current.activity })
    }
    return children
  }

  /** A ticket this pass moved changes what node observations see: a node
   * observed later in the pass, such as one a child's completion fanned out
   * to (#1493), reads the tracker again rather than this pass's sample. */
  private ticketsMoved(): void {
    this.integrationInputs = undefined
    this.integrationPublicationInputs = undefined
  }

  private observeIntegration(slug: string, publication = false) {
    const rejectedState = this.rejectedState()
    return observeIntegration(
      this.store,
      this.deps.tickets,
      slug,
      () => {
        if (publication) {
          this.integrationPublicationInputs ??= integrationObservationInputs(
            this.store,
            this.deps.tickets,
            this.deps.repo,
          )
          return this.integrationPublicationInputs
        }
        this.integrationInputs ??= integrationObservationInputs(
          this.store,
          this.deps.tickets,
          this.deps.repo,
        )
        return this.integrationInputs
      },
      rejectedState === undefined ? {} : { rejectedState },
    )
  }

  // Disposable parsed pins only. Current facts, live policy and cycle captures
  // are recomputed on every decision; action boundaries never use this cache.
  private readonly sweepPins = new Map<string, { revision: number; config: Config }>()

  /** Read at each decision boundary: artifact revisions are independent of events. */
  private async decideBuild(
    slug: string,
    state: Parameters<typeof decideNextFromFacts>[0],
    log: Parameters<typeof decideNextFromFacts>[1],
    report: TickReport,
    sweep = false,
  ): Promise<ReturnType<typeof decideNextFromFacts> | undefined> {
    let revision: number | undefined
    try {
      let pinned: Config | undefined
      let cacheable = false
      if (sweep && this.store.getLatestArtifactMeta) {
        try {
          const meta = await this.store.getLatestArtifactMeta(slug, BUILD_EFFECTIVE_CONFIG_ARTIFACT)
          if (meta === null) {
            this.sweepPins.delete(slug)
            return decideNextFromFacts(state, log, this.deps.config)
          }
          revision = meta.revision
          cacheable = true
          const cached = this.sweepPins.get(slug)
          if (cached?.revision === revision) {
            pinned = cached.config
            // Map insertion order is the deterministic LRU order.
            this.sweepPins.delete(slug)
            this.sweepPins.set(slug, cached)
          } else {
            this.sweepPins.delete(slug)
          }
        } catch (error) {
          if (!(error instanceof ArtifactMetaUnsupportedError)) throw error
          this.sweepPins.delete(slug)
        }
      }
      if (pinned === undefined) {
        let latest: Awaited<ReturnType<typeof readEffectivePipeline>>
        try {
          latest = await readEffectivePipeline(this.store, slug)
        } catch (error) {
          if (!(error instanceof EffectivePipelineUnreadable)) throw error
          revision = error.revision
          this.sweepPins.delete(slug)
          if (this.deps.repairBuildConfig === undefined) throw error
          await this.deps.repairBuildConfig(slug)
          try {
            latest = await readEffectivePipeline(this.store, slug)
          } catch (retry) {
            if (retry instanceof EffectivePipelineUnreadable) revision = retry.revision
            throw retry
          }
          if (latest === null) throw new Error('configuration repair deposited no pipeline')
        }
        if (latest === null) {
          this.sweepPins.delete(slug)
          return decideNextFromFacts(state, log, this.deps.config)
        }
        revision = latest.revision
        pinned = latest.config
        if (cacheable) {
          // A concurrent deposit may have advanced the revision after the probe:
          // label the bytes with the full response's revision, never the probe's.
          this.sweepPins.delete(slug)
          this.sweepPins.set(slug, { revision, config: pinned })
          if (this.sweepPins.size > SWEEP_PIN_CACHE_CAPACITY) {
            this.sweepPins.delete(this.sweepPins.keys().next().value!)
          }
        }
      }
      return decideNextFromFacts(
        state,
        log,
        await capturedBuildConfig(
          this.store,
          slug,
          state,
          composeBuildConfig(pinned, this.deps.config),
        ),
      )
    } catch (error) {
      this.sweepPins.delete(slug)
      this.discoveryOutstanding.add(slug)
      report.blockedDiagnostics.push(
        `build ${slug} pipeline${revision === undefined ? '' : ` revision ${revision}`} unavailable: pipeline decisions withheld; next tick retries. Restore readable build-branch configuration or use a compatible dispatcher version. ${error instanceof Error || isForgeFailure(error) ? error.message : String(error)}`,
      )
      return undefined
    }
  }

  /** Memoized normalized origin of the served repository (one git call per
   * dispatcher), recorded on created builds so ambient reads can accept a
   * differently located checkout of the same repository by origin equality.
   * Origin mode supplies it explicitly (deps.repoOrigin) and never execs. */
  private repoOrigin?: Promise<string | undefined>

  private resolveRepoOriginOnce(): Promise<string | undefined> {
    if (this.deps.repoOrigin !== undefined) {
      this.repoOrigin ??= Promise.resolve(this.deps.repoOrigin)
      return this.repoOrigin
    }
    // Probe the physical checkout, not the store identity: since the identity
    // change `deps.repo` is the normalized origin (or a path only for
    // origin-less fixtures), and `git remote get-url` in a URL cwd silently
    // loses the origin. Origin mode returns above and never execs.
    this.repoOrigin ??= resolveRepoOrigin(this.deps.checkout ?? this.deps.repo, this.deps.exec)
    return this.repoOrigin
  }
  private readonly leaseTtlMs: number
  private get doneState(): string {
    return (
      this.deps.opts?.doneState ??
      (this.deps.config.tickets.source === 'hosted' || this.deps.config.tickets.source === 'github'
        ? ticketLifecycle(this.deps.config.tickets).done
        : undefined) ??
      'Done'
    )
  }
  private readonly slugNamingTimeoutMs: number
  private readonly preparationEstimateMs: number
  private readonly maxHarvestRecoveryAttempts: number
  private readonly provisionStaleMs: number
  /** Process-local background provisioning, keyed by slug. A tick that sees a
   * slug here defers to the continuation; it never blocks on it. */
  private readonly continuations = new Map<string, ProvisionContinuation>()
  /** Per tick, rebuilt from durable state: builds launched so far, which
   * occupy a slot before their runner claims a lease. */
  private tickLaunched: ReadonlySet<string> = new Set()
  /** Per tick, in insertion order: builds whose deadline-gated work this tick
   * deferred for budget, with the first step seen and an optional detail. */
  private readonly tickDeferrals = new Map<
    string,
    { step: DeferredWorkStep; detail?: string; instance?: string }
  >()
  /** Per tick: deferrals already named in a report or teardown line. */
  private readonly reportedDeferrals = new Set<string>()
  /** Runner starts in flight in this process, including a deadline-cut
   * launch's settlement and an intake claim's first dispatch. Bounded
   * teardown awaits them (`settleCutStarts`). */
  private readonly startsInFlight = new Set<Promise<unknown>>()
  /** Per tick: carried builds the early stage took up, which the lease sweep
   * then skips so no build is swept twice in one tick. */
  private readonly tickPrioritized = new Set<string>()
  /** Per bounded tick (#1491): builds whose continuation status this pass
   * read, at most once each. */
  private readonly continuationClassified = new Set<string>()
  /** Per bounded tick: continuations classified due and not yet served,
   * with the facts their classification read. */
  private readonly continuationQueue = new Map<
    string,
    { record: BuildRecord; facts: CurrentBuildFacts; node?: NodeSlotNeed }
  >()
  /** Per bounded tick, in classification order: candidates a gate stopped
   * before their classification read. */
  private readonly continuationUnreached = new Map<string, BuildRecord>()
  /** Per bounded tick: the continuation whose serve is in flight, which a
   * pass the work deadline abandons before its launch began still carries. */
  private continuationServing: string | undefined
  /** Per tick: builds whose guarded runner start began, which a cut launch's
   * own settlement carries (`settleCutLaunch`). */
  private readonly tickStartsBegun = new Set<string>()
  /** Per bounded tick: builds the lease sweep started, or dispatch recovery
   * processed as queued. */
  private readonly tickSwept = new Set<string>()
  /** Per bounded tick: builds whose open execution settlement settled. */
  private readonly tickSettled = new Set<string>()
  /** Per bounded tick: continuations this pass carried to the next one. */
  private readonly tickContinuationCarries = new Set<string>()
  private continuationCarriesFinalized = false
  /** Per tick, in carried order: the durable `dispatcher.work-deferred` hint
   * entries not yet retired. An entry leaves only through `retireCarried`,
   * after its own early-stage pass showed it no longer needs priority. */
  private readonly carriedOutstanding = new Map<
    string,
    { step: DeferredWorkStep; visited: boolean; instance?: string }
  >()
  /** The durable hint as last read or written. */
  private recordedDeferrals: DeferredWorkEntry[] = []
  /** Per tick, keyed by attempt: ticket preparations this tick carried to
   * the next invocation (#1431), with the reason. */
  private readonly tickPreparationCarries = new Map<
    string,
    { ticket: TicketRef; detail?: string }
  >()
  /** Per tick, in carried order: the hint's carried preparation attempts not
   * yet retired. */
  private readonly carriedPreparationsOutstanding = new Map<
    string,
    { ticket: TicketRef; visited: boolean }
  >()
  /** Per tick: carried attempts the early stage resumed, which preparation
   * recovery then skips. */
  private readonly tickResumedAttempts = new Set<string>()
  /** The hint's preparation entries as last read or written. */
  private recordedPreparationCarries: CarriedPreparation[] = []
  /** The current tick's options, for writes made from deferral sites. */
  private tickOpts: TickOpts = {}
  /** Per tick: time and started/finished/carried counts per place of a bounded pass (#1495). */
  private pass = new PassPlaceTracker(() => this.deps.clock().getTime())

  /** Per bounded tick (#1495): active place, its hard stop and soft limit,
   * places that hit their soft limit, and places that drained their queue. */
  private activePlace: PassPlace | undefined
  private placeHardStopAt: number | undefined
  private placeSoftCutAt: number | undefined
  private readonly placeCutHit = new Set<PassPlace>()
  private readonly placeDone = new Set<PassPlace>()
  /** Latest wake position consumed by this pass (start + mid-pass polls). */
  private midPassWakePos = '0'
  /** Per tick: each build's `lastSeq` when its janitor visit finished, to
   * prevent self-wake janitor loops while allowing genuine external re-wakes. */
  private readonly janitorFinishedSeq = new Map<string, number>()
  /** Per tick: builds already checked for store-only settlement in Place 1. */
  private readonly storeSettledChecked = new Set<string>()
  /** Per tick: carried release-only cut-launch leases (Place 1). */
  private readonly carriedStoreSettlement = new Map<
    string,
    { instance?: string; visited: boolean }
  >()
  private readonly tickStoreSettlementCarries = new Map<string, StoreSettlementPending>()
  /** Per tick: carried Place 3 settlement items and new deferrals/suffix. */
  private carriedSettlement: SettlementPending[] = []
  private settlementRan = false
  private settlementPendingOut: SettlementPending[] | undefined
  private readonly tickSettlementDeferred = new Map<string, SettlementPending>()
  /** Per tick: carried Place 4 wait slugs, cadence timestamp, and suffix. */
  private carriedWaits: string[] = []
  private waitsRan = false
  private waitsPendingOut: string[] | undefined
  private nextWaitsCheckedAt: string | undefined
  /** Per tick: repository-scoped wake work (webhook health) pending for Place 5. */
  private repoWakeWorkPending = false
  private webhookHealthChecked = false
  private floorContinuationsRan = false
  private waitingLeavesReached = false
  private intakeExplicitlyForced = false
  private janitorBySlug = new Map<string, { record: BuildRecord; digest: BuildDigest }>()
  private wakeDiagnosticReported = false
  private readonly midPassWokenPending = new Set<string>()
  private placeCarriesFinalized = false
  /** Per tick (#1493): the `dispatcher.pass-state` the repository facts
   * recorded, if any, and the state this pass starts from: that one, or one
   * seeded once from the legacy `dispatcher.work-deferred` and
   * `dispatcher.pass-cursors` facts. Undefined until `runTick` loads it. */
  private recordedPassState: PassState | undefined
  private passStateBase: PassState = loadedPassState({})
  private passStateLoaded = false
  /** Per tick: what the wake reads answered, the builds due by now and the
   * latest repository wake seq; undefined wake when `runTick` made no read. */
  private tickWake: JanitorWake | undefined
  private tickDue: string[] = []
  private tickLeaseDue = new Set<string>()
  private tickLeaseDueAt: number | undefined
  private tickDiscoveryExpansion: string[] | undefined
  private readonly discoveryOutstanding = new Set<string>()
  private readonly discoveryUnreached = new Set<string>()
  private tickRepositoryWakeSeq: number | undefined
  /** Per tick: the instant the wake reads took as now, which the janitor's
   * selection and the pass state reuse. */
  private tickNow: Date | undefined
  /** Per tick: why the wake reads failed, reported once by the janitor. */
  private wakeDiagnostic: string | undefined
  /** Per tick: the janitor's selection, whether its stage started, and the
   * selected builds whose visit finished. */
  private janitorPlan: JanitorSelection | undefined
  private carriedWoken = new Set<string>()
  private janitorStageStarted = false
  private readonly janitorFinished = new Set<string>()
  private readonly janitorStarted = new Set<string>()
  /** Per tick (#1520): hosted identities resolved this tick, flushed or
   * not; the slugs still buffered for the next append; released entries;
   * dispatcher-created builds' claim-time identities; live resolutions
   * spent against `IDENTITY_RESOLUTIONS_PER_TICK`. */
  private readonly identityOverlay = new Map<string, { recorded: string; canonical: string }>()
  private readonly identityBuffered = new Set<string>()
  private readonly identityReleased = new Set<string>()
  private identityResolutions = 0
  /** Per tick (#1509): webhook delivery health, and the forge safety-poll
   * interval the janitor both plans and records with. */
  private tickWebhook: WebhookDeliveryHealth = { status: 'unavailable' }
  private tickSafetyIntervalMs = 0
  /** Per tick: where each janitor visit started, its build's `lastSeq` at
   * its first facts read. */
  private readonly janitorVisitCursors = new Map<string, number>()
  /** The forge changes the running janitor visit observed; undefined
   * outside a janitor visit. Visits run one at a time. */
  private visitForgeChanges: { cursor?: number; changes: ForgeChange[] } | undefined
  /** This pass's one pass-state write, shared by every later caller. */
  private passStateWritten: Promise<void> | undefined
  private passStateWriteFailure: string | undefined
  /** True while a bounded pass runs: its listings are unfiltered and each
   * build acted on is checked for mixed-version deferral itself (#1409). */
  private boundedListings = false
  /** Per bounded pass: each build's mixed-version verdict, checked at most
   * once and only when something acts on that build. */
  private readonly compatibilityVerdicts = new Map<string, Promise<boolean>>()
  /** Per tick: each build's record and digest as this tick last read them
   * (`buildEntry`, or the tick's build listing), which a served capacity
   * measurement serves as it serves facts. */
  private readonly tickEntries = new Map<string, { record: BuildRecord; digest: BuildDigest }>()
  /** Per tick: finished leaves the admission gate turned away or deferred,
   * with their priority. Intake reserves their slots. */
  private readonly slotWaiters = new Map<string, BuildPriority>()
  /** Per tick, in visit order: parked admissions that would have taken a free
   * slot before this tick's dispatch evaluated higher-level claims (SPEC §12
   * "Slot admission order"). Nothing was written for them;
   * `admitDeferredParked` retries each through its generic path. */
  private readonly deferredAdmissions = new Map<string, 'leaf' | 'node' | 'proposer'>()
  /** Per bounded tick: parked leaves this tick deferred whose retry has not
   * run, with their level (#1435). Whatever remains when the pass ends is
   * carried to the next pass (`finalizeParkedCarries`). */
  private readonly pendingParkedRetries = new Map<string, BuildPriority>()
  /** Per bounded tick: parked leaves this tick carried to the next pass. */
  private readonly tickParkedCarries = new Map<string, BuildPriority>()
  /** Per bounded tick: the repository change position, read once before the
   * first parked admission's capacity measurement. */
  private tickPosition: string | undefined
  /** Per bounded tick: the occupancy the latest deferring measurement saw. */
  private tickWitness: ParkedWitness | undefined
  /** Per bounded tick, in carried order: the hint's carried parked
   * admissions. Their admission boundary stays closed for the whole pass;
   * one is `decided` once admission evaluated it this pass. */
  private readonly carriedParked = new Map<string, { decided: boolean }>()
  /** Per bounded tick: the hint's witness for the carried admissions. */
  private carriedWitness: ParkedWitness | undefined
  private parkedCarriesFinalized = false
  /** The hint's `parked` entry as last read or written. */
  private recordedParked: ParkedCarry | undefined
  /** Nodes `admitWaitingNodes` admitted in its current verification pass, so
   * proposer admission counts them even when provisioning or launch failed. */
  private passNodeAdmissions: Set<string> | undefined
  /** Per tick: admission may defer non-urgent parked work. Opened by
   * `runTick` when claims can run, closed once claims were evaluated. */
  private admissionBoundary = false
  /** Per tick: this tick's admission scan decided claims at every level. Only
   * `dispatch` sets it. */
  private claimsEvaluated = false
  /** Per tick: the deferral key this tick's admission scan was forced for. */
  private forcedDeferralKey: string | undefined
  /** In memory: the last deferral key whose forced scan completed and whose
   * retries ran. An unchanged key lists again only when a scan is due on its
   * own, so idle ticks repeating one blocked state cost no extra listing. */
  private lastForcedDeferralKey: string | undefined
  /** Per tick: `opts.acceptNewWork` and the repository pause sampled by `runTick`. */
  private tickAcceptsNewWork = false
  private tickPaused = false
  /** Per tick: parked leaves whose sweep decision was `wait awaiting-pr`. A
   * projected wait for one of these is one tick stale and reserves nothing. */
  private readonly parkedSettled = new Set<string>()
  /** Start requests whose ticket has a target and blockers and that have
   * had one full pass with no free slot: the pass that may settle them
   * `blocked`. Later full-capacity ticks wait for a slot without one. */
  private startBlockersChecked = new Set<number>()

  // The repository landing revision is shared across nodes for this tick.
  // Only durable availability facts authorize the shortcut after restart. The
  // landing index covers mixed-version deferred builds, so the key matches
  // the one the node transaction records.
  private availabilityLandingKey?: string
  /** While the start pass's targeted dispatch runs: its deferral checks
   * serve this tick's retained facts (`servedBuildFacts`). */
  private startPass = false
  /** Per tick: late start tiers already honored, inside ordinary intake or
   * after it; each is honored at most once a tick. */
  private readonly lateStartTiersHonored = new Set<StartTier>()
  /** Per tick: start requests the late passes may still evaluate. Intake runs
   * a late pass before each level's first ready ticket, so the passes share
   * one allowance and a tick reads no more requests than one late pass. */
  private lateStartRequests = START_REQUESTS_PER_TICK
  /** Per tick: the start barrier (`startBarrier`), the highest tier with a
   * pending request the tick's allowance leaves unread. Sampled when the tick
   * starts, so admission before any start pass already respects it, and
   * raised by a pass that finds a request filed since unread. Every admission
   * path consults it through `admissionBarred` (SPEC §12). */
  private startBarrier: StartTier | undefined
  /** Per bounded tick (#1460): the admission and intake floor, computed once
   * from the work window when the tick starts. Undefined in an unbounded
   * tick, which has no floor, no live start reservations and no carry. */
  private passPlan: BoundedPassPlan | undefined
  /** Per bounded tick: whether early-starts, admission and intake began and
   * ended, which opens and closes each window's start fit. */
  private earlyStartsBegan = false
  private earlyStartsEnded = false
  private intakeBegan = false
  private intakeEnded = false
  /** Per bounded tick: a start window stopped reading on the journal budget. */
  private earlyReadsClosed = false
  private lateReadsClosed = false
  /** Per bounded tick: pending start requests this pass evaluated (reached a
   * non-time decision). They reserve while still pending and are not carried. */
  private readonly startsEvaluated = new Set<number>()
  /** Per bounded tick: waiting work deferred only behind early start
   * requests not yet evaluated, retried first after intake's scan. */
  private readonly startDeferred = new Set<string>()
  /** Per bounded tick: the hint's carried start requests, in read order. */
  private carriedStarts: number[] = []
  /** The hint's `starts` entry as last read or written. */
  private recordedStarts: number[] | undefined
  /** Per bounded tick: set once the pass has decided its start carry, so hint
   * writes earlier in the pass keep the recorded carry. */
  private startCarryFinal = false
  /**
   * Per bounded tick: the journal budget (#1460). The estimated start times
   * of the start-answering resumes this pass owes the next one, each its own
   * admission lookup plus the preparation estimate, summed. A pass journals a
   * start request only while that sum is below `W − F`, so every resume the
   * next pass owes starts before that pass's floor and every request a pass
   * reads is honored by the end of the next pass. With 1 s lookups and 30 s
   * preparations at the default window, a pass prepares one request,
   * journals four whose resumes start at 0, 31, 62 and 93 s, and carries the
   * rest, which the next pass reads first. Undefined until seeded.
   */
  private startJournalCostMs: number | undefined
  /** Per tick: the janitor's work listing, and the nonterminal children of
   * each node the landing turn asked for, read once per node per tick through
   * the children index (#1512), never from a new listing. */
  private janitorEntries?: { record: BuildRecord; digest: BuildDigest }[]
  private nodeChildren?: Map<string, Promise<BuildRecord[]>>
  /** Set once kernel Git proved unable to run this tick; later node work in
   * the same tick defers on it without spawning again. */
  private kernelGitUnavailable?: KernelGitUnavailable

  /** The incremental repository view every stage reads and writes through
   * (AUT-647): `deps.store` itself when the caller already wrapped it. */
  private readonly store: RepoViewStore

  /** `deps.settlePublication`, followed by a delta read of the build: the
   * guest-side settlement appends through its own store handle, which the view
   * only learns of by reading. */
  private get settlePublication(): ((slug: string) => Promise<void>) | undefined {
    const settle = this.deps.settlePublication
    if (settle === undefined) return undefined
    return async (slug) => {
      if (await deferMixedVersion(this.store, slug)) return
      try {
        await settle(slug)
      } finally {
        await this.store.refreshBuild(slug)
      }
    }
  }

  constructor(private readonly deps: DispatcherDeps) {
    this.store =
      deps.store instanceof RepoViewStore
        ? deps.store
        : new RepoViewStore(deps.store, { repo: deps.repo })
    // The janitor meter (#1481) sits above the health guard; the guard is
    // handed the unmetered forge, so its identity memo recognises a forge the
    // dispatch session already guarded, and metering returns its proxy.
    deps.forge = meterForge(
      guardForge(unmeter(deps.forge), {
        store: this.store,
        repo: deps.repo,
        name: deps.config.forge,
        now: deps.clock,
      }),
    )
    deps.exec = meterExec(deps.exec)
    deps.workspaces = meterWorkspaces(deps.workspaces)
    if (deps.retiredWorkspaces !== undefined)
      deps.retiredWorkspaces = deps.retiredWorkspaces.map(meterWorkspaces)
    deps.tickets = meterTickets(deps.tickets)
    this.leaseTtlMs = deps.opts?.leaseTtlMs ?? 0
    this.slugNamingTimeoutMs = deps.opts?.slugNamingTimeoutMs ?? DEFAULT_SLUG_NAMING_TIMEOUT_MS
    this.preparationEstimateMs = deps.opts?.preparationEstimateMs ?? DEFAULT_PREPARATION_ESTIMATE_MS
    this.maxHarvestRecoveryAttempts =
      deps.opts?.maxHarvestRecoveryAttempts ?? DEFAULT_MAX_HARVEST_RECOVERY_ATTEMPTS
    this.provisionStaleMs = deps.opts?.provisionStaleMs ?? DEFAULT_PROVISION_STALE_MS
  }

  /**
   * One cron-friendly pass (§3.3): deferred deadline-gated work (carried
   * provisions, cut launches and recoveries) → settlement →
   * janitor → interrupted dispatch recovery → optional startup resume →
   * lease sweep → dispatch. Startup resume is opt-in
   * because the CLI invokes it
   * once per command, while ordinary watch ticks must preserve policy parks.
   */
  /** Invocation-budget gate: true when a `deadlineAt` was supplied and the
   * clock already reads at or past it. Pure clock arithmetic — the per-item
   * loops consult this before starting each new forge/store transport call,
   * bounding the tick's overrun to the one call already in flight. */
  private outOfBudget(opts: TickOpts): boolean {
    return this.budgetSpent(opts) || this.deps.holdsRepoAuthority?.() === false
  }

  /** The invocation-budget half of `outOfBudget`: no clock read and no
   * authority check without a deadline, so an unbounded tick is unchanged. */
  private budgetSpent(opts: TickOpts): boolean {
    return (
      (opts.deadlineAt !== undefined && this.deps.clock().getTime() >= opts.deadlineAt) ||
      opts.workSignal?.aborted === true
    )
  }

  lastForgeRequests?: import('../ports/forge-telemetry').ForgeRequestCounts
  /** Latest primary rate-limit reading per resource, carried across ticks so
   * a cooldown tick with no wire request still reports the last known quota. */
  private readonly forgeRateLimits = new Map<string, ForgeRateLimitSnapshot>()

  /** Merges the view's retained durable tick sample (newest `observedAt` per
   * resource wins), then returns the bounded carried list. No store read: the
   * sample is the record the journal refresh already fetched. */
  private carriedRateLimits(): ForgeRateLimitSnapshot[] {
    const sample = this.store.lastTickSample()
    const durable =
      sample === undefined
        ? undefined
        : sample.outcome === 'completed'
          ? sample.counters.forgeRequests?.rateLimits
          : sample.forgeRequests?.rateLimits
    for (const entry of durable ?? []) {
      const parsed = forgeRateLimitSnapshotSchema.safeParse(entry)
      if (!parsed.success) continue
      const carried = this.forgeRateLimits.get(parsed.data.resource)
      if (
        carried === undefined ||
        Date.parse(parsed.data.observedAt) > Date.parse(carried.observedAt)
      )
        this.forgeRateLimits.set(parsed.data.resource, parsed.data)
    }
    const cutoff = this.deps.clock().getTime() - FORGE_RATE_LIMIT_RETENTION_MS
    for (const [resource, entry] of this.forgeRateLimits)
      if (Date.parse(entry.observedAt) < cutoff) this.forgeRateLimits.delete(resource)
    this.boundForgeRateLimits()
    return [...this.forgeRateLimits.values()].sort((a, b) => a.resource.localeCompare(b.resource))
  }

  private boundForgeRateLimits(): void {
    while (this.forgeRateLimits.size > FORGE_RATE_LIMIT_RESOURCES) {
      let oldest: ForgeRateLimitSnapshot | undefined
      for (const entry of this.forgeRateLimits.values())
        if (oldest === undefined || Date.parse(entry.observedAt) < Date.parse(oldest.observedAt))
          oldest = entry
      if (oldest === undefined) return
      this.forgeRateLimits.delete(oldest.resource)
    }
  }

  /** The forge request telemetry a tick that failed before or inside
   * {@link tick} persists: the last counts (or an honestly incomplete empty
   * count) carrying every known rate-limit reading. */
  failureForgeRequests(): import('../ports/forge-telemetry').ForgeRequestCounts | undefined {
    const rateLimits = this.carriedRateLimits()
    const base = this.lastForgeRequests
    if (base === undefined && rateLimits.length === 0) return undefined
    const { rateLimits: _previous, ...rest } = base ?? {
      total: 0,
      unattributed: 0,
      builds: [],
      complete: false,
    }
    return { ...rest, ...(rateLimits.length > 0 ? { rateLimits } : {}) }
  }

  async tick(opts: TickOpts = {}): Promise<TickReport> {
    this.kernelGitUnavailable = undefined
    this.tickAbandonments = []
    this.tickDeadlineAt = opts.deadlineAt
    this.janitorEntries = undefined
    this.nodeChildren = undefined
    this.availabilityLandingKey = undefined
    const builds = new Map<string, number>()
    let total = 0
    let unattributed = 0
    const categories = { restPrimary: 0, restNotModified: 0, graphql: 0 }
    let classified = this.deps.forge.name === 'github'
    const stop = this.deps.forge.observeRequests?.((request) => {
      const build = request.build ?? forgeRequestContext().build
      noteJanitorCall('forge')
      total++
      if (request.outcome) {
        categories[request.outcome]++
        classified = true
      }
      if (build) builds.set(build, (builds.get(build) ?? 0) + 1)
      else unattributed++
      if (request.rateLimit) {
        const observation = forgeRateLimitObservationSchema.safeParse(request.rateLimit)
        if (observation.success) {
          this.forgeRateLimits.set(observation.data.resource, {
            ...observation.data,
            observedAt: this.deps.clock().toISOString(),
          })
          this.boundForgeRateLimits()
        }
      }
    })
    const counts = () => {
      const rateLimits = this.carriedRateLimits()
      return {
        total,
        ...(classified ? categories : {}),
        unattributed,
        builds: [...builds]
          .map(([build, requests]) => ({ build, requests }))
          .sort((a, b) => b.requests - a.requests || a.build.localeCompare(b.build))
          .slice(0, 10),
        complete: true,
        ...(rateLimits.length > 0 ? { rateLimits } : {}),
      }
    }
    this.lastForgeRequests = undefined
    this.pass = new PassPlaceTracker(() => this.deps.clock().getTime())
    this.activePlace = undefined
    this.placeHardStopAt = undefined
    this.placeSoftCutAt = undefined
    this.placeCutHit.clear()
    this.placeDone.clear()
    this.midPassWakePos = '0'
    this.janitorFinishedSeq.clear()
    this.storeSettledChecked.clear()
    this.carriedStoreSettlement.clear()
    this.tickStoreSettlementCarries.clear()
    this.carriedSettlement = []
    this.settlementRan = false
    this.settlementPendingOut = undefined
    this.tickSettlementDeferred.clear()
    this.carriedWaits = []
    this.waitsRan = false
    this.waitsPendingOut = undefined
    this.nextWaitsCheckedAt = undefined
    this.repoWakeWorkPending = false
    this.webhookHealthChecked = false
    this.floorContinuationsRan = false
    this.waitingLeavesReached = false
    this.intakeExplicitlyForced = false
    this.janitorBySlug.clear()
    this.wakeDiagnosticReported = false
    this.midPassWokenPending.clear()
    this.placeCarriesFinalized = false
    this.janitorPass = new JanitorPassMeter(() => this.janitorClock())
    this.janitorVisitsBuffered = false
    this.janitorDeposit = undefined
    this.janitorVisitWriteFailure = undefined
    this.passStateWritten = undefined
    this.passStateWriteFailure = undefined
    this.passStateLoaded = false
    this.janitorPlan = undefined
    this.carriedWoken.clear()
    this.janitorStageStarted = false
    this.janitorFinished.clear()
    this.janitorStarted.clear()
    this.identityOverlay.clear()
    this.identityBuffered.clear()
    this.identityReleased.clear()
    this.identityResolutions = 0
    this.tickWebhook = { status: 'unavailable' }
    this.tickSafetyIntervalMs = 0
    this.janitorVisitCursors.clear()
    this.visitForgeChanges = undefined
    this.compatibilityVerdicts.clear()
    this.tickEntries.clear()
    this.boundedListings = opts.deadlineAt !== undefined
    try {
      const report = await (this.deps.forge.withReadScope
        ? this.deps.forge.withReadScope(() => this.runTick(opts))
        : this.runTick(opts))
      if (stop || this.deps.config.forge === 'local-git') report.forgeRequests = counts()
      // Every early return of `runTick` carries the parked admissions it
      // deferred and did not retry, and leaves its positions.
      if (opts.deadlineAt !== undefined) {
        this.finalizeContinuationCarries()
        this.finalizeParkedCarries()
        this.finalizePlaceCarries()
        this.startCarryFinal = true
      }
      // One pass-state write (#1493); a bounded invocation's teardown makes
      // it instead, after cut starts and provisioning abandonment settle.
      if (opts.passStateInTeardown !== true) await this.persistPassState()
      await this.persistJanitorVisits()
      this.finishDeferrals(report)
      report.janitorDiagnostics.push(...this.tickAbandonments)
      if (this.janitorVisitWriteFailure !== undefined)
        report.janitorDiagnostics.push(
          `janitor visit samples not recorded — ${this.janitorVisitWriteFailure}`,
        )
      this.janitorVisitWriteFailure = undefined
      const places = opts.deadlineAt === undefined ? [] : this.pass.summary()
      if (places.length > 0) report.places = places
      return report
    } catch (error) {
      try {
        if (opts.passStateInTeardown !== true) await this.persistPassState()
      } catch {
        // The tick's own failure is the one reported.
      }
      throw this.withTickAbandonments(error)
    } finally {
      this.boundedListings = false
      this.tickAbandonments = []
      if (stop || this.deps.config.forge === 'local-git') this.lastForgeRequests = counts()
      stop?.()
    }
  }

  /** The current tick's invocation deadline, consulted by the provisioning
   * budget gate. Undefined for unbounded (watch/foreground) ticks. */
  private tickDeadlineAt: number | undefined

  /** Ticket preparations durably abandoned during the current tick. Drained
   * once by `tick()` into its report or its rejection, so later ticks never
   * repeat them. At most 8 recoveries plus one inline abandonment per tick. */
  private tickAbandonments: string[] = []

  /** A failed tick still reports the attempts it abandoned. The rejection
   * keeps its type: the lines are appended to a writable message in place. */
  private withTickAbandonments(error: unknown): unknown {
    if (this.tickAbandonments.length === 0) return error
    const lines = `abandoned ticket preparations this tick: ${this.tickAbandonments.join('; ')}`
    if (error instanceof Error) {
      try {
        error.message = `${error.message}; ${lines}`
        return error
      } catch {
        // A frozen or non-writable message falls through to a wrapper.
      }
    }
    return new AggregateError([error], `${String(error)}; ${lines}`, {
      cause: error,
    })
  }

  private async runTick(opts: TickOpts): Promise<TickReport> {
    this.integrationInputs = undefined
    this.integrationPublicationInputs = undefined
    this.nodePollingTickReads.clear()
    this.slotWaiters.clear()
    this.lateStartTiersHonored.clear()
    this.lateStartRequests = START_REQUESTS_PER_TICK
    this.startBarrier = undefined
    this.passPlan =
      opts.deadlineAt === undefined
        ? undefined
        : boundedPassPlan(
            opts.deadlineAt - this.deps.clock().getTime(),
            opts.deadlineAt,
            this.preparationEstimateMs,
          )
    this.earlyStartsBegan = this.earlyStartsEnded = false
    this.intakeBegan = this.intakeEnded = false
    this.earlyReadsClosed = this.lateReadsClosed = false
    this.startsEvaluated.clear()
    this.startDeferred.clear()
    this.carriedStarts = []
    this.startCarryFinal = false
    this.startJournalCostMs = undefined
    this.parkedSettled.clear()
    this.deferredAdmissions.clear()
    this.pendingParkedRetries.clear()
    this.tickParkedCarries.clear()
    this.tickPosition = undefined
    this.tickWitness = undefined
    this.carriedParked.clear()
    this.carriedWitness = undefined
    this.parkedCarriesFinalized = false
    this.tickDeferrals.clear()
    this.reportedDeferrals.clear()
    this.deferralsFinished = false
    this.tickPrioritized.clear()
    this.continuationClassified.clear()
    this.continuationQueue.clear()
    this.continuationUnreached.clear()
    this.continuationServing = undefined
    this.tickStartsBegun.clear()
    this.tickSwept.clear()
    this.tickSettled.clear()
    this.tickContinuationCarries.clear()
    this.continuationCarriesFinalized = false
    this.carriedOutstanding.clear()
    this.tickPreparationCarries.clear()
    this.carriedPreparationsOutstanding.clear()
    this.tickResumedAttempts.clear()
    this.tickOpts = opts
    this.tickWake = undefined
    this.tickDue = []
    this.tickLeaseDue.clear()
    this.tickLeaseDueAt = undefined
    this.tickDiscoveryExpansion = undefined
    this.discoveryOutstanding.clear()
    this.discoveryUnreached.clear()
    this.tickRepositoryWakeSeq = undefined
    this.tickNow = undefined
    this.wakeDiagnostic = undefined
    this.admissionBoundary = false
    this.claimsEvaluated = false
    this.forcedDeferralKey = undefined
    // One immutable config for this complete decision pass (refreshed on
    // mid-pass `dispatcher.config-reloaded` repository wakes in bounded mode).
    this.deps.config = this.deps.getConfig?.() ?? this.deps.config
    if (opts.viewRefreshed !== true) await this.store.refresh()
    // The durable pass state from the previous invocation (#1493, #1495): zero
    // extra reads, it is part of the repository facts the refresh reduced.
    // Without one, legacy carries seed it once.
    const loadedFacts = this.store.repositoryFacts()
    this.passStateBase = loadedPassState(loadedFacts)
    const recorded =
      loadedFacts.passState === undefined ? undefined : canonicalPassState(loadedFacts.passState)
    this.recordedPassState = passStateEqual(loadedFacts.passState, this.passStateBase)
      ? recorded
      : undefined
    this.passStateLoaded = true
    const pp = this.passStateBase.placePending
    for (const { slug, instance } of pp?.storeSettlement ?? [])
      if (!this.carriedStoreSettlement.has(slug))
        this.carriedStoreSettlement.set(slug, {
          visited: false,
          ...(instance !== undefined ? { instance } : {}),
        })
    this.recordedDeferrals = (pp?.continuations ?? []).map(({ slug, step, instance }) => ({
      slug,
      step: step ?? 'launch',
      ...(instance !== undefined ? { instance } : {}),
    }))
    for (const { slug, step, instance } of this.recordedDeferrals)
      if (!this.carriedOutstanding.has(slug))
        this.carriedOutstanding.set(slug, {
          step,
          visited: false,
          ...(instance !== undefined ? { instance } : {}),
        })
    this.carriedSettlement = (pp?.settlement ?? []).map((item) => ({ ...item }))
    this.carriedWaits = [...(pp?.waits ?? [])]
    this.nextWaitsCheckedAt = this.passStateBase.waitsCheckedAt
    this.recordedPreparationCarries = (this.passStateBase.tickets ?? []).map(
      ({ ticket, attempt }) => ({ ticket, attempt }),
    )
    for (const { ticket, attempt } of this.recordedPreparationCarries)
      if (!this.carriedPreparationsOutstanding.has(attempt))
        this.carriedPreparationsOutstanding.set(attempt, { ticket, visited: false })
    // Carried parked admissions (#1435): only a bounded pass decides them;
    // an unbounded one keeps the entry as it is.
    this.recordedParked =
      this.passStateBase.parked === undefined
        ? undefined
        : structuredClone(this.passStateBase.parked)
    if (opts.deadlineAt !== undefined && this.recordedParked !== undefined) {
      for (const slug of this.recordedParked.slugs)
        if (!this.carriedParked.has(slug)) this.carriedParked.set(slug, { decided: false })
      this.carriedWitness = this.recordedParked.witness
    }
    // Carried start requests (#1460): only a bounded pass reads or rewrites them.
    this.recordedStarts =
      this.passStateBase.starts === undefined ? undefined : [...this.passStateBase.starts]
    if (opts.deadlineAt !== undefined) this.carriedStarts = [...(this.recordedStarts ?? [])]
    // Which builds woke, which are due, before any place lists the fleet.
    if (!opts.observationOnly) await this.readWakes()
    const wake = this.tickWake as JanitorWake | undefined
    this.midPassWakePos = typeof wake === 'object' ? wake.position : '0'
    // A pending start request measures capacity from the facts this tick's
    // fleet-wide reads load anyway; keep them only then.
    this.store.retainBuildFacts(
      Object.keys(this.store.repositoryFacts().ticketStarts.pending).length > 0,
    )
    const report = emptyTickReport()
    this.inFlightReport = report
    this.restoreScan(report)
    const launched = new Set<string>()
    this.tickLaunched = launched
    const repoFacts = this.store.repositoryFacts()
    if (this.deps.missingAccounts) await this.reconcileAccountPresence(this.deps.missingAccounts())
    this.tickPaused = repoFacts.settings.paused
    this.tickAcceptsNewWork = opts.acceptNewWork !== false
    this.intakeExplicitlyForced =
      opts.acceptNewWork !== undefined && opts.acceptNewWork !== repoFacts.settings.intake
    this.admissionBoundary =
      !opts.observationOnly &&
      this.claimsCanRun({ acceptNewWork: this.tickAcceptsNewWork }, this.tickPaused)
    this.startBarrier =
      opts.deadlineAt === undefined && Object.keys(this.startClaims()).length > 0
        ? startBarrier(Object.values(repoFacts.ticketStarts.pending))
        : undefined
    if (this.outOfBudget(opts)) return report
    if (opts.deadlineAt === undefined) {
      await this.runUnboundedTick(opts, report, launched)
      return report
    }
    await this.runBoundedTick(opts, report, launched)
    return report
  }

  /** Unbounded pass (`opts.deadlineAt === undefined`): keeps the existing
   * non-floor, non-limit execution and omits place records. */
  private async runUnboundedTick(
    opts: TickOpts,
    report: TickReport,
    launched: Set<string>,
  ): Promise<void> {
    const paused = this.tickPaused
    const autoMergeUser = undefined
    const autoMergeSeedFact = undefined
    if (!opts.observationOnly)
      await withCallerStage('continuations', () =>
        this.serviceDeferredWork(report, launched, paused, opts),
      )
    await withCallerStage('settlement', async () => {
      await this.settleForeignExecutions(report, opts)
      await this.settleHarvestExecutions(opts)
      await this.settleOrchestratorSandboxes(report, opts)
    })
    if (opts.observationOnly) return
    await withCallerStage('admission', () =>
      this.recoverTicketPreparations(report, launched, paused, opts),
    )
    await withCallerStage('woken', () => this.janitor(report, launched, opts))
    await withCallerStage('settlement', async () => {
      await this.settleHandbacks(opts)
      await this.recoverDispatches(report, launched, paused, opts)
      if (opts.resumeCurrent === true) await this.resumeCurrent(report, launched, paused, opts)
      await this.pingWebhookIfDue(report, opts)
    })
    await withCallerStage('admission', () => this.leaseSweep(report, launched, paused, opts))
    await withCallerStage('admission', async () => {
      await this.admitWaitingNodes(report, launched, opts)
      await this.honorStartRequests(
        report,
        launched,
        autoMergeUser,
        paused,
        opts,
        EARLY_START_TIERS,
      )
    })
    await withCallerStage('intake', async () => {
      if (opts.acceptNewWork !== false)
        await this.dispatch(report, launched, autoMergeUser, paused, opts, autoMergeSeedFact)
      await this.admitDeferredParked(report, launched, paused, opts)
      const lateTiers = LATE_START_TIERS.filter((tier) => !this.lateStartTiersHonored.has(tier))
      if (lateTiers.length > 0)
        await this.honorStartRequests(report, launched, autoMergeUser, paused, opts, lateTiers)
      await this.triggerHarvest()
      await this.captureAgentContext(report, opts)
    })
  }

  /** Priority-ordered bounded pass (#1495, RFC 0008 §8):
   * Before the floor (`floorAt = deadlineAt − F`):
   *   1. `store-settlement` (all time before floor)
   *   2. `continuations` (all time before floor)
   *   3. `settlement` (half time left before floor)
   *   4. `waits` (first item while < floorAt, then half time left)
   *   5. `woken` (half time left before floor)
   *   6. `due` (half time left before floor)
   * Inside the floor:
   *   7. `early-starts` (until `intakeAt`)
   *   8. `floor-continuations` (until `intakeAt`)
   *   9. `admission` (until `intakeAt`)
   *  10. `intake` (claims/retries until `intakeCut`, scan/harvest/context until `deadlineAt`)
   */
  private async runBoundedTick(
    opts: TickOpts,
    report: TickReport,
    launched: Set<string>,
  ): Promise<void> {
    const plan = this.passPlan!
    const deadlineAt = opts.deadlineAt!
    const autoMergeUser = undefined
    const autoMergeSeedFact = undefined
    if (opts.observationOnly) {
      await this.runBoundedPlace('store-settlement', () =>
        this.runStoreSettlementPlace(report, launched),
      )
      if (!this.outOfBudget(opts))
        await this.runBoundedPlace('settlement', (placeOpts) =>
          this.runSettlementPlace(report, placeOpts),
        )
      return
    }
    const preFloorOrder: readonly PassPlace[] = [
      'store-settlement',
      'continuations',
      'settlement',
      'waits',
      'woken',
      'due',
    ]
    const settlementDone = new Set<string>()
    const waitsDone = new Set<string>()
    let openWaitsDone = false
    while (!this.outOfBudget(opts) && this.deps.clock().getTime() < plan.floorAt) {
      const next = preFloorOrder.find(
        (place) => !this.placeDone.has(place) && !this.placeCutHit.has(place),
      )
      if (next === undefined) break
      switch (next) {
        case 'store-settlement':
          await this.runBoundedPlace('store-settlement', () =>
            this.runStoreSettlementPlace(report, launched),
          )
          break
        case 'continuations':
          await this.runBoundedPlace('continuations', () =>
            this.runContinuationsPlace(report, launched),
          )
          break
        case 'settlement':
          await this.runBoundedPlace('settlement', (placeOpts) =>
            this.runSettlementPlace(report, placeOpts, settlementDone),
          )
          break
        case 'waits':
          await this.runBoundedPlace('waits', () =>
            this.runWaitsPlace(report, waitsDone, {
              get done() {
                return openWaitsDone
              },
              set done(v: boolean) {
                openWaitsDone = v
              },
            }),
          )
          break
        case 'woken':
          await this.runBoundedPlace('woken', () => this.runWokenPlace(report, launched))
          break
        case 'due':
          await this.runBoundedPlace('due', () => this.runDuePlace(report, launched))
          break
      }
    }
    if (this.outOfBudget(opts)) return

    // ── Floor Places (7 → 10) ────────────────────────────────────────────────
    // Place 7: early-starts (until intakeAt)
    try {
      if (this.deps.clock().getTime() < plan.intakeAt && !this.outOfBudget(opts)) {
        this.earlyStartsBegan = true
        await this.runBoundedPlace('early-starts', (placeOpts) =>
          this.runEarlyStartsPlace(report, launched, autoMergeUser, placeOpts),
        )
      }
    } finally {
      this.earlyStartsEnded = true
    }
    if (this.outOfBudget(opts)) return

    // Place 8: floor-continuations (until intakeAt)
    if (this.deps.clock().getTime() < plan.intakeAt && !this.outOfBudget(opts)) {
      this.floorContinuationsRan = true
      await this.runBoundedPlace('floor-continuations', () =>
        this.runFloorContinuationsPlace(report, launched),
      )
    }
    if (this.outOfBudget(opts)) return

    // Place 9: admission (until intakeAt)
    if (this.deps.clock().getTime() < plan.intakeAt && !this.outOfBudget(opts)) {
      await this.runBoundedPlace('admission', (placeOpts) =>
        this.runAdmissionPlace(report, launched, autoMergeUser, placeOpts),
      )
    }
    if (this.outOfBudget(opts)) return

    // Place 10: intake (claims/retries until intakeCut, scan/harvest/context to deadlineAt)
    try {
      if (!this.outOfBudget(opts)) {
        this.intakeBegan = true
        await this.runBoundedPlace('intake', (placeOpts) =>
          this.runIntakePlace(report, launched, autoMergeUser, autoMergeSeedFact, placeOpts),
        )
      }
    } finally {
      this.intakeEnded = true
    }
    void deadlineAt
  }

  private hasHigherPreFloorWork(current: PassPlace): boolean {
    const idx = PRE_FLOOR_PLACES.indexOf(current)
    if (idx <= 0) return false
    for (let i = 0; i < idx; i++) {
      const place = PRE_FLOOR_PLACES[i]!
      if (!this.placeDone.has(place) && !this.placeCutHit.has(place)) return true
    }
    return false
  }

  /** Run one bounded place with caller attribution, hard stop, soft limit, and
   * place re-entry accumulation. */
  private async runBoundedPlace(
    place: PassPlace,
    run: (placeOpts: TickOpts) => Promise<void>,
  ): Promise<void> {
    const plan = this.passPlan!
    const deadlineAt = this.tickOpts.deadlineAt!
    const startedAt = this.deps.clock().getTime()
    const hardStopAt = placeHardStop(place, plan, deadlineAt)
    const softCutAt = placeCut(place, startedAt, plan, deadlineAt)
    this.pass.begin(place)
    this.activePlace = place
    this.placeHardStopAt = hardStopAt
    this.placeSoftCutAt = softCutAt
    const placeOpts: TickOpts = {
      ...this.tickOpts,
      deadlineAt: Math.min(deadlineAt, softCutAt),
    }
    try {
      await withCallerStage(place, () => run(placeOpts))
    } finally {
      this.activePlace = undefined
      this.placeHardStopAt = undefined
      this.placeSoftCutAt = undefined
      this.pass.end(this.outOfBudget(this.tickOpts))
    }
  }

  /** Whether the running bounded place's hard stop has passed (`floorAt`
   * before the floor, `intakeAt` in `early-starts`/`floor-continuations`/`admission`). */
  private hardStopReached(): boolean {
    return this.placeHardStopAt !== undefined && this.deps.clock().getTime() >= this.placeHardStopAt
  }

  /** Per-item gate for every bounded place loop (#1495). In an unbounded pass,
   * delegates directly to `!outOfBudget`. */
  private placeGate(opts?: TickOpts): boolean {
    const active = this.activePlace
    if (active === undefined) return !this.outOfBudget(opts ?? this.tickOpts)
    if (this.outOfBudget(this.tickOpts)) {
      this.pass.stop('deadline')
      return false
    }
    const now = this.deps.clock().getTime()
    if (this.placeHardStopAt !== undefined && now >= this.placeHardStopAt) {
      this.pass.stop(isPreFloorPlace(active) ? 'floor' : 'limit')
      return false
    }
    const softCut = opts?.deadlineAt ?? this.placeSoftCutAt
    if (softCut !== undefined && now >= softCut) {
      if (
        !placeFirstItemAllowed(
          active,
          this.pass.startedCount(active),
          now,
          this.placeHardStopAt ?? Infinity,
        )
      ) {
        this.pass.stop('limit')
        if (isPreFloorPlace(active)) this.placeCutHit.add(active)
        return false
      }
    }
    return true
  }

  /** Gate and record start of one item in the active place (used by shared
   * loops that also run in unbounded passes). */
  private passItem(opts: TickOpts): boolean {
    if (!this.placeGate(opts)) return false
    this.pass.start()
    return true
  }

  /**
   * Mid-pass wake polling (#1495, RFC 0008 §8): called between work items in a
   * busy bounded pass (never on an idle pass with 0 started items). Performs
   * one constant `getRepoWakeHead` read; returns immediately with zero further
   * reads when unchanged. When the head moved:
   * - reads `listBuildsChangedSince(repo, pos, { wake: true })` and resolves
   *   named entries for newly woken builds + fanned-out `nodeTargets`;
   * - prevents self-wake janitor loops via `janitorFinishedSeq` while still
   *   promoting continuations and nodeTargets;
   * - unconditionally calls `store.refreshJournalIfChanged()` (independent of
   *   `feed.builds`) and refreshes live repository settings, config, owed
   *   sweep, and repo-scoped wake work when `repositoryWakeSeq` advanced.
   */
  private async pollMidPassWakes(): Promise<boolean> {
    if (
      this.passPlan === undefined ||
      this.pass.totalStarted() === 0 ||
      this.outOfBudget(this.tickOpts) ||
      this.tickWake === 'unavailable'
    )
      return false
    const { repo } = this.deps
    let head: string
    try {
      head = await this.store.getRepoWakeHead(repo)
    } catch (error) {
      rethrowAuthorityLapse(error)
      return false
    }
    const factsBefore = this.store.repositoryFacts()
    const repoWakeAlreadyFolded =
      factsBefore.repositoryWakeSeq !== undefined &&
      factsBefore.repositoryWakeSeq > (this.tickRepositoryWakeSeq ?? -1)
    if (BigInt(head) <= BigInt(this.midPassWakePos) && !repoWakeAlreadyFolded) return false

    let feed: ChangedBuilds
    try {
      feed = await this.store.listBuildsChangedSince(repo, this.midPassWakePos, { wake: true })
    } catch (error) {
      rethrowAuthorityLapse(error)
      return false
    }
    this.midPassWakePos = feed.position
    const wokenSlugs = feed.builds.map(({ slug }) => slug)
    const currentWake = this.tickWake as JanitorWake | undefined
    if (typeof currentWake === 'object') {
      this.tickWake = {
        head: feed.position,
        builds: [...new Set([...currentWake.builds, ...wokenSlugs])],
        position: feed.position,
      }
    }
    if (this.janitorPlan !== undefined && !this.janitorPlan.degraded) {
      this.janitorPlan.nextWatermark = feed.position
    }

    let wokeAny = false
    if (wokenSlugs.length > 0) {
      this.store.noteChanged(wokenSlugs)
      const wokenEntries = await this.store.buildEntries(wokenSlugs)
      const fanOutSlugs: string[] = []
      for (const entry of wokenEntries) {
        this.tickEntries.set(entry.record.slug, entry)
        for (const node of entry.digest.nodeTargets ?? [])
          if (!wokenSlugs.includes(node) && !fanOutSlugs.includes(node)) fanOutSlugs.push(node)
      }
      let fanOutEntries: { record: BuildRecord; digest: BuildDigest }[] = []
      if (fanOutSlugs.length > 0) {
        this.store.noteChanged(fanOutSlugs)
        fanOutEntries = await this.store.buildEntries(fanOutSlugs)
        for (const entry of fanOutEntries) this.tickEntries.set(entry.record.slug, entry)
      }

      const janitorCandidates: {
        entry: { record: BuildRecord; digest: BuildDigest }
        wasVisited: boolean
      }[] = []
      for (const entry of wokenEntries) {
        const slug = entry.record.slug
        const selfSeq = this.store.lastAppendedSeq(slug)
        const finishedSeq = this.janitorFinishedSeq.get(slug)
        let selfWake = false
        let selfOnlyWrite = false
        if (selfSeq !== undefined || finishedSeq !== undefined) {
          try {
            const facts = await this.store.buildFacts(slug)
            if (selfSeq !== undefined && facts.state.lastSeq <= selfSeq) selfOnlyWrite = true
            if (finishedSeq !== undefined && facts.state.lastSeq <= finishedSeq) selfWake = true
          } catch (error) {
            rethrowAuthorityLapse(error)
          }
        }
        if (!selfOnlyWrite) {
          this.storeSettledChecked.delete(slug)
          if (!this.runnerStarting(slug, this.tickLaunched)) {
            this.continuationClassified.delete(slug)
            this.tickPrioritized.delete(slug)
            this.tickSwept.delete(slug)
          }
          this.placeDone.delete('store-settlement')
          this.placeDone.delete('continuations')
          if (entry.digest.waitPending === true) this.placeDone.delete('waits')
        }
        if (!selfWake && !selfOnlyWrite) {
          const wasVisited = this.janitorStarted.has(slug) || this.janitorFinished.has(slug)
          this.janitorStarted.delete(slug)
          this.janitorFinished.delete(slug)
          this.janitorFinishedSeq.delete(slug)
          if (isWorkDigest(entry.digest) || entry.digest.integrationAuditPending === true)
            janitorCandidates.push({ entry, wasVisited })
        }
        if (!selfOnlyWrite) wokeAny = true
      }
      for (const entry of fanOutEntries) {
        const slug = entry.record.slug
        this.storeSettledChecked.delete(slug)
        if (!this.runnerStarting(slug, this.tickLaunched)) {
          this.continuationClassified.delete(slug)
          this.tickPrioritized.delete(slug)
          this.tickSwept.delete(slug)
        }
        const wasVisited = this.janitorStarted.has(slug) || this.janitorFinished.has(slug)
        this.janitorStarted.delete(slug)
        this.janitorFinished.delete(slug)
        this.janitorFinishedSeq.delete(slug)
        if (isWorkDigest(entry.digest) || entry.digest.integrationAuditPending === true)
          janitorCandidates.push({ entry, wasVisited })
        this.placeDone.delete('store-settlement')
        this.placeDone.delete('continuations')
        wokeAny = true
      }

      if (janitorCandidates.length > 0) {
        this.insertMidPassWoken(janitorCandidates)
        this.placeDone.delete('woken')
      }
    }

    // Repository wakes: check independently of whether `feed.builds` is empty
    // or non-empty (so a repo wake preceding a build wake in the same interval
    // is never missed).
    try {
      await this.store.refreshJournalIfChanged()
      const facts = this.store.repositoryFacts()
      if (
        facts.repositoryWakeSeq !== undefined &&
        facts.repositoryWakeSeq > (this.tickRepositoryWakeSeq ?? -1)
      ) {
        this.tickRepositoryWakeSeq = facts.repositoryWakeSeq
        this.tickPaused = facts.settings.paused
        if (!this.intakeExplicitlyForced) this.tickAcceptsNewWork = facts.settings.intake
        this.admissionBoundary =
          !this.tickOpts.observationOnly &&
          !this.claimsEvaluated &&
          this.claimsCanRun({ acceptNewWork: this.tickAcceptsNewWork }, this.tickPaused)
        this.deps.config = this.deps.getConfig?.() ?? this.deps.config
        this.repoWakeWorkPending = true
        this.tickDiscoveryExpansion = undefined
        for (const slug of [...this.continuationClassified])
          if (!this.runnerStarting(slug, this.tickLaunched))
            this.continuationClassified.delete(slug)
        await this.applyMidPassRepositoryWake(facts.repositoryWakeSeq)
        this.placeDone.delete('store-settlement')
        this.placeDone.delete('continuations')
        this.placeDone.delete('woken')
        this.placeDone.delete('due')
        wokeAny = true
      }
    } catch (error) {
      rethrowAuthorityLapse(error)
    }

    return wokeAny
  }

  /** Insert or reposition mid-pass woken work builds in `janitorPlan.wokenOrder`
   * (or `midPassWokenPending` if janitor has not planned yet):
   * - preserves the unvisited carried prefix (`carriedWoken`) ahead of fresh wakes;
   * - repositions an already-queued unvisited fresh wake when its priority changed
   *   (promotion or demotion), keeping its position when priority is unchanged so
   *   arrival order within equal-priority tiers is preserved;
   * - re-inserts a previously visited build into the unvisited fresh region (dropping
   *   spent carried status) in priority + arrival order. */
  private insertMidPassWoken(
    candidates: readonly {
      entry: { record: BuildRecord; digest: BuildDigest }
      wasVisited: boolean
    }[],
  ): void {
    const sorted = [...candidates].sort(
      (a, b) =>
        priorityRank(a.entry.digest.priority ?? 'normal') -
        priorityRank(b.entry.digest.priority ?? 'normal'),
    )
    if (this.janitorPlan === undefined) {
      for (const { entry } of sorted) this.midPassWokenPending.add(entry.record.slug)
      return
    }
    const plan = this.janitorPlan
    for (const { entry, wasVisited } of sorted) {
      const slug = entry.record.slug
      const previousEntry = this.janitorBySlug.get(slug)
      const previousRank =
        previousEntry === undefined
          ? undefined
          : priorityRank(previousEntry.digest.priority ?? 'normal')
      const rank = priorityRank(entry.digest.priority ?? 'normal')
      this.janitorBySlug.set(slug, entry)
      if (this.janitorEntries !== undefined) {
        const idx = this.janitorEntries.findIndex((e) => e.record.slug === slug)
        if (idx >= 0) this.janitorEntries[idx] = entry
        else this.janitorEntries.push(entry)
      }
      if (wasVisited) this.carriedWoken.delete(slug)
      const existingIdx = plan.wokenOrder.indexOf(slug)
      const isUnvisitedCarried = existingIdx >= 0 && !wasVisited && this.carriedWoken.has(slug)
      const needsInsert =
        existingIdx < 0 ||
        wasVisited ||
        (!isUnvisitedCarried && previousRank !== undefined && rank !== previousRank)
      if (needsInsert) {
        if (existingIdx >= 0) plan.wokenOrder.splice(existingIdx, 1)
        // Insert in priority order among remaining unvisited fresh woken builds,
        // strictly after any unvisited carried prefix and after earlier arrivals
        // of the same priority tier.
        let insertAt = plan.wokenOrder.length
        for (let i = 0; i < plan.wokenOrder.length; i++) {
          const other = plan.wokenOrder[i]!
          if (
            this.janitorStarted.has(other) ||
            this.janitorFinished.has(other) ||
            this.carriedWoken.has(other)
          )
            continue
          const otherRank = priorityRank(this.janitorBySlug.get(other)?.digest.priority ?? 'normal')
          if (rank < otherRank) {
            insertAt = i
            break
          }
        }
        plan.wokenOrder.splice(insertAt, 0, slug)
      }
      const dueIdx = plan.dueOrder.indexOf(slug)
      if (dueIdx >= 0) plan.dueOrder.splice(dueIdx, 1)
      if (!plan.order.includes(slug)) plan.order.push(slug)
    }
  }

  /** When a mid-pass repository wake arrives after `janitorPlan` already ran,
   * schedule a full-pass work-index sweep in place so Place 6 drains it and
   * `dispatcher.pass-state` commits the advanced `repositoryWakeSeq`. */
  private async applyMidPassRepositoryWake(repositoryWakeSeq: number): Promise<void> {
    if (this.janitorPlan === undefined) return
    const plan = this.janitorPlan
    plan.nextRepositoryWakeSeq = repositoryWakeSeq
    plan.full = true
    plan.sweep = {}
    const allWork = await this.store.listWorkBuilds(this.deps.repo)
    const slugs = allWork.map(({ slug }) => slug).sort((a, b) => (a < b ? -1 : a > b ? 1 : 0))
    const missing = slugs.filter((slug) => !this.janitorBySlug.has(slug))
    if (missing.length > 0) {
      const loaded = await this.namedEntries(missing)
      for (const entry of loaded) {
        if (isWorkDigest(entry.digest) || entry.digest.integrationAuditPending === true) {
          this.janitorBySlug.set(entry.record.slug, entry)
          this.janitorEntries?.push(entry)
        }
      }
    }
    plan.expansion = slugs.filter((slug) => this.janitorBySlug.has(slug))
    const sweepOnly = new Set(plan.sweepOnly)
    for (const slug of plan.expansion) {
      if (!plan.wokenOrder.includes(slug) && !plan.dueOrder.includes(slug)) {
        plan.dueOrder.push(slug)
        sweepOnly.add(slug)
      }
      if (!plan.order.includes(slug)) plan.order.push(slug)
    }
    plan.sweepOnly = sweepOnly
  }

  /** Place 1 (`store-settlement`): store-only settlement of ended executions
   * (zero provider or forge calls): release-only cut-launch leases, open
   * sessions left by already-ended executions (`settlePublication: false`), and
   * `pipeline.settled` / `sampledMeasurement` on awaiting-PR leaves. */
  private async runStoreSettlementPlace(report: TickReport, launched: Set<string>): Promise<void> {
    let preemptedOrStopped = false
    // 1. Carried release-only cut-launch leases (`step: 'launch'` with exact `instance`).
    for (const [slug, entry] of [...this.carriedStoreSettlement]) {
      if (entry.visited) continue
      if (!this.placeGate()) {
        preemptedOrStopped = true
        break
      }
      this.pass.start()
      entry.visited = true
      const found = await this.buildEntry(slug)
      if (found === undefined || found.digest.terminal !== undefined) {
        this.carriedStoreSettlement.delete(slug)
        this.pass.finish()
        continue
      }
      if (entry.instance !== undefined && found.record.lease?.holder === entry.instance) {
        const outcome = await this.settleCutHolder(slug, entry.instance, 'launch')
        if (outcome === 'released') {
          this.carriedStoreSettlement.delete(slug)
          this.tickStoreSettlementCarries.delete(slug)
          // Queue the released build for Place 2 (`continuations`).
          if (!this.carriedOutstanding.has(slug))
            this.carriedOutstanding.set(slug, { step: 'launch', visited: false })
          this.placeDone.delete('continuations')
        }
      } else {
        this.carriedStoreSettlement.delete(slug)
        if (!this.carriedOutstanding.has(slug))
          this.carriedOutstanding.set(slug, { step: 'launch', visited: false })
        this.placeDone.delete('continuations')
      }
      if (!this.budgetSpent(this.tickOpts)) this.pass.finish()
      await this.pollMidPassWakes()
    }
    if (preemptedOrStopped) return

    // 2. Store-only settlement of ended executions (open sessions & awaiting-PR settlement).
    const candidates = (await this.discoveryEntries()).filter(
      ({ record, digest }) =>
        !digest.executionOpen &&
        !this.hasLiveExecutionLease(record) &&
        !this.storeSettledChecked.has(record.slug) &&
        !launched.has(record.slug),
    )
    // Seed unreached continuation candidates before awaiting per-build reads so
    // an overrun or abandoned Place 1 read still carries unreached continuations
    // into Place 2 next pass (Place 2 deletes each slug once classified).
    if (!this.tickPaused)
      for (const { record } of candidates)
        if (
          !this.continuationClassified.has(record.slug) &&
          !this.carriedOutstanding.has(record.slug) &&
          !this.tickPrioritized.has(record.slug)
        )
          this.continuationUnreached.set(record.slug, record)
    for (const entry of candidates) {
      if (!this.placeGate()) {
        preemptedOrStopped = true
        break
      }
      const { record } = entry
      this.storeSettledChecked.add(record.slug)
      if (await this.versionDeferred(entry)) continue
      const facts = await this.store.buildFacts(record.slug)
      const { state } = facts
      if (facts.open !== null || mixedVersionDeferred(state)) continue
      if (state.status === 'done' || state.status === 'aborted') continue
      const hasOpenSessions = state.sessions.open.length > 0
      const maySettlePipeline = state.kind !== 'node'
      if (!hasOpenSessions && !maySettlePipeline) continue
      const decision = decideNextFromFacts(state, facts.log, this.deps.config)
      const needsPipelineSettlement =
        maySettlePipeline &&
        decision.kind === 'wait' &&
        decision.reason === 'awaiting-pr' &&
        (sampledMeasurement(state) !== undefined || settlementDue(state))
      if (!hasOpenSessions && !needsPipelineSettlement) continue

      this.pass.start()
      let settledSomething = false
      try {
        if (hasOpenSessions) {
          const wrote = await this.settleEndedExecutionSessions(record.slug, facts, decision, {
            settlePublication: false,
          })
          if (wrote) {
            settledSomething = true
            this.tickSettled.add(record.slug)
            this.continuationClassified.delete(record.slug)
            this.placeDone.delete('continuations')
          }
        }
        if (needsPipelineSettlement) {
          const current = settledSomething
            ? (await this.store.buildFacts(record.slug)).state
            : state
          this.parkedSettled.add(record.slug)
          if (sampledMeasurement(current) !== undefined)
            await this.recordSampledMeasurement(record.slug, current)
          else if (settlementDue(current))
            await this.store.appendIfCurrent(record.slug, current.lastSeq, {
              actor: DISPATCHER,
              type: 'pipeline.settled',
              payload: { cycle: settlementKey(current) },
            })
        }
      } catch (error) {
        await this.containBuildFailure(record.slug, report, error, 'store settlement')
      }
      if (!this.budgetSpent(this.tickOpts)) this.pass.finish()
      await this.pollMidPassWakes()
    }
    if (!preemptedOrStopped) this.placeDone.add('store-settlement')
  }

  /** Place 2 (`continuations`): running builds holding a slot that owe their
   * next phase or relaunch, including after a non-observable expired lease.
   * May use all time before `floorAt`. */
  private async runContinuationsPlace(report: TickReport, launched: Set<string>): Promise<void> {
    let stopped = false
    // 1. Carried continuations / provisions / cut-launch fences first.
    for (const slug of [...this.carriedOutstanding.keys()]) {
      if (this.runnerStarting(slug, launched)) {
        this.retireCarried(slug)
        continue
      }
      if (!this.placeGate()) {
        stopped = true
        break
      }
      const entry = this.carriedOutstanding.get(slug)!
      if (entry.visited) continue
      const found = await this.buildEntry(slug)
      if (found === undefined || found.digest.terminal !== undefined) {
        this.retireCarried(slug)
        continue
      }
      this.pass.start()
      entry.visited = true
      this.tickPrioritized.add(slug)
      const outcome = await this.serviceCarriedStart(
        found.record,
        entry,
        report,
        launched,
        this.tickPaused,
      )
      const interrupted = this.budgetSpent(this.tickOpts)
      if (outcome !== 'waiting' && !interrupted && !this.tickDeferrals.has(slug)) {
        this.retireCarried(slug)
        this.pass.finish()
      }
      await this.pollMidPassWakes()
      if (this.hasHigherPreFloorWork('continuations')) {
        stopped = true
        break
      }
    }
    if (stopped) return

    // 2. Due continuations from discovery entries (including expired non-observable leases).
    const done = await this.serviceContinuations(report, launched, this.tickPaused)
    if (done && !this.hasHigherPreFloorWork('continuations')) this.placeDone.add('continuations')
  }

  /** Place 3 (`settlement`): provider and forge settlement and cleanup, and
   * liveness of open executions, in a unified pending-first queue until half
   * the time left before `floorAt`, plus daily webhook ping when due. */
  private async runSettlementPlace(
    report: TickReport,
    placeOpts: TickOpts,
    doneIds: Set<string> = new Set(),
  ): Promise<void> {
    this.settlementRan = true
    const activeBuilds = this.deps.activeExecutions?.() ?? new Set<string>()
    const activeHarvest = this.deps.activeHarvestExecutions?.() ?? new Set<string>()
    const facts = this.store.repositoryFacts()
    type Item =
      | { kind: 'execution'; id: string }
      | { kind: 'harvest'; id: string; execution: OpenHarvestExecution }
      | {
          kind: 'sandbox'
          id: string
          environment: (typeof facts.sandboxes)[number]
        }
      | { kind: 'handback'; id: string }
    const rawItems: Item[] = []
    const executions = await this.store.listWorkBuilds(this.deps.repo, { execution: true })
    for (const { slug } of executions) {
      if (activeBuilds.has(slug) || this.tickPrioritized.has(slug)) continue
      rawItems.push({ kind: 'execution', id: slug })
    }
    for (const execution of facts.openHarvest) {
      if (activeHarvest.has(execution.execution)) continue
      rawItems.push({ kind: 'harvest', id: JSON.stringify(execution.execution), execution })
    }
    const config = this.deps.config
    const sandboxCap =
      config.orchestrator !== undefined &&
      orchestratorEnabled(config, this.deps.orchestratorHost ?? 'local')
        ? this.deps.workspaces.orchestratorSandbox
        : undefined
    const idleMs = (config.orchestrator?.sandbox.idleMinutes ?? 0) * 60_000
    if (sandboxCap !== undefined) {
      for (const environment of facts.sandboxes) {
        if (environment.state !== 'live') continue
        const lastEvidence = Date.parse(environment.lastEvidenceTs)
        if (Number.isFinite(lastEvidence) && this.deps.clock().getTime() - lastEvidence < idleMs)
          continue
        rawItems.push({
          kind: 'sandbox',
          id: `${environment.operator}\u0000${environment.environmentId}`,
          environment,
        })
      }
    }
    for (const identity of Object.keys(facts.handbacks))
      if (identity.startsWith('build:')) rawItems.push({ kind: 'handback', id: identity })

    const itemKey = (item: { kind: string; id: string }) => `${item.kind}\u0000${item.id}`
    const pendingKeys = this.carriedSettlement.map(itemKey)
    const ordered = pendingFirst<Item>(
      rawItems.filter((item) => !doneIds.has(itemKey(item))),
      itemKey,
      pendingKeys,
    )
    let reached = 0
    let stopped = false
    let preempted = false
    for (const item of ordered) {
      const key = itemKey(item)
      if (item.kind === 'handback') {
        const slug = item.id.slice('build:'.length)
        const entry = (await this.store.buildEntries([slug]))[0]
        if (entry !== undefined && entry.digest.terminal !== 'done') {
          doneIds.add(key)
          reached++
          continue
        }
      }
      if (!this.placeGate(placeOpts)) {
        stopped = true
        break
      }
      this.pass.start()
      doneIds.add(key)
      reached++
      let deferred = false
      if (item.kind === 'execution') {
        deferred = await this.settleOneForeignExecution(item.id, report)
      } else if (item.kind === 'harvest') {
        await this.settleOneHarvestExecution(item.execution)
      } else if (item.kind === 'sandbox') {
        await this.settleOneOrchestratorSandbox(item.environment, idleMs, report)
      } else {
        await this.settleBuildHandback(item.id.slice('build:'.length))
      }
      if (!deferred && !this.budgetSpent(this.tickOpts)) this.pass.finish()
      await this.pollMidPassWakes()
      if (this.hasHigherPreFloorWork('settlement')) {
        preempted = true
        break
      }
    }

    const remaining: SettlementPending[] = ordered
      .slice(reached)
      .map(({ kind, id }) => ({ kind, id }))
    const carryList = [
      ...this.tickSettlementDeferred.values(),
      ...remaining.filter((item) => !this.tickSettlementDeferred.has(itemKey(item))),
    ].slice(0, MAX_PASS_STATE_PENDING)
    this.settlementPendingOut = carryList.length > 0 ? carryList : undefined

    if (!stopped && !preempted) {
      if (this.placeGate(placeOpts)) await this.pingWebhookIfDue(report, placeOpts)
      this.placeDone.add('settlement')
    }
  }

  /** Place 4 (`waits`): pending wait requests (`waitPending`) and open ticket
   * waits (`ticketWait`) on the `ticketScanIntervalSeconds` cadence,
   * independent of `acceptNewWork`. Starts its first item while `< floorAt`,
   * then runs until half the time left before `floorAt`. */
  private async runWaitsPlace(
    report: TickReport,
    doneRequests: Set<string>,
    openState: { done: boolean },
  ): Promise<void> {
    if (!this.waitsRan) this.nextWaitsCheckedAt = this.passStateBase.waitsCheckedAt
    this.waitsRan = true
    const waiting = await this.store.listWorkBuilds(this.deps.repo, { ticketWait: true })
    if (waiting.length === 0) {
      this.nextWaitsCheckedAt = undefined
      this.waitsPendingOut = undefined
      this.placeDone.add('waits')
      return
    }
    const intervalMs = this.deps.config.ticketScanIntervalSeconds * 1000
    const prevChecked = this.passStateBase.waitsCheckedAt
    const nowMs = this.deps.clock().getTime()
    const cadenceDue =
      !openState.done &&
      (this.carriedWaits.length > 0 ||
        intervalMs <= 0 ||
        prevChecked === undefined ||
        Number.isNaN(Date.parse(prevChecked)) ||
        nowMs - Date.parse(prevChecked) >= intervalMs)

    // Between open-wait cadence scans, unchanged parked waiters need no
    // per-build reads: only waiters that could carry an unserviced
    // `wait.requested` (woken past the committed watermark, carried, pending,
    // or when wake reads are unavailable) are hydrated.
    const watermark = this.passStateBase.watermark
    const wake = this.tickWake
    const fullHydrate =
      cadenceDue || watermark === undefined || wake === undefined || wake === 'unavailable'
    let toHydrate = waiting
    if (!fullHydrate) {
      const watermarkBig = BigInt(watermark)
      const active = new Set<string>([
        ...this.carriedWaits,
        ...this.passStateBase.pending,
        ...this.discoveryOutstanding,
        ...this.midPassWokenPending,
        ...wake.builds,
      ])
      toHydrate = waiting.filter(
        (item) =>
          !doneRequests.has(item.slug) &&
          (active.has(item.slug) || BigInt(item.wakePosition) > watermarkBig),
      )
    }
    if (toHydrate.length === 0) {
      if (!cadenceDue) openState.done = true
      this.waitsPendingOut = undefined
      this.placeDone.add('waits')
      return
    }

    const priorityWaits = [
      ...this.carriedWaits,
      ...(wake !== undefined && wake !== 'unavailable' ? wake.builds : []),
      ...this.midPassWokenPending,
    ]
    const orderedHydrate = pendingFirst(toHydrate, ({ slug }) => slug, priorityWaits)
    const WAITS_HYDRATE_BATCH = 16
    const checked = {
      nodes: new Map<string, DependencyNode>(),
      queried: new Set<string>(),
    }
    let stopped = false
    let preempted = false
    let dependencyCheckFailed = false
    let servicedWaitRequest = false
    let anyOpenWait = false
    let anyWaitChecked = false
    const unreached: string[] = []
    let cursor = 0

    // Hydrate and service waits in bounded chunks so slow per-build reads
    // never consume the whole pre-floor window before releasing or servicing
    // the first items (preserving AC 1 first-item progress and AC 5
    // pending-first progress across passes).
    const softCutAt = this.placeSoftCutAt ?? Number.POSITIVE_INFINITY
    while (cursor < orderedHydrate.length) {
      if (!this.placeGate() || (anyWaitChecked && this.deps.clock().getTime() >= softCutAt)) {
        stopped = true
        for (let j = cursor; j < orderedHydrate.length; j++) unreached.push(orderedHydrate[j]!.slug)
        break
      }
      const entries: { record: BuildRecord; digest: BuildDigest }[] = []
      const batchEnd = Math.min(cursor + WAITS_HYDRATE_BATCH, orderedHydrate.length)
      const chunkStart = this.deps.clock().getTime()
      const hydrateDeadline = Number.isFinite(softCutAt)
        ? chunkStart + Math.floor(Math.max(0, softCutAt - chunkStart) / 2)
        : Number.POSITIVE_INFINITY
      while (cursor < batchEnd) {
        if (entries.length > 0) {
          const now = this.deps.clock().getTime()
          if (!this.placeGate() || now >= softCutAt || now >= hydrateDeadline) break
        } else if (!this.placeGate()) {
          stopped = true
          break
        }
        const { slug } = orderedHydrate[cursor++]!
        const record = await this.store.getBuild(slug)
        if (record === null) continue
        const digest = { slug, ...(await readPersistedBuildDigest(this.store, slug)).value }
        if (digest.terminal !== undefined || digest.kind === 'node') continue
        if (await this.versionDeferred({ record, digest })) continue
        entries.push({ record, digest })
      }
      if (stopped) {
        for (let j = cursor; j < orderedHydrate.length; j++) unreached.push(orderedHydrate[j]!.slug)
        break
      }

      const waitRequests = entries.filter(
        ({ record, digest }) => digest.waitPending === true && !doneRequests.has(record.slug),
      )
      const openWaits = entries.filter(({ digest }) => digest.ticketWait !== undefined)

      for (let i = 0; i < waitRequests.length; i++) {
        const { record } = waitRequests[i]!
        if (!this.placeGate()) {
          stopped = true
          for (let j = i; j < waitRequests.length; j++) unreached.push(waitRequests[j]!.record.slug)
          break
        }
        this.pass.start()
        doneRequests.add(record.slug)
        servicedWaitRequest = true
        await this.serviceWaitRequests(record, report)
        const fresh = (await this.store.buildEntries([record.slug]))[0]
        if (fresh?.digest.waitPending) this.discoveryOutstanding.add(record.slug)
        if (!this.budgetSpent(this.tickOpts)) this.pass.finish()
        await this.pollMidPassWakes()
        if (this.hasHigherPreFloorWork('waits')) {
          preempted = true
          for (let j = i + 1; j < waitRequests.length; j++)
            unreached.push(waitRequests[j]!.record.slug)
          break
        }
      }

      if (cadenceDue && openWaits.length > 0) {
        anyOpenWait = true
        if (!stopped && !preempted && !openState.done) {
          const result = await this.releaseTicketWaitsBounded(openWaits, report, checked)
          anyWaitChecked = true
          if (!result.allChecked) {
            if (result.stopped) stopped = true
            if (result.preempted) preempted = true
            if (!result.stopped && !result.preempted) dependencyCheckFailed = true
            unreached.push(...result.unreached)
          }
        } else if (!openState.done) {
          for (const { record } of openWaits) unreached.push(record.slug)
        }
      }

      if (stopped || preempted) {
        for (let j = cursor; j < orderedHydrate.length; j++) unreached.push(orderedHydrate[j]!.slug)
        break
      }
      if (dependencyCheckFailed) break
    }

    if (!cadenceDue) {
      openState.done = true
    } else if (!stopped && !preempted && !dependencyCheckFailed && !openState.done) {
      openState.done = true
      if (!anyOpenWait) {
        if (!servicedWaitRequest) this.nextWaitsCheckedAt = undefined
      } else {
        this.nextWaitsCheckedAt = new Date(this.deps.clock().getTime()).toISOString()
      }
    }

    const deduped = [...new Set(unreached)].slice(0, MAX_PASS_STATE_PENDING)
    this.waitsPendingOut = deduped.length > 0 ? deduped : undefined
    if (!stopped && !preempted) this.placeDone.add('waits')
  }

  /** Place 5 (`woken`): repository-scoped wake work (`webhookPassHealth`) and
   * woken builds + fanned-out `nodeTargets` ordered by build priority, until
   * half the time left before `floorAt`. */
  private async runWokenPlace(report: TickReport, launched: Set<string>): Promise<void> {
    if (!this.webhookHealthChecked || this.repoWakeWorkPending) {
      this.webhookHealthChecked = true
      this.repoWakeWorkPending = false
      await this.webhookPassHealth(report)
    }
    const plan = await this.ensureJanitorPlanned(report)
    let stopped = false
    let preempted = false
    let index = 0
    while (index < plan.wokenOrder.length) {
      const slug = plan.wokenOrder[index++]!
      if (this.janitorStarted.has(slug) || this.janitorFinished.has(slug)) continue
      const entry = this.janitorBySlug.get(slug)
      if (entry === undefined) {
        this.janitorFinished.add(slug)
        continue
      }
      if (!this.placeGate()) {
        stopped = true
        break
      }
      this.pass.start()
      this.carriedWoken.delete(slug)
      const outcome = await this.runOneJanitorVisit(entry, report, launched, true)
      if (outcome === 'finished' && !this.budgetSpent(this.tickOpts)) this.pass.finish()
      if (await this.pollMidPassWakes()) index = 0
      if (this.hasHigherPreFloorWork('woken')) {
        preempted = true
        break
      }
    }
    if (this.janitorEntries !== undefined) this.releaseIdentities(this.janitorEntries)
    await this.flushIdentities(true)
    if (!stopped && !preempted) this.placeDone.add('woken')
  }

  /** Place 6 (`due`): due builds, forge safety polls, pending/full-pass/backstop
   * sweep expansion, and unfinished retries last, until half the time left
   * before `floorAt`. */
  private async runDuePlace(report: TickReport, launched: Set<string>): Promise<void> {
    if (!this.webhookHealthChecked) {
      this.webhookHealthChecked = true
      await this.webhookPassHealth(report)
    }
    const plan = await this.ensureJanitorPlanned(report)
    let stopped = false
    let preempted = false
    let index = 0
    while (index < plan.dueOrder.length) {
      const slug = plan.dueOrder[index++]!
      if (this.janitorStarted.has(slug) || this.janitorFinished.has(slug)) continue
      const entry = this.janitorBySlug.get(slug)
      if (entry === undefined) {
        this.janitorFinished.add(slug)
        continue
      }
      if (!this.placeGate()) {
        stopped = true
        break
      }
      this.pass.start()
      const outcome = await this.runOneJanitorVisit(entry, report, launched, true)
      if (outcome === 'finished' && !this.budgetSpent(this.tickOpts)) this.pass.finish()
      if (await this.pollMidPassWakes()) index = 0
      if (this.hasHigherPreFloorWork('due')) {
        preempted = true
        break
      }
    }
    if (this.janitorEntries !== undefined) this.releaseIdentities(this.janitorEntries)
    await this.flushIdentities(true)
    if (!stopped && !preempted) this.placeDone.add('due')
  }

  /** Place 7 (`early-starts`): carried urgent/manual start-answering
   * preparations, then pending `EARLY_START_TIERS` start requests, until
   * `intakeAt`. */
  private async runEarlyStartsPlace(
    report: TickReport,
    launched: Set<string>,
    autoMergeUser: string | undefined,
    placeOpts: TickOpts,
  ): Promise<void> {
    const answering = this.startAnsweringPreparations()
    const early = answering.filter(({ early }) => early).map(({ attempt }) => attempt)
    if (early.length > 0)
      await this.resumeCarriedPreparations(early, report, launched, this.tickPaused, () =>
        this.passItem(placeOpts),
      )
    if (this.outOfBudget(this.tickOpts) || this.hardStopReached()) return
    await this.honorStartRequests(
      report,
      launched,
      autoMergeUser,
      this.tickPaused,
      placeOpts,
      EARLY_START_TIERS,
    )
  }

  /** Place 8 (`floor-continuations`): continuations not yet served before the
   * floor (including those revealed by settlement, waits, or mid-pass signals),
   * until `intakeAt`. */
  private async runFloorContinuationsPlace(
    report: TickReport,
    launched: Set<string>,
  ): Promise<void> {
    await this.pollMidPassWakes()
    // First finish any carried continuations not yet served before the floor.
    for (const slug of [...this.carriedOutstanding.keys()]) {
      if (this.runnerStarting(slug, launched)) {
        this.retireCarried(slug)
        continue
      }
      if (!this.placeGate()) return
      const entry = this.carriedOutstanding.get(slug)!
      if (entry.visited) continue
      const found = await this.buildEntry(slug)
      if (found === undefined || found.digest.terminal !== undefined) {
        this.retireCarried(slug)
        continue
      }
      this.pass.start()
      entry.visited = true
      this.tickPrioritized.add(slug)
      const outcome = await this.serviceCarriedStart(
        found.record,
        entry,
        report,
        launched,
        this.tickPaused,
      )
      const interrupted = this.budgetSpent(this.tickOpts)
      if (outcome !== 'waiting' && !interrupted && !this.tickDeferrals.has(slug)) {
        this.retireCarried(slug)
        this.pass.finish()
      }
      await this.pollMidPassWakes()
    }
    await this.serviceContinuations(report, launched, this.tickPaused)
  }

  /** Place 9 (`admission`): carried late start preparations, carried parked
   * admissions, other carried ticket preparations, due ticket preparation
   * recovery, node admission, waiting/parked leaves (priority-ordered), and
   * `LATE_START_TIERS` when `acceptNewWork === false`, until `intakeAt`. */
  private async runAdmissionPlace(
    report: TickReport,
    launched: Set<string>,
    autoMergeUser: string | undefined,
    placeOpts: TickOpts,
  ): Promise<void> {
    const gate = () => this.passItem(placeOpts)
    // 1. Carried late start-answering preparations.
    const late = this.startAnsweringPreparations()
      .filter(({ early }) => !early)
      .map(({ attempt }) => attempt)
    if (late.length > 0)
      await this.resumeCarriedPreparations(late, report, launched, this.tickPaused, gate)
    if (this.outOfBudget(this.tickOpts) || this.hardStopReached()) return
    // 2. Carried parked admissions (rebuilt from occupancy witness without re-deferring).
    if (this.carriedParked.size > 0)
      await this.serviceCarriedAdmissions(report, launched, this.tickPaused, placeOpts)
    if (this.outOfBudget(this.tickOpts) || this.hardStopReached()) return
    // 3. Other carried ticket preparations.
    await this.resumeCarriedPreparations(
      [...this.carriedPreparationsOutstanding.keys()],
      report,
      launched,
      this.tickPaused,
      gate,
    )
    if (this.outOfBudget(this.tickOpts) || this.hardStopReached()) return
    // 4. Due ticket preparation recovery.
    await this.recoverTicketPreparations(report, launched, this.tickPaused, placeOpts)
    if (this.outOfBudget(this.tickOpts) || this.hardStopReached()) return
    // 5. Node admission (optimization advancement, stranded workspace release,
    // legacy runner adoption, waiting verification nodes, proposers).
    await this.admitWaitingNodes(report, launched, placeOpts)
    if (this.outOfBudget(this.tickOpts) || this.hardStopReached()) return
    // 6. Non-continuation waiting/parked leaves (priority-ordered, deferring
    // below-urgent waiters to intake when higher claims can exist).
    await this.admitWaitingLeaves(report, launched, placeOpts)
    if (this.outOfBudget(this.tickOpts) || this.hardStopReached()) return
    // 7. Late start tiers when intake is off.
    if (!this.tickAcceptsNewWork) {
      const lateTiers = LATE_START_TIERS.filter((tier) => !this.lateStartTiersHonored.has(tier))
      if (lateTiers.length > 0)
        await this.honorStartRequests(
          report,
          launched,
          autoMergeUser,
          this.tickPaused,
          placeOpts,
          lateTiers,
        )
    }
  }

  /** Place 10 (`intake`): ordinary ready-ticket scan and priority-ordered
   * claims interleaved with `LATE_START_TIERS` until `intakeCut`, followed by
   * `admitDeferredParked` (including urgent waiting leaves skipped if a
   * pre-floor overrun crossed `intakeAt`), unreached `LATE_START_TIERS`,
   * fire-and-forget `triggerHarvest`, and `captureAgentContext`. */
  private async runIntakePlace(
    report: TickReport,
    launched: Set<string>,
    autoMergeUser: string | undefined,
    autoMergeSeedFact: AutoMergeDefaultFact | undefined,
    placeOpts: TickOpts,
  ): Promise<void> {
    if (this.tickAcceptsNewWork)
      await this.dispatch(
        report,
        launched,
        autoMergeUser,
        this.tickPaused,
        placeOpts,
        autoMergeSeedFact,
      )
    await this.admitDeferredParked(report, launched, this.tickPaused, placeOpts)
    const lateTiers = LATE_START_TIERS.filter((tier) => !this.lateStartTiersHonored.has(tier))
    if (!this.outOfBudget(placeOpts) && lateTiers.length > 0)
      await this.honorStartRequests(
        report,
        launched,
        autoMergeUser,
        this.tickPaused,
        placeOpts,
        lateTiers,
      )
    if (!this.budgetSpent(this.tickOpts)) {
      await this.triggerHarvest()
    }
    await this.captureAgentContext(report, this.tickOpts)
  }

  /** Non-continuation waiting/parked leaves and stale-workspace/command sweeps
   * in Place 9 (`admission`), ordered by build priority then slug. */
  private async admitWaitingLeaves(
    report: TickReport,
    launched: Set<string>,
    opts: TickOpts,
  ): Promise<void> {
    const now = this.deps.clock().getTime()
    const due = await this.leaseDueSlugs(now)
    const startup = this.tickOpts.resumeCurrent === true
    const entries = await this.discoveryEntries(startup, due)
    const sortedCandidates = entries
      .filter(
        ({ record }) =>
          !this.runnerStarting(record.slug, launched) &&
          !this.tickPrioritized.has(record.slug) &&
          !this.tickSwept.has(record.slug) &&
          (startup || record.lease === undefined || due.has(record.slug)),
      )
      .sort(
        (a, b) =>
          priorityRank(a.digest.priority ?? 'normal') -
            priorityRank(b.digest.priority ?? 'normal') ||
          (a.record.slug < b.record.slug ? -1 : a.record.slug > b.record.slug ? 1 : 0),
      )
    const candidates = pendingFirst(
      sortedCandidates,
      ({ record }) => record.slug,
      this.passStateBase.pending,
    )
    let reachedAll = true
    for (let i = 0; i < candidates.length; i++) {
      const entry = candidates[i]!
      const { record } = entry
      if (!this.placeGate(opts)) {
        reachedAll = false
        for (let j = i; j < candidates.length; j++)
          this.discoveryUnreached.add(candidates[j]!.record.slug)
        break
      }
      this.pass.start()
      this.tickSwept.add(record.slug)
      this.discoveryUnreached.delete(record.slug)
      if (!(await this.versionDeferred(entry))) {
        const facts = await this.store.buildFacts(record.slug)
        const { state } = facts
        if (
          state.kind !== 'node' &&
          state.status === 'queued' &&
          record.ticket !== undefined &&
          state.discardRequest === undefined &&
          !dispatcherAcknowledgesAbort(state) &&
          !heldByRepositoryPause(state, this.tickPaused)
        ) {
          const outcome = await this.attemptDispatchCompletion(record, launched, report)
          if (outcome === 'completed') report.recovered += 1
          if (outcome === 'failed') {
            launched.add(record.slug)
            this.discoveryOutstanding.add(record.slug)
          }
        } else if (
          startup &&
          this.deps.workspaces.recovery === undefined &&
          this.hasLiveExecutionLease(record)
        ) {
          // Local startup resume for a build whose lease has not expired yet.
          if (
            state.status !== 'done' &&
            state.status !== 'aborted' &&
            !(state.status === 'queued' && state.discardRequest !== undefined) &&
            !dispatcherAcknowledgesAbort(state) &&
            !heldByRepositoryPause(state, this.tickPaused)
          ) {
            const decision = await this.decideBuild(record.slug, state, facts.log, report)
            if (decision !== undefined && decision.kind !== 'wait') {
              const result = await this.launch(record.slug, launched, report)
              if (result === 'scheduled') report.resumed += 1
            }
          }
        } else if (record.lease === undefined || due.has(record.slug)) {
          const observableOpen =
            facts.open !== null &&
            facts.open.commandId !== undefined &&
            this.executionOwner(facts.open.provider)?.buildExecution?.observe !== undefined
          if (!observableOpen)
            await this.sweepContained(record, report, launched, this.tickPaused, now, { facts })
        }
      }
      if (!this.budgetSpent(this.tickOpts)) this.pass.finish()
      await this.pollMidPassWakes()
    }
    if (reachedAll) this.waitingLeavesReached = true
  }

  /**
   * The janitor's wake reads (#1493, RFC 0008 §5.2–§5.5), made once a pass
   * after `refresh()` and before any place lists the fleet: the wake head
   * (one keyed read), the wake feed only when the head moved past the
   * watermark, and the work builds due by now (indexed). Every slug they name
   * is marked changed in the view and re-read at once, so every place of this
   * pass classifies it from a record and digest read after the feed position.
   */
  private async readWakes(): Promise<void> {
    const { repo } = this.deps
    const previous = this.passStateBase
    const repositoryWakeSeq = this.store.repositoryFacts().repositoryWakeSeq
    this.tickRepositoryWakeSeq = repositoryWakeSeq
    const now = this.deps.clock()
    this.tickNow = now
    try {
      const head = await this.store.getRepoWakeHead(repo)
      const watermark = previous.watermark
      let builds: string[] = []
      let position = head
      if (watermark !== undefined && BigInt(head) > BigInt(watermark)) {
        const feed = await this.store.listBuildsChangedSince(repo, watermark, { wake: true })
        builds = feed.builds.map(({ slug }) => slug)
        position = feed.position
      }
      const changed = new Set(builds)
      const due = await this.store.listWorkBuilds(repo, { dueBy: now.toISOString() })
      this.tickDue = due.map(({ slug }) => slug)
      this.tickLeaseDue = new Set(
        due
          .filter(({ due: d }) => d?.lease !== undefined && Date.parse(d.lease) <= now.getTime())
          .map(({ slug }) => slug),
      )
      this.tickLeaseDueAt = now.getTime()
      for (const slug of this.tickDue) changed.add(slug)
      this.store.noteChanged(changed)
      if (changed.size > 0) await this.store.buildEntries(changed)
      this.tickWake = { head, builds, position }
    } catch (error) {
      rethrowAuthorityLapse(error)
      this.tickWake = 'unavailable'
      this.tickDue = []
      this.wakeDiagnostic = `janitor wake reads unavailable; visiting every work build — ${errorText(error)}`
    }
  }

  /** Record per-place carried counts for places whose unreached items are
   * known at pass end (store-settlement, settlement, waits, woken, due,
   * early-starts, intake). Once per pass. */
  private finalizePlaceCarries(): void {
    if (this.passPlan === undefined || this.placeCarriesFinalized) return
    this.placeCarriesFinalized = true
    const storeSettleCarried = this.nextStoreSettlementList().length
    if (storeSettleCarried > 0) this.pass.carryOn('store-settlement', storeSettleCarried)
    if (this.settlementRan && (this.settlementPendingOut?.length ?? 0) > 0)
      this.pass.carryOn('settlement', this.settlementPendingOut!.length)
    if (this.waitsRan && (this.waitsPendingOut?.length ?? 0) > 0)
      this.pass.carryOn('waits', this.waitsPendingOut!.length)
    if (this.janitorPlan !== undefined) {
      const wokenCarried = this.janitorPlan.wokenOrder.filter(
        (slug) => !this.janitorFinished.has(slug),
      ).length
      if (wokenCarried > 0) this.pass.carryOn('woken', wokenCarried)
      const dueCarried = this.janitorPlan.dueOrder.filter(
        (slug) => !this.janitorFinished.has(slug),
      ).length
      if (dueCarried > 0) this.pass.carryOn('due', dueCarried)
    }
    const startCarry = this.nextStartCarry() ?? []
    if (startCarry.length > 0) {
      const pending = Object.values(this.store.repositoryFacts().ticketStarts.pending)
      let earlyCarried = 0
      let lateCarried = 0
      for (const seq of startCarry) {
        const req = pending.find((p) => p.seq === seq)
        if (req !== undefined && EARLY_START_TIERS.includes(startTierOf(req))) earlyCarried++
        else lateCarried++
      }
      if (earlyCarried > 0) this.pass.carryOn('early-starts', earlyCarried)
      if (lateCarried > 0) this.pass.carryOn('intake', lateCarried)
    }
  }

  /** This bounded pass's place records, with a place still in flight closed
   * as stopped by the deadline. Never mutates the pass. */
  passSummary(): PassPlaceRecord[] {
    return this.pass.summary()
  }

  /** The current tick's report so far, with `passSummary` as its places: what
   * bounded teardown records for a pass the work deadline abandoned.
   * Undefined before a bounded tick starts. */
  passReport(): TickReport | undefined {
    if (this.inFlightReport === undefined || this.tickOpts.deadlineAt === undefined)
      return undefined
    const report = structuredClone(this.inFlightReport)
    if (!this.deferralsFinished) {
      for (const [slug, deferral] of this.tickDeferrals) {
        if (deferral.step !== 'provision' && !this.tickContinuationCarries.has(slug))
          report.recoveryDeferred += 1
        report.deferredDiagnostics.push(deferralLine(slug, deferral))
      }
      if (this.tickPreparationCarries.size > 0)
        report.preparationsCarried = this.tickPreparationCarries.size
      for (const { ticket, detail } of this.tickPreparationCarries.values())
        report.deferredDiagnostics.push(preparationCarryLine(ticket, detail))
      for (const [slug, level] of this.tickParkedCarries)
        report.deferredDiagnostics.push(parkedCarryLine(slug, level))
    }
    return { ...report, places: this.pass.summary() }
  }

  /** The current or latest pass's janitor visits per operation (#1481),
   * bounded and unbounded alike; undefined when no visit ran. Kept off the
   * tick report: it is wall-clock telemetry, never activity, and the dispatch
   * session attaches it to the published counters and the log. */
  janitorPassSummary(): JanitorPassRecord | undefined {
    return this.janitorPass.summary()
  }

  private inFlightReport: TickReport | undefined
  /** Whether this tick's report already counts its deferrals. */
  private deferralsFinished = false

  /** A bounded pass's targeted mixed-version check (#1409): `versionDeferred`
   * in a bounded pass; always false in an unbounded pass, whose listings
   * already excluded deferred builds. */
  private checkCompatibility(
    entry: { record: { slug: string }; digest?: BuildDigest },
    state?: Pick<BuildState, 'compatibility'>,
  ): Promise<boolean> {
    if (!this.boundedListings) return Promise.resolve(false)
    return this.versionDeferred(entry, state)
  }

  /** The targeted mixed-version check of a stage that reads no filtered
   * listing (#1510), in every pass: true when this runtime must make no
   * decision on the build, recording the deferral once per boundary. With
   * `state` already read it decides from that state; otherwise a digest
   * without decisive facts answers false with no read. At most one facts
   * read per build per pass, shared with `checkCompatibility`. */
  private versionDeferred(
    entry: { record: { slug: string }; digest?: BuildDigest },
    state?: Pick<BuildState, 'compatibility'>,
  ): Promise<boolean> {
    if (
      state !== undefined
        ? !mixedVersionDeferred(state)
        : (entry.digest?.compatibility?.decisiveFacts ?? 0) === 0
    )
      return Promise.resolve(false)
    const slug = entry.record.slug
    let verdict = this.compatibilityVerdicts.get(slug)
    if (verdict === undefined) {
      const store = this.store
      const readFacts = (slug: string) =>
        this.startPass ? store.servedBuildFacts(slug) : store.buildFacts(slug)
      verdict = deferMixedVersion(store, slug, undefined, readFacts)
      this.compatibilityVerdicts.set(slug, verdict)
    }
    return verdict
  }

  /** The named builds with the pass compatibility policy (#1512), without
   * listing the repository: a bounded pass keeps deferred builds (each call
   * site still runs `checkCompatibility`); an unbounded pass drops a build
   * `deferMixedVersion` defers. Costs what
   * `RepoViewStore.buildEntries` costs, plus a facts read per named build
   * with decisive facts in an unbounded pass. */
  private async namedEntries(
    slugs: Iterable<string>,
  ): Promise<{ record: BuildRecord; digest: BuildDigest }[]> {
    const entries = await this.store.buildEntries(slugs)
    if (this.boundedListings) return entries
    const store = this.store
    const readFacts = (slug: string) =>
      this.startPass ? store.servedBuildFacts(slug) : store.buildFacts(slug)
    const kept: { record: BuildRecord; digest: BuildDigest }[] = []
    for (const entry of entries) {
      if (
        (entry.digest.compatibility?.decisiveFacts ?? 0) > 0 &&
        (await deferMixedVersion(store, entry.record.slug, undefined, readFacts))
      )
        continue
      kept.push(entry)
    }
    return kept
  }

  /** A node's or a ticket's related builds (`listRelatedBuilds`, settled
   * included), as `namedEntries` serves them: one indexed query that reads no
   * event rows, then the named builds only. */
  private async relatedEntries(
    query: RelatedBuildQuery,
  ): Promise<{ record: BuildRecord; digest: BuildDigest }[]> {
    const related = await this.store.listRelatedBuilds(this.deps.repo, query)
    return this.namedEntries(related.map((build) => build.slug))
  }

  /** Builds whose ticket resolves to `target`, newest first, as
   * `targetBuilds` confirms them: one `listRelatedBuilds({ ticketId })` per
   * id the recorded migrations map to `target` (normally just `target`),
   * since the index keys a build by the id recorded at its creation. */
  private async targetEntries(
    target: string,
    source: string,
  ): Promise<{ record: BuildRecord; digest: BuildDigest }[]> {
    const ids = ticketIdsResolvingTo(this.store.repositoryFacts().ticketMigrations, target)
    const slugs = new Set<string>()
    for (const ticketId of ids)
      for (const build of await this.store.listRelatedBuilds(this.deps.repo, { ticketId }))
        slugs.add(build.slug)
    return this.targetBuilds(target, source, await this.namedEntries(slugs))
  }

  /** Scan-local ticket index. Keep all matching generations until blocker
   * selection applies source/migration identity and compatibility rules. */
  private claimRelatedEntries() {
    const queried = new Set<string>()
    const slugs = new Set<string>()
    const entries = new Map<string, { record: BuildRecord; digest: BuildDigest }>()
    return async (ids: Iterable<string>, refresh = false) => {
      const added = new Set<string>()
      for (const id of ids)
        for (const ticketId of ticketIdsResolvingTo(
          this.store.repositoryFacts().ticketMigrations,
          id,
        )) {
          if (queried.has(ticketId)) continue
          queried.add(ticketId)
          for (const build of await this.store.listRelatedBuilds(this.deps.repo, { ticketId }))
            if (!slugs.has(build.slug)) {
              slugs.add(build.slug)
              added.add(build.slug)
            }
        }
      if (refresh) entries.clear()
      for (const entry of await this.namedEntries(refresh ? slugs : added))
        entries.set(entry.record.slug, entry)
      return [...entries.values()]
    }
  }

  /** Agent-context stage: contained, so a capture failure never fails the
   * tick; only an authority lapse escapes. */
  private async captureAgentContext(report: TickReport, opts: TickOpts): Promise<void> {
    const stage = this.deps.agentContext
    if (stage === undefined || this.outOfBudget(opts)) return
    this.pass.start()
    try {
      report.agentContextDiagnostics.push(
        ...(await stage.run({
          baseBranch: this.deps.config.baseBranch,
          ...(opts.deadlineAt !== undefined ? { deadlineAt: opts.deadlineAt } : {}),
          holdsAuthority: () => this.deps.holdsRepoAuthority?.() !== false,
        })),
      )
      if (!this.budgetSpent(this.tickOpts)) this.pass.finish()
    } catch (error) {
      rethrowAuthorityLapse(error)
      report.agentContextDiagnostics.push({
        kind: 'capture-failed',
        message: error instanceof Error ? error.message : String(error),
      })
    }
  }

  /** The repository-wide quiescence flag, from durable state. Guarded like
   * `triggerHarvest`: `getRepoEvents` throws for a repository row no tick has
   * created yet, and an unpaused repository is the correct reading of one that
   * has never recorded a setting. */
  private triageState(): string {
    return this.deps.opts?.triageState ?? defaultTriageState(this.deps.config)
  }

  /** The configured rejected role's state, read from live config each time. */
  private rejectedState(): string | undefined {
    return ticketLifecycle(this.deps.config.tickets).rejected
  }

  /** `entries` without the mixed-version deferred builds, recording each
   * deferral once. The check reads through the view, so a retaining tick
   * keeps the read for capacity, and the start pass serves it instead of
   * reading the deferred builds again. */
  private async withoutDeferred<T extends { record: BuildRecord; digest: BuildDigest }>(
    entries: T[],
  ): Promise<T[]> {
    const store = this.store
    const readFacts = (slug: string) =>
      this.startPass ? store.servedBuildFacts(slug) : store.buildFacts(slug)
    const kept: T[] = []
    for (const entry of entries) {
      if (
        (entry.digest.compatibility?.decisiveFacts ?? 0) > 0 &&
        (await deferMixedVersion(store, entry.record.slug, undefined, readFacts))
      )
        continue
      kept.push(entry)
    }
    return kept
  }

  /** One build's record and persisted digest, read by slug: one `getBuild`
   * and one digest value, whatever the fleet's size. Undefined for a build
   * that no longer exists. The digest's `kind` tells a node from a leaf: a
   * record carries none. */
  private async buildEntry(
    slug: string,
  ): Promise<{ record: BuildRecord; digest: BuildDigest } | undefined> {
    const record = await this.store.getBuild(slug)
    if (record === null) {
      this.tickEntries.delete(slug)
      return undefined
    }
    const { value } = await readPersistedBuildDigest(this.store, slug)
    const entry = { record, digest: { slug, ...value } }
    this.tickEntries.set(slug, entry)
    return entry
  }

  /** `buildEntry`, served from this tick's earlier read when there is one: a
   * served measurement takes the tick's view of the fleet, as its facts do,
   * so a start-pass measurement reads no candidate the tick already read. */
  private async servedBuildEntry(
    slug: string,
  ): Promise<{ record: BuildRecord; digest: BuildDigest } | undefined> {
    return this.tickEntries.get(slug) ?? (await this.buildEntry(slug))
  }

  /** The repository's open nodes with their digests, in slug order, from the
   * `node` duty query (SPEC §7.2) and one record and digest read per node:
   * never the roster, never a leaf. An unbounded pass excludes mixed-version
   * deferred nodes; a bounded pass checks each node it
   * acts on. A store without the duty filters fails with its typed
   * unsupported-capability error: nothing falls back to listing builds. */
  private async openNodeEntries(): Promise<{ record: BuildRecord; digest: BuildDigest }[]> {
    const entries: { record: BuildRecord; digest: BuildDigest }[] = []
    for (const { slug } of await this.store.listWorkBuilds(this.deps.repo, { node: true })) {
      const entry = await this.buildEntry(slug)
      if (entry !== undefined) entries.push(entry)
    }
    entries.sort((a, b) =>
      a.record.slug < b.record.slug ? -1 : a.record.slug > b.record.slug ? 1 : 0,
    )
    return this.boundedListings ? entries : this.withoutDeferred(entries)
  }

  /** Named discovery shared by continuation, dispatch recovery and lease sweep.
   * Only discovery is cached: the view invalidates entries after each write.
   * Janitor alone owns sweep progress and watermark advancement. */
  private async expandDiscovery(): Promise<void> {
    if (this.tickDiscoveryExpansion === undefined) {
      const plan = this.planJanitor([], [])
      this.tickDiscoveryExpansion =
        plan.degraded || plan.sweep !== undefined
          ? (await this.store.listWorkBuilds(this.deps.repo))
              .map(({ slug }) => slug)
              .filter(
                (slug) =>
                  plan.degraded || plan.sweep?.after === undefined || slug > plan.sweep.after,
              )
          : []
    }
  }

  private async discoveryEntries(
    startup = false,
    extra: Iterable<string> = [],
  ): Promise<{ record: BuildRecord; digest: BuildDigest }[]> {
    await this.expandDiscovery()
    const base = this.passStateBase
    const wake = this.tickWake
    const slugs = new Set([
      ...this.tickDiscoveryExpansion!,
      ...extra,
      ...(startup ? (await this.store.listWorkBuilds(this.deps.repo)).map(({ slug }) => slug) : []),
      ...(wake === undefined || wake === 'unavailable' ? [] : wake.builds),
      ...this.tickDue,
      ...base.pending,
      ...(base.retry ?? []),
      ...(base.placePending?.storeSettlement ?? []).map(({ slug }) => slug),
      ...(base.placePending?.continuations ?? []).map(({ slug }) => slug),
      ...(base.placePending?.woken ?? []),
      ...this.carriedStoreSettlement.keys(),
      ...this.carriedOutstanding.keys(),
      ...this.midPassWokenPending,
      ...this.tickDeferrals.keys(),
      ...this.tickSettled,
      ...this.discoveryUnreached,
      ...this.store.changedBuilds(),
    ])
    return (await this.store.buildEntries(slugs)).filter(
      ({ digest }) => digest.terminal === undefined,
    )
  }

  private async sourceCondition(
    next?: TicketSourceDegradation,
    successfulOperation?: 'ready-scan' | 'dependency-check',
  ): Promise<void> {
    const current = this.store.repositoryFacts().health
    if (next !== undefined && current?.cause === next.cause && current.source === next.source) {
      if (
        next.cause === 'rate-limited' &&
        next.operation === 'dependency-check' &&
        current.operation !== 'dependency-check'
      ) {
        await this.store.appendRepo(this.deps.repo, {
          actor: DISPATCHER,
          type: 'dispatcher.ticket-source-dependency-limited',
          payload: { source: current.source },
        })
      }
      return
    }
    if (
      next === undefined &&
      current?.operation === 'dependency-check' &&
      successfulOperation !== 'dependency-check'
    )
      return
    if (current !== undefined) {
      await this.store.appendRepo(this.deps.repo, {
        actor: DISPATCHER,
        type: 'dispatcher.ticket-source-recovered',
        payload: {
          source: current.source,
          cause: current.cause,
          operation: current.operation,
        },
      })
    }
    if (next !== undefined) {
      await this.store.ensureRepo(this.deps.repo)
      await this.store.appendRepo(this.deps.repo, {
        actor: DISPATCHER,
        type: 'dispatcher.ticket-source-degraded',
        payload: next,
      })
    }
  }

  private async sourceFailure(
    error: unknown,
    operation: 'ready-scan' | 'dependency-check',
  ): Promise<void> {
    const message = error instanceof Error || isForgeFailure(error) ? error.message : String(error)
    await this.sourceCondition(
      error instanceof TicketSourceRateLimitError
        ? {
            source: error.source,
            cause: 'rate-limited',
            operation,
            message,
            resetAt: new Date(error.resetAt).toISOString(),
          }
        : {
            source: this.deps.tickets.name,
            cause: 'ready-scan-failed',
            operation,
            message: message || 'Ready scan failed',
          },
    )
  }

  private async listReady() {
    try {
      return await this.deps.tickets.listReady(readyCriteria(this.deps.config))
    } catch (error) {
      await this.sourceFailure(error, 'ready-scan')
      throw error
    }
  }

  private async currentTicketId(record: BuildRecord): Promise<string> {
    if (!record.ticket) throw new Error(`build ${record.slug} has no ticket`)
    return resolveTicketRef(
      this.store.repositoryFacts().ticketMigrations,
      record.ticket,
      this.deps.tickets.name,
      record.slug,
    ).id
  }

  /** The ticket ref a hand-back actually moved: its current id. */
  private async handbackTicket(record: BuildRecord): Promise<TicketRef> {
    return { ...record.ticket!, id: await this.currentTicketId(record) }
  }

  /** Report a build's committed ticket hand-back once. The journal view is
   * refreshed first, so a report whose append committed but whose
   * acknowledgement was lost is seen and never repeated. */
  private async reportBuildHandback(
    slug: string,
    payload: RepositoryEventPayload<'ticket.handed-back'>,
  ): Promise<void> {
    await this.store.ensureRepo(this.deps.repo)
    await this.store.refreshJournal()
    if (this.store.repositoryFacts().handbacks[handbackIdentity(slug)] !== undefined) return
    await this.store.appendRepo(this.deps.repo, {
      actor: DISPATCHER,
      type: 'ticket.handed-back',
      payload,
    })
  }

  /** Prune a completed build's hand-back identity. Best effort: a failure is
   * retried by `settleHandbacks` on a later tick. */
  private async settleBuildHandback(slug: string): Promise<void> {
    try {
      await this.store.appendRepo(this.deps.repo, {
        actor: DISPATCHER,
        type: 'ticket.handback-settled',
        payload: { build: slug },
      })
    } catch (error) {
      rethrowAuthorityLapse(error)
    }
  }

  /** Settle reported build hand-backs whose build is complete (or gone).
   * Zero reads and appends while no hand-back is open. Otherwise one named
   * entry lookup per build identity, including mixed-version terminal evidence. */
  private async settleHandbacks(opts: TickOpts = {}): Promise<void> {
    const open = Object.keys(this.store.repositoryFacts().handbacks).filter((identity) =>
      identity.startsWith('build:'),
    )
    const settles = async (slug: string): Promise<boolean> => {
      const entry = (await this.store.buildEntries([slug]))[0]
      return entry === undefined || entry.digest.terminal === 'done'
    }
    for (const identity of open) {
      const slug = identity.slice('build:'.length)
      if (!(await settles(slug))) continue
      if (this.outOfBudget(opts)) break
      await this.settleBuildHandback(slug)
    }
  }

  /** Admit pending operator start requests of the given tiers through
   * `dispatch()`'s gates and settle each one that reaches a decision. Zero
   * reads while none of those tiers is pending; otherwise one targeted `get`
   * and one per-ticket active-build lookup per request (#1520): at most
   * START_REQUESTS_PER_TICK a tick for the early tiers, and as many shared by
   * every late pass of the tick. Waiting conditions (pause, no slot in the request's tier,
   * creation holds, an in-flight preparation, a failed dependency read, a
   * source error, the tick budget) leave the request pending. */
  private async honorStartRequests(
    report: TickReport,
    launched: Set<string>,
    autoMergeUser: string | undefined,
    paused: boolean,
    opts: TickOpts,
    tiers: readonly StartTier[],
  ): Promise<StartPassResult> {
    const result: StartPassResult = { settled: [], journaled: [] }
    for (const tier of tiers)
      if (LATE_START_TIERS.includes(tier)) this.lateStartTiersHonored.add(tier)
    await this.honorStartRequestTiers(report, launched, autoMergeUser, paused, opts, tiers, result)
    return result
  }

  private async honorStartRequestTiers(
    report: TickReport,
    launched: Set<string>,
    autoMergeUser: string | undefined,
    paused: boolean,
    opts: TickOpts,
    tiers: readonly StartTier[],
    result: StartPassResult,
  ): Promise<void> {
    const starts = this.store.repositoryFacts().ticketStarts
    const plan = this.passPlan
    const rank = (request: PendingTicketStart) => START_TIERS.indexOf(startTierOf(request))
    const late = tiers.every((tier) => LATE_START_TIERS.includes(tier))
    // A higher tier's unread request stays ahead of these tiers' starts.
    const readable = tiers.filter((tier) => !this.admissionBarred('start', tier))
    const unordered = Object.values(starts.pending).filter((request) =>
      readable.includes(startTierOf(request)),
    )
    // A bounded pass reads carried requests first within their tier (#1460).
    const matching =
      plan === undefined
        ? unordered.sort((a, b) => rank(a) - rank(b) || a.seq - b.seq)
        : startReadOrder(unordered, this.carriedStarts)
    const pending = matching.slice(0, late ? this.lateStartRequests : START_REQUESTS_PER_TICK)
    if (plan !== undefined ? this.tickPaused : paused) return
    // A request filed since the tick started can push one it sampled out of
    // the allowance: the barrier rises to the highest unread tier. A bounded
    // pass has no barrier: an unread request is carried instead.
    const unread = matching[pending.length]
    if (
      plan === undefined &&
      unread !== undefined &&
      this.claimGateOpen() &&
      (this.startBarrier === undefined || rank(unread) < START_TIERS.indexOf(this.startBarrier))
    )
      this.startBarrier = startTierOf(unread)
    if (pending.length === 0) return
    if (late) this.lateStartRequests -= pending.length
    const { tickets, config } = this.deps
    const migrations = this.store.repositoryFacts().ticketMigrations
    // Each request's ticket is looked up on its own (#1520): no listing.
    // Deferred mixed-version builds are still active, so a build the tick
    // cannot decide is never mistaken for a free ticket.
    const gate = await this.identityGate('start')
    if (gate.identified === 'rate-limited') return
    const ctx: StartLookupContext = {
      lookup: new ActiveTicketLookup(this.store, {
        repo: this.deps.repo,
        destination: tickets.name,
        migrations,
        identities: gate.identities,
      }),
      identified: gate.identified,
      lifecycle: ticketLifecycle(config.tickets),
      migrations,
    }
    const claim = (
      candidates: StartCandidate[],
      gateOpts: TickOpts,
      preparationDeadlineAt?: number,
    ) =>
      this.claimStartCandidates(
        candidates,
        {
          report,
          launched,
          autoMergeUser,
          paused: plan !== undefined ? this.tickPaused : paused,
          lookup: ctx.lookup,
          result,
        },
        gateOpts,
        preparationDeadlineAt,
      )
    if (plan === undefined) {
      const candidates: StartCandidate[] = []
      for (const request of pending) {
        if (this.outOfBudget(opts)) break
        const looked = await this.lookupStartRequest(request, ctx)
        if (looked === 'rate-limited') return
        if (typeof looked === 'object') candidates.push(looked)
      }
      await claim(candidates, opts)
      return
    }
    // A bounded pass decides each request as it reads it (#1460): a claim
    // never waits behind later lookups. Every lookup early-starts starts before
    // `intakeAt` is decided in this pass: its claim's gates run to
    // `intakeCut`, and a preparation that cannot finish before `intakeAt`
    // has its admission journaled instead. Inside intake, late tiers run in
    // intake's own window.
    const gateOpts = late ? opts : { ...this.tickOpts, deadlineAt: plan.intakeCut }
    const preparationDeadlineAt = late ? plan.intakeCut : plan.intakeAt
    this.seedStartJournalCost()
    const journalBudgetMs = plan.intakeAt - plan.floorAt
    for (const request of pending) {
      if (this.tickPaused) break
      // A journaled request is resumed in the next pass's floor and settles
      // there: never looked up again.
      if (this.requestPreparing(request)) {
        this.startsEvaluated.add(request.seq)
        continue
      }
      // The journal budget (#1460, #1495): stop reading once the resumes this
      // pass owes the next one would no longer all start in the next pass's
      // floor admission window (`intakeAt − floorAt`), or when the current
      // window cannot prepare a start and the next pass's floor admission
      // window cannot even fit one preparation. The unread requests are
      // carried and read first next pass.
      const windowCannotPrepare =
        this.preparationEstimateMs > 0 &&
        preparationDeadlineAt - this.deps.clock().getTime() < this.preparationEstimateMs &&
        journalBudgetMs < this.preparationEstimateMs
      if ((this.startJournalCostMs ?? 0) >= journalBudgetMs || windowCannotPrepare) {
        if (late) this.lateReadsClosed = true
        else this.earlyReadsClosed = true
        this.pass.stop('limit')
        break
      }
      if (!this.passItem(opts)) break
      const looked = await this.lookupStartRequest(request, ctx)
      if (looked === 'rate-limited') {
        if (!this.budgetSpent(this.tickOpts)) this.pass.finish()
        return
      }
      if (looked === 'waiting') this.startsEvaluated.add(request.seq)
      if (typeof looked === 'object') await claim([looked], gateOpts, preparationDeadlineAt)
      if (!this.budgetSpent(this.tickOpts)) this.pass.finish()
      await this.pollMidPassWakes()
    }
  }

  /** Bounded only (#1460): whether a request's ticket already has an
   * unresolved preparation, matched without source reads. */
  private requestPreparing(request: PendingTicketStart): boolean {
    let ref: TicketRef
    try {
      ref = resolveTicketRef(
        this.store.repositoryFacts().ticketMigrations,
        request.ticket,
        this.deps.tickets.name,
      )
    } catch {
      return false
    }
    return this.preparing(ref.source, ref.id)
  }

  /** Seed the journal budget once per bounded tick with the start-answering
   * attempts an earlier pass journaled that are still unresumed, each
   * counted as one preparation estimate. In memory. */
  private seedStartJournalCost(): void {
    if (this.startJournalCostMs !== undefined) return
    const facts = this.store.repositoryFacts()
    const own =
      this.tickOpts.deadlineAt === undefined
        ? undefined
        : new Date(this.tickOpts.deadlineAt).toISOString()
    let cost = 0
    for (const attempt of Object.values(facts.preparation))
      if (
        this.interruptedByDeadline(attempt) &&
        attempt.workDeadlineAt !== own &&
        facts.ticketStarts.pending[ticketStartKey(attempt.ticket)] !== undefined
      )
        cost += this.preparationEstimateMs
    this.startJournalCostMs = cost
  }

  /** Look up one start request and settle it when the lookup decides it:
   * a candidate to claim, `waiting` on a gate that leaves it pending, or
   * `rate-limited`. One targeted `get`; a bounded pass measures it. */
  private async lookupStartRequest(
    request: PendingTicketStart,
    ctx: StartLookupContext,
  ): Promise<StartCandidate | 'settled' | 'waiting' | 'rate-limited'> {
    const { tickets, config } = this.deps
    let ref: TicketRef | undefined
    try {
      ref = resolveTicketRef(ctx.migrations, request.ticket, tickets.name)
    } catch {
      ref = undefined
    }
    if (ref === undefined || ref.source !== tickets.name) {
      await this.settleStartRequest(request, 'missing', {
        detail: `ticket ${request.ticket.source}:${request.ticket.id} is not in the configured ${tickets.name} ticket source`,
      })
      return 'settled'
    }
    let ticket: Ticket | null
    const lookupStart = this.deps.clock().getTime()
    try {
      ticket = await tickets.get(ref.id)
    } catch (error) {
      if (error instanceof TicketSourceRateLimitError) {
        await this.sourceFailure(error, 'dependency-check')
        return 'rate-limited'
      }
      return 'waiting'
    }
    const lookupMs = Math.max(0, this.deps.clock().getTime() - lookupStart)
    if (ticket === null) {
      await this.settleStartRequest(request, 'missing', {
        detail: `no ticket ${ref.id} in the configured ${tickets.name} ticket source`,
      })
      return 'settled'
    }
    const build: ActiveTicketRef | undefined = (await ctx.lookup.find(ticket.ref))[0]
    if (build !== undefined) {
      // A build created after the request is this request's own claim
      // whose settlement was lost, or intake's claim in the same window.
      await this.settleStartRequest(
        request,
        Date.parse(build.createdAt) > Date.parse(request.ts) ? 'started' : 'already-building',
        { slug: build.slug },
      )
      return 'settled'
    }
    // Fail closed: a hosted build whose identity is not yet projected might
    // embody this ticket under a legacy alias.
    if (ctx.identified !== true) return 'waiting'
    // Ingesters propose, humans dispatch: only the ready state starts.
    if (!holdsState(ticket.state, config.tickets.readyState)) {
      const terminal =
        ticket.resolved ||
        holdsState(ticket.state, this.doneState) ||
        holdsState(ticket.state, ctx.lifecycle.rejected)
      await this.settleStartRequest(request, terminal ? 'terminal' : 'not-ready', {
        detail: `ticket ${ticket.ref.id} is in ${ticket.state ?? 'an unreported state'}, not ${config.tickets.readyState}`,
      })
      return 'settled'
    }
    if (this.preparing(ticket.ref.source, ticket.ref.id)) return 'waiting'
    return { request, ticket, lookupMs }
  }

  /** Claim looked-up start candidates through `dispatch()`'s gates and
   * settle each one that reaches a decision. `gateOpts` bounds every gate of
   * the targeted call; `preparationDeadlineAt`, when set, is what the
   * preparation estimate is measured against. */
  private async claimStartCandidates(
    candidates: StartCandidate[],
    ctx: {
      report: TickReport
      launched: Set<string>
      autoMergeUser: string | undefined
      paused: boolean
      lookup: ActiveTicketLookup
      result: StartPassResult
    },
    gateOpts: TickOpts,
    preparationDeadlineAt?: number,
  ): Promise<void> {
    const { report, launched, autoMergeUser, paused, lookup, result } = ctx
    const { config } = this.deps
    const starts = this.store.repositoryFacts().ticketStarts
    const bounded = this.passPlan !== undefined
    if (candidates.length === 0 || this.outOfBudget(gateOpts)) return
    // Capacity is measured from the facts this tick's janitor, recovery and
    // lease sweep already read (`servedBuildFacts`): a build is read again
    // only when the tick skipped it or wrote to it since, so neither a wait
    // nor an admission reads the fleet, on a fresh process or a warm one.
    // Each tier's budget leaves the slots reserved ahead of it (SPEC §12).
    // With no free slot in its tier, only a node, or a blocked target not yet
    // checked, needs the pass.
    const now = this.deps.clock()
    const measured = await this.capacityBuilds(launched, true)
    const projection = this.measureCapacity(measured, config.capacity, now, {
      claims: this.claims(),
      startRequests: this.startClaims(),
    })
    const adjust = { settled: this.parkedSettled, denied: this.slotWaiters }
    const budgets = Object.fromEntries(
      START_TIERS.map((tier) => [tier, startCapacity(projection, adjust, tier)]),
    ) as Record<StartTier, number>
    const open = new Set(Object.values(starts.pending).map(({ seq }) => seq))
    for (const seq of this.startBlockersChecked)
      if (!open.has(seq)) this.startBlockersChecked.delete(seq)
    const free = (request: PendingTicketStart) => budgets[startTierOf(request)] > 0
    const passing = candidates.filter(
      ({ request, ticket }) =>
        free(request) ||
        ticket.kind === 'node' ||
        (ticket.target !== undefined &&
          !!ticket.blockedBy?.length &&
          !this.startBlockersChecked.has(request.seq)),
    )
    // A candidate with no slot in its tier is evaluated: it waits pending.
    if (bounded)
      for (const { request } of candidates)
        if (!passing.some((entry) => entry.request === request))
          this.startsEvaluated.add(request.seq)
    if (passing.length === 0) return
    for (const { request, ticket } of passing)
      if (!free(request) && ticket.kind !== 'node') this.startBlockersChecked.add(request.seq)
    const targeted: TargetedDispatch = {
      tickets: passing.map(({ ticket }) => ticket),
      // Memoized by the lookups that admitted them: no further reads.
      activeIds: await lookup.activeKeys(passing.map(({ ticket }) => ticket)),
      requests: new Map(passing.map(({ request, ticket }) => [ticket.ref.id, request])),
      outcomes: new Map(),
      measured,
      budgets,
      ...(bounded
        ? {
            reached: new Set<string>(),
            journaled: new Set<string>(),
            lookupMs: new Map(passing.map(({ ticket, lookupMs }) => [ticket.ref.id, lookupMs])),
            ...(preparationDeadlineAt !== undefined ? { preparationDeadlineAt } : {}),
          }
        : {}),
    }
    const scratch = emptyTickReport()
    this.startPass = true
    try {
      await this.dispatch(scratch, launched, autoMergeUser, paused, gateOpts, undefined, targeted)
    } finally {
      this.startPass = false
      for (const counter of [
        'dispatched',
        'authored',
        'bounced',
        'claimRaces',
        'dispatchFailed',
        'provisioning',
        'provisioningDeferred',
        'dependencyCheckFailed',
      ] as const)
        report[counter] += scratch[counter]
      for (const { request, ticket } of passing) {
        // Decided, or waiting on a gate the claim loop reached: evaluated.
        if (targeted.outcomes.has(ticket.ref.id) || targeted.reached?.has(ticket.ref.id))
          this.startsEvaluated.add(request.seq)
        if (targeted.journaled?.has(ticket.ref.id))
          result.journaled.push({ seq: request.seq, tier: startTierOf(request) })
        const settled = targeted.outcomes.get(ticket.ref.id)
        if (settled === undefined) continue
        const { outcome, ...extra } = settled
        await this.settleStartRequest(request, outcome, extra)
        result.settled.push({
          ticket: `${ticket.ref.source}:${ticket.ref.id}`,
          seq: request.seq,
          tier: startTierOf(request),
          started: outcome === 'started',
        })
      }
    }
  }

  /** The hosted identity gate (#1520) a tick's start or ready-scan check
   * applies before trusting per-ticket lookups: every owed open hosted build
   * (selected by this pass's janitor and not finished, or carried from the
   * recorded state when no janitor ran) must have a projected identity,
   * under coverage a drained sweep earned. Zero reads in a tick with a
   * janitor plan; live `get`s only for owed builds still unprojected: within
   * the per-tick cap for a start, uncapped for a ready scan, whose failure
   * degrades the source and rethrows. */
  private async identityGate(context: 'start' | 'ready'): Promise<IdentityGate> {
    const key = this.identityKey()
    if (key === undefined) return { identified: true, identities: this.currentIdentities() }
    const plan = this.janitorPlan
    let covered: boolean
    let owed: { record: BuildRecord; digest: BuildDigest | undefined }[]
    if (plan !== undefined) {
      const drained =
        plan.sweep !== undefined &&
        plan.expansion.every(
          (slug) => this.janitorFinished.has(slug) || this.janitorStarted.has(slug),
        )
      covered = (identityCovered(this.passStateBase, key) && plan.continuity) || drained
      const bySlug = new Map((this.janitorEntries ?? []).map((entry) => [entry.record.slug, entry]))
      owed = plan.order.flatMap((slug) => {
        const entry = bySlug.get(slug)
        return entry !== undefined && !this.janitorFinished.has(slug) ? [entry] : []
      })
    } else {
      const wake = this.tickWake
      const base = this.passStateBase
      if (wake === undefined || wake === 'unavailable' || base.watermark === undefined)
        return { identified: false, identities: this.currentIdentities() }
      covered = identityCovered(base, key) && BigInt(wake.head) >= BigInt(base.watermark)
      owed = covered
        ? await this.owedEntries([
            ...(base.placePending?.woken ?? []),
            ...base.pending,
            ...(base.retry ?? []),
            ...wake.builds,
          ])
        : []
    }
    if (!covered) return { identified: false, identities: this.currentIdentities() }
    const unprojected = () => this.unprojected(owed)
    let left = unprojected()
    if (left.length > 0) {
      if (context === 'ready') {
        try {
          await this.resolveIdentities(left, { uncapped: true, strict: true })
        } catch (error) {
          await this.sourceFailure(error, 'ready-scan')
          throw error
        }
      } else {
        const resolved = await this.resolveIdentities(left)
        if (resolved instanceof TicketSourceRateLimitError) {
          await this.sourceFailure(resolved, 'dependency-check')
          return { identified: 'rate-limited', identities: this.currentIdentities() }
        }
      }
      await this.flushIdentities()
      left = unprojected()
    }
    return {
      identified: left.length === 0,
      left: left.length,
      identities: this.currentIdentities(),
    }
  }

  /** The owed builds among `entries` that are open, resolve to hosted and
   * have no current identity. In memory. */
  private unprojected(
    entries: readonly { record: BuildRecord; digest: BuildDigest | undefined }[],
  ): { slug: string; ref: TicketRef }[] {
    const identities = this.currentIdentities()
    const migrations = this.store.repositoryFacts().ticketMigrations
    return entries.flatMap(({ record, digest }) => {
      const want = identityNeed(record, digest, identities, migrations, this.deps.tickets.name)
      return want.need === 'project' ? [{ slug: record.slug, ref: want.ref }] : []
    })
  }

  /** Each named build's record and persisted digest: one keyed read and one
   * saved reducer value per distinct slug, zero event rows when current. */
  private async owedEntries(
    slugs: readonly string[],
  ): Promise<{ record: BuildRecord; digest: BuildDigest | undefined }[]> {
    const entries: { record: BuildRecord; digest: BuildDigest | undefined }[] = []
    for (const slug of new Set(slugs)) {
      const record = await this.store.getBuild(slug)
      if (record === null || record.repo !== this.deps.repo) continue
      const { value } = await readPersistedBuildDigest(this.store, slug)
      entries.push({ record, digest: { slug, ...value } as BuildDigest })
    }
    return entries
  }

  /** The identity gate for `observeReady` (#1520), which runs outside any
   * tick and makes no janitor visit: coverage and the owed set come from the
   * recorded pass state plus the wake feed past its watermark. One wake-head
   * read, the feed only when the head moved, and per-owed-build reads.
   * Identities are resolved live and never written. */
  private async observeIdentityGate(): Promise<IdentityGate> {
    const key = this.identityKey()
    const durable = () => this.store.repositoryFacts().ticketStarts.identities
    if (key === undefined) return { identified: true, identities: durable() }
    const state = loadedPassState(this.store.repositoryFacts())
    const watermark = state.watermark
    if (!identityCovered(state, key) || watermark === undefined)
      return { identified: false, identities: durable() }
    const head = await this.store.getRepoWakeHead(this.deps.repo)
    if (BigInt(head) < BigInt(watermark)) return { identified: false, identities: durable() }
    const woken =
      BigInt(head) > BigInt(watermark)
        ? (
            await this.store.listBuildsChangedSince(this.deps.repo, watermark, { wake: true })
          ).builds.map(({ slug }) => slug)
        : []
    const owed = await this.owedEntries([
      ...(state.placePending?.woken ?? []),
      ...state.pending,
      ...(state.retry ?? []),
      ...woken,
    ])
    const identities = { ...durable() }
    const migrations = this.store.repositoryFacts().ticketMigrations
    try {
      for (const { record, digest } of owed) {
        const want = identityNeed(record, digest, identities, migrations, this.deps.tickets.name)
        if (want.need !== 'project') continue
        const ticket = await this.deps.tickets.get(want.ref.id)
        identities[record.slug] = {
          recorded: want.ref.id,
          canonical: ticket?.ref.source === this.deps.tickets.name ? ticket.ref.id : want.ref.id,
        }
      }
    } catch (error) {
      rethrowAuthorityLapse(error)
      await this.sourceFailure(error, 'ready-scan')
      throw error
    }
    return { identified: true, left: 0, identities }
  }

  /** Whether the request a targeted ticket answers is still pending at the
   * priority the pass admitted it under, read after one journal refresh. A
   * re-request at another priority keeps its `seq` but changes the tier and
   * build priority, so the claim defers to the next pass, which admits it
   * from current inputs. */
  private async startStillPending(targeted: TargetedDispatch, ticket: Ticket): Promise<boolean> {
    const request = targeted.requests.get(ticket.ref.id)
    if (request === undefined) return false
    await this.store.refreshJournal()
    const current =
      this.store.repositoryFacts().ticketStarts.pending[ticketStartKey(request.ticket)]
    return current?.seq === request.seq && startTierOf(current) === startTierOf(request)
  }

  /** Settle one start request once. The journal is refreshed first, so a
   * settlement whose acknowledgement was lost is never appended twice. */
  private async settleStartRequest(
    request: PendingTicketStart,
    outcome: TicketStartOutcome,
    extra: { slug?: string; detail?: string } = {},
  ): Promise<void> {
    if (this.deps.holdsRepoAuthority?.() === false) return
    await this.store.ensureRepo(this.deps.repo)
    await this.store.refreshJournal()
    const current =
      this.store.repositoryFacts().ticketStarts.pending[ticketStartKey(request.ticket)]
    if (current?.seq !== request.seq) return
    const detail = extra.detail?.trim().slice(0, 2000)
    await this.store.appendRepo(this.deps.repo, {
      actor: DISPATCHER,
      type: 'ticket.start-settled',
      payload: {
        request: request.seq,
        ticket: request.ticket,
        ...startTierFields(startTierOf(current)),
        outcome,
        ...(extra.slug !== undefined ? { slug: extra.slug } : {}),
        ...(detail ? { detail } : {}),
      },
    })
  }

  /** Report a preparation attempt's committed hand-back once. */
  private async reportPreparationHandback(
    attempt: TicketPreparation,
    payload: RepositoryEventPayload<'ticket.handed-back'>,
  ): Promise<void> {
    await this.store.refreshJournal()
    if (this.store.repositoryFacts().preparation[attempt.attempt]?.reported) return
    await this.store.appendRepo(this.deps.repo, {
      actor: DISPATCHER,
      type: 'ticket.handed-back',
      payload,
    })
  }

  /** Return a build's ticket once for a closed PR or a discard, behind the
   * `build.ticket-returned` checkpoint, then report the hand-back. */
  private async returnBuildTicket(
    record: BuildRecord,
    events: CurrentBuildFacts,
    cause: 'pr-closed' | 'discard',
    role: AbortDestination,
    comment: (state: string) => string,
  ): Promise<void> {
    if (record.ticket === undefined) return
    let checkpoint = events.latestTicketReturned
    if (!events.seenTypes.includes('build.ticket-returned')) {
      const state = role === 'ready' ? this.deps.config.tickets.readyState : this.triageState()
      const id = await this.currentTicketId(record)
      await this.deps.tickets.transition(id, state)
      this.ticketsMoved()
      await this.deps.tickets.comment(id, comment(state))
      checkpoint = await this.store.append(record.slug, {
        actor: DISPATCHER,
        type: 'build.ticket-returned',
        payload: { ticket: record.ticket, state, cause, role },
      } satisfies EventWrite<'build.ticket-returned'>)
    }
    if (checkpoint === undefined)
      throw new Error(`build ${record.slug} lost its ticket-returned checkpoint`)
    await this.reportBuildHandback(record.slug, {
      ticket: await this.handbackTicket(record),
      build: record.slug,
      cause,
      state: checkpoint.payload.state,
      role: checkpoint.payload.role ?? role,
    })
  }

  /** The `source:id` keys of the listed ready tickets that already have an
   * active build, by per-ticket lookups (#1520): an empty listing reads
   * nothing. `undecided` while hosted identity coverage is being earned or
   * owed hosted builds are unprojected: the scan makes no claim and does not
   * complete. */
  private async activeTicketIdentities(
    listed: readonly Ticket[],
    observe = false,
  ): Promise<Set<string> | { undecided: string }> {
    if (listed.length === 0) return new Set()
    const gate = observe ? await this.observeIdentityGate() : await this.identityGate('ready')
    if (gate.identified !== true)
      return {
        undecided: `hosted ticket identities are being projected (${
          gate.left === undefined ? 'coverage sweep in progress' : `${gate.left} builds left`
        }); ready tickets wait`,
      }
    return new ActiveTicketLookup(this.store, {
      repo: this.deps.repo,
      destination: this.deps.tickets.name,
      migrations: this.store.repositoryFacts().ticketMigrations,
      identities: gate.identities,
    }).activeKeys(listed)
  }

  /** Observation-only ready listing for Store-backed frontends while intake is
   * disabled. It shares the active-ticket exclusion with dispatch but performs
   * no dependency fetch, claim, bounce, build, workspace, or launch side
   * effect, and deliberately does not alter TickReport compatibility. */
  async observeReady(opts: Pick<TickOpts, 'viewRefreshed' | 'deadlineAt'> = {}): Promise<{
    queued: number
    invalidTickets: number
    ticketDiagnostics: string[]
  }> {
    // A bounded invocation's listings are unfiltered: this observation only
    // asks which tickets are active, so a deferred build's ticket stays active.
    this.boundedListings = opts.deadlineAt !== undefined
    try {
      return await this.observeReadyListing(opts)
    } finally {
      this.boundedListings = false
    }
  }

  private async observeReadyListing(opts: Pick<TickOpts, 'viewRefreshed'>): Promise<{
    queued: number
    invalidTickets: number
    ticketDiagnostics: string[]
  }> {
    this.deps.config = this.deps.getConfig?.() ?? this.deps.config
    if (opts.viewRefreshed !== true) await this.store.refresh()
    const report = emptyTickReport()
    this.restoreScan(report)
    const checkpoint = await this.scanCheckpoint('observation')
    if (checkpoint.due) {
      const listing = await this.listReady()
      const activeTicketIds = await this.activeTicketIdentities(listing.tickets, true)
      if (!(activeTicketIds instanceof Set)) {
        report.ticketDiagnostics.push(activeTicketIds.undecided)
        return {
          queued: report.queued,
          invalidTickets: report.invalidTickets,
          ticketDiagnostics: report.ticketDiagnostics,
        }
      }
      const conflicts = this.profileConflicts(
        listing.tickets.filter(
          (ticket) => !activeTicketIds.has(`${ticket.ref.source}:${ticket.ref.id}`),
        ),
      )
      report.queued = listing.tickets.filter(
        (ticket) =>
          !activeTicketIds.has(`${ticket.ref.source}:${ticket.ref.id}`) &&
          !conflicts.tickets.has(ticket) &&
          !Object.values(this.store.repositoryFacts().preparation).some((attempt) => {
            const ref = resolveTicketRef(
              this.store.repositoryFacts().ticketMigrations,
              attempt.ticket,
              this.deps.tickets.name,
              attempt.slug ?? attempt.attempt,
            )
            return ref.source === ticket.ref.source && ref.id === ticket.ref.id
          }),
      ).length
      report.invalidTickets = listing.diagnostics.length + conflicts.diagnostics.length
      report.ticketDiagnostics = [...listing.diagnostics, ...conflicts.diagnostics]
      report.dependencyBlocked = 0
      report.dependencyDiagnostics = []
      report.creationWithheld = 0
      report.creationDiagnostics = []
      await this.sourceCondition(undefined, 'ready-scan')
      await this.completeScan(checkpoint, report)
    }
    return {
      queued: report.queued,
      invalidTickets: report.invalidTickets,
      ticketDiagnostics: report.ticketDiagnostics,
    }
  }

  private latestScan() {
    return this.store.repositoryFacts().scan
  }

  private restoreScan(report: TickReport): void {
    const previous = this.latestScan()
    if (previous === undefined) return
    for (const key of [
      'queued',
      'invalidTickets',
      'dependencyBlocked',
      'creationWithheld',
    ] as const)
      report[key] = previous[key]
    for (const key of [
      'ticketDiagnostics',
      'dependencyDiagnostics',
      'creationDiagnostics',
    ] as const)
      report[key] = [...previous[key]]
  }

  /** `force` makes the scan due now, skipping the interval and the journal
   * deferral: a deferred admission waits on this tick's higher-level claims. */
  private async scanCheckpoint(mode: 'admission' | 'observation', { force = false } = {}) {
    const { head } = await this.store.getRepoReadiness(this.deps.repo)
    const hash = (value: unknown) =>
      createHash('sha256').update(JSON.stringify(value)).digest('hex')
    const readinessFingerprint = `readiness-head:v1:${head}`
    const criteriaFingerprint = hash(readyCriteria(this.deps.config))
    const startedAt = this.deps.clock().toISOString()
    const input = {
      previous: this.latestScan(),
      previousSeq: this.store.repositoryFacts().scanSeq,
      mode,
      readinessFingerprint,
      criteriaFingerprint,
      startedAt,
      intervalMs: this.deps.config.ticketScanIntervalSeconds * 1000,
    }
    const checkpoint = {
      startedAt,
      mode,
      readinessFingerprint,
      criteriaFingerprint,
    }
    if (force) return { ...checkpoint, allowClockRollback: false, due: true }
    // The journal measurement alone proves deferral, so the cadence row is not read.
    if (ticketScanDeferredByJournal(input))
      return { ...checkpoint, allowClockRollback: false, due: false }
    const cached = await this.store.getScanCadence(this.deps.repo)
    return { ...checkpoint, ...ticketScanSchedule(input, cached) }
  }

  private async completeScan(
    checkpoint: Awaited<ReturnType<Dispatcher['scanCheckpoint']>>,
    report: TickReport,
    waiting: ScanClaimWaiting = {},
  ): Promise<void> {
    const { urgent: urgentWaiting = 0, high: highWaiting = 0, normal: normalWaiting = 0 } = waiting
    const payload = {
      startedAt: checkpoint.startedAt,
      mode: checkpoint.mode,
      readinessFingerprint: checkpoint.readinessFingerprint,
      criteriaFingerprint: checkpoint.criteriaFingerprint,
      queued: report.queued,
      invalidTickets: report.invalidTickets,
      ticketDiagnostics: report.ticketDiagnostics.slice(0, 1000),
      dependencyBlocked: report.dependencyBlocked,
      dependencyDiagnostics: report.dependencyDiagnostics.slice(0, 1000),
      creationWithheld: report.creationWithheld,
      creationDiagnostics: report.creationDiagnostics.slice(0, 1000),
      ...(urgentWaiting > 0 ? { urgentWaiting } : {}),
      ...(highWaiting > 0 ? { highWaiting } : {}),
      ...(normalWaiting > 0 ? { normalWaiting } : {}),
    }
    const previous = this.latestScan()
    // The key loop sees only present keys, so absent counts compare here.
    const unchanged =
      previous !== undefined &&
      previous.urgentWaiting === payload.urgentWaiting &&
      previous.highWaiting === payload.highWaiting &&
      previous.normalWaiting === payload.normalWaiting &&
      Object.keys(payload)
        .filter((key) => key !== 'startedAt')
        .every(
          (key) =>
            JSON.stringify(previous[key as keyof typeof payload]) ===
            JSON.stringify(payload[key as keyof typeof payload]),
        )
    await this.store.ensureRepo(this.deps.repo)
    let scanSeq = this.store.repositoryFacts().scanSeq
    if (!unchanged) {
      const event = await this.store.appendRepo(this.deps.repo, {
        actor: DISPATCHER,
        type: 'dispatcher.ticket-scan-completed',
        payload,
      })
      scanSeq = event.seq
    }
    if (scanSeq === undefined) throw new Error('completed scan has no canonical fact')
    await this.store.putScanCadence(
      this.deps.repo,
      {
        scanSeq,
        startedAt: checkpoint.startedAt,
        mode: checkpoint.mode,
        readinessFingerprint: checkpoint.readinessFingerprint,
        criteriaFingerprint: checkpoint.criteriaFingerprint,
      },
      checkpoint.allowClockRollback,
    )
  }

  private accountsAvailable(): boolean {
    return !this.deps.missingAccounts?.().length
  }

  private accountReconciliation: Promise<unknown> = Promise.resolve()

  private reconcileAccountPresence(
    missing: readonly MissingAccountCredential[],
    merge = false,
  ): Promise<void> {
    const operation = this.accountReconciliation.then(async () => {
      if (missing.length && !this.store.journalRecorded())
        await this.store.ensureRepo(this.deps.repo)
      const current = this.store.repositoryFacts().missingAccounts
      const next = merge
        ? Object.values({
            ...current,
            ...Object.fromEntries(missing.map((account) => [account.name, account])),
          })
        : missing
      await reconcileMissingAccounts(next, current, (event) =>
        this.store.appendRepo(this.deps.repo, event),
      )
    })
    this.accountReconciliation = operation.catch(() => {})
    return operation
  }

  async holdForMissingAccounts(error: unknown): Promise<boolean> {
    if (!(error instanceof MissingAccountCredentialsError)) return false
    const absent = missingAccountCredentials(
      Object.fromEntries(error.missing.map((account) => [account.name, account.descriptor])),
      {},
      this.deps.accountCredentialSource,
    )
    await this.reconcileAccountPresence(absent, true)
    return true
  }

  private async triggerHarvest(): Promise<void> {
    if (!this.accountsAvailable()) return
    const start = this.deps.startHarvest
    if (start === undefined) return
    // Use the tick sample, advanced by any local repository append.
    if (!this.store.journalRecorded()) {
      start()
      return
    }
    // Bounded subset (AUT-489): the harvest reducer consumes durable types only.
    const facts = this.store.repositoryFacts()
    // A live guest owns its open session; launching would judge that session
    // as runner loss and start a duplicate guest beside it.
    if (this.liveForeignHarvestExecution(facts.openHarvest)) return
    if (decideHarvestControl(facts.harvest, this.maxHarvestRecoveryAttempts).kind !== 'park') {
      start()
    }
  }

  private async forgeCoolingDown(): Promise<boolean> {
    const active = await readForgeHealth(this.store, this.deps.repo)
    return !!active && Date.parse(active.resetAt) > this.deps.clock().getTime()
  }

  private async launch(
    slug: string,
    launched: Set<string>,
    report: TickReport = emptyTickReport(),
  ): Promise<LaunchRunnerResult> {
    if (!this.accountsAvailable()) return 'already-active'
    if (await this.forgeCoolingDown()) return 'already-active'
    if (await deferMixedVersion(this.store, slug)) return 'already-active'
    const launchFacts = await this.store.buildFacts(slug)
    const launchState = launchFacts.state
    // A landed node has nothing left to run; the janitor settles it.
    if (nodeLanded(launchState)) return 'already-active'
    if (launchState.kind === 'node' && !launchState.nodeRestack?.conflict) {
      // The last check before a proposer starts: the open request must still
      // fit current state, unless its session was already admitted.
      if (
        proposeRunDue(launchState.optimization) &&
        (proposeStarted(launchState) || !nodeMeasurementDue(launchState))
      ) {
        if (
          !proposeStarted(launchState) &&
          !proposeAdmissible(launchState.optimization, this.deps.clock())
        )
          return 'already-active'
      } else if (!integrationCurrent(launchState) && !nodeMeasurementDue(launchState))
        return 'already-active'
    }
    if (launched.has(slug)) return 'already-active'
    if (launchState.kind !== 'node' && (await this.leafAdmission(slug)) !== 'admit')
      return 'already-active'
    // Every node launch path (cascade, admission, sweep, startup resume) runs
    // only work the node holds a slot for (SPEC §12); abort and pause
    // acknowledgements stay ungated.
    if (launchState.kind === 'node') {
      const record = await this.store.getBuild(slug)
      if (record === null || !this.nodeRelaunchAdmitted(record, launchFacts))
        return 'already-active'
    }
    launched.add(slug)
    const facts = (await readBuildFacts(this.store, slug)).value
    // Callers reap and reprovision a flagged workspace; an agent never starts
    // in an environment a provider flagged `cleanup-required`.
    if (
      facts.workspace !== null &&
      cleanupRequiredWorkspace(facts) &&
      this.workspaceOwner(facts.workspace)?.recovery !== undefined
    )
      return 'already-active'
    // A build leaving a ticket wait decides its resume restack against a
    // fresh observation: one forge read per wait end, no event rows.
    if (
      (facts.log.restack.target === undefined || waitResumeDue(facts.state)) &&
      facts.lastCreated !== undefined
    ) {
      const branch = facts.lastCreated.payload.baseBranch
      await this.observeTarget(slug, branch, undefined, report)
    }
    return this.startRunner(slug, report)
  }

  /** The one guarded runner start. Every dispatcher path that starts a runner
   * goes through here, so the no-progress policy cannot depend on which path
   * runs. */
  private startRunner(slug: string, report: TickReport): Promise<LaunchRunnerResult> {
    this.tickStartsBegun.add(slug)
    return this.trackStart(this.guardedStart(slug, report))
  }

  /** Register a start in flight until it settles, so bounded teardown can
   * await a launch the work deadline cut mid-flight (`settleCutStarts`). */
  private trackStart<T>(start: Promise<T>): Promise<T> {
    this.startsInFlight.add(start)
    const forget = () => {
      this.startsInFlight.delete(start)
    }
    start.then(forget, forget)
    return start
  }

  private async guardedStart(slug: string, report: TickReport): Promise<LaunchRunnerResult> {
    if (
      !(await ensureExecutionProgress(
        this.store,
        this.deps.ids,
        slug,
        this.deps.config,
        (state, log) => this.decideBuild(slug, state, log, report),
      ))
    ) {
      return 'already-active'
    }
    try {
      const result = await this.deps.launchRunner(slug)
      // A refused attachment is still owed. A scheduled runner owns its
      // progress; its lease/due signal will discover later recovery.
      if (result === 'already-active') this.discoveryOutstanding.add(slug)
      return result
    } catch (error) {
      // A launch the work deadline cut after claiming its execution lease:
      // settle that lease in teardown and carry the launch to the next
      // invocation, which runs it first.
      if (isLaunchCutByDeadline(error)) {
        await this.settleCutLaunch(error.cut)
        return 'already-active'
      }
      // A launch waiting on a stopped-sandbox recovery the budget deferred:
      // nothing started and nothing is charged. Record it so the next
      // invocation runs it first; callers see the same result as before.
      if (!isRecoveryDeferred(error)) throw error
      await this.noteDeferral(slug, recoveryStepOf(error) ?? 'resume', errorText(error))
      return 'already-active'
    }
  }

  // ── 0. Settlement stage (durable supervision) ──────────────────────────────

  /** The provider that owns a recorded execution, by the provider name on its
   * `execution.started` fact. An execution from a provider this process no
   * longer knows cannot be observed and is left to the stale-lease path. */
  private executionOwner(provider: string): WorkspaceProvider | null {
    if (provider === this.deps.workspaces.name) return this.deps.workspaces
    return this.deps.retiredWorkspaces?.find((candidate) => candidate.name === provider) ?? null
  }

  /** Observe and settle every foreign open execution of this repo. A build
   * this process supervises in memory is skipped — its completion chain owns
   * the durable facts. One indexed read of the open executions (#1510),
   * bounded by the slot limit and never a listing, then one reduced facts
   * read and at most two bounded provider round trips per unsettled build; a
   * failing build is contained so the rest of the stage still settles. A
   * bounded pass serves the executions the previous one did not reach first. */
  private async settleForeignExecutions(report: TickReport, opts: TickOpts = {}): Promise<void> {
    const active = this.deps.activeExecutions?.() ?? new Set<string>()
    const executions = await this.store.listWorkBuilds(this.deps.repo, { execution: true })
    for (const { slug } of executions) {
      if (active.has(slug) || this.tickPrioritized.has(slug)) continue
      if (this.outOfBudget(opts)) break
      await this.settleOneForeignExecution(slug, report)
    }
  }

  /** Settle one provider-observable open build execution. Returns true when
   * deferred by budget (so the caller records it as carried rather than finished). */
  private async settleOneForeignExecution(slug: string, report: TickReport): Promise<boolean> {
    const record = { slug }
    let deferred = false
    try {
      const facts = await this.store.buildFacts(slug)
      if (await this.versionDeferred({ record }, facts.state)) return false
      const { open } = facts
      if (open === null) return false
      const owner = this.executionOwner(open.provider)
      const execution = owner?.buildExecution
      if (execution?.observe === undefined || open.commandId === undefined) return false
      const settlement = await settleOpenExecution(
        {
          store: this.store,
          execution,
          ids: this.deps.ids,
          ...(this.settlePublication !== undefined
            ? { settlePublication: this.settlePublication }
            : {}),
          onDeferred: async (s, step, detail) => {
            deferred = true
            await this.noteDeferral(s, step, detail)
          },
        },
        record.slug,
        open,
      )
      if (settlement === 'settled') {
        report.settled += 1
        // Its ended execution may leave open sessions or a continuation (#1491, #1495).
        this.tickSettled.add(record.slug)
        this.storeSettledChecked.delete(record.slug)
        this.continuationClassified.delete(record.slug)
        this.placeDone.delete('store-settlement')
        this.placeDone.delete('continuations')
      }
    } catch (error) {
      if (isRecoveryDeferred(error)) {
        deferred = true
        await this.noteDeferral(record.slug, recoveryStepOf(error) ?? 'resume', errorText(error))
      }
    }
    return deferred
  }

  /** Durable settlement for hosted-harvest executions (AUT-305), next to the
   * build pass above and run in the same settlement stage: every
   * `harvest.execution.started` without a matching released fact whose
   * execution is not supervised by this process is observed through the
   * owning provider. `lost`/`ended` reaps the disposable environment and
   * journals the close fact with the snapshot purge outcome; `running`
   * leaves it — the guest is the live supervisor and its authority is its
   * durable `harvest.execution.authorized`, not any invocation's repository
   * lease, which it leaves to dispatch; the next pass reaps it after it
   * ends. Until the
   * release is journaled, an open observable execution also suppresses
   * harvest launch (`liveForeignHarvestExecution`). The run itself needs no
   * settlement here: an interrupted run stays open in the journal, and the
   * next launch after the release records its interrupted session and
   * resumes it under the repository lease. */
  private async settleHarvestExecutions(opts: TickOpts = {}): Promise<void> {
    const active = this.deps.activeHarvestExecutions?.() ?? new Set<string>()
    const facts = this.store.repositoryFacts()
    for (const execution of facts.openHarvest) {
      if (active.has(execution.execution)) continue
      if (this.outOfBudget(opts)) break
      await this.settleOneHarvestExecution(execution)
    }
  }

  private async settleOneHarvestExecution(execution: OpenHarvestExecution): Promise<void> {
    try {
      const owner = this.executionOwner(execution.provider)
      const capability = owner?.harvestExecution
      if (owner === null || capability?.observe === undefined || execution.commandId === undefined)
        return
      const observation = await capability.observe({
        provider: execution.provider,
        workspaceRef: execution.environmentId,
        environmentId: execution.environmentId,
        ...(execution.sessionId !== undefined ? { sessionId: execution.sessionId } : {}),
        commandId: execution.commandId,
      })
      if (observation.attention) {
        const current = this.store.repositoryFacts()
        const authorization = current.harvestAuthorizations[JSON.stringify(execution.execution)]
        const run = current.harvest.runs.find((run) => run.run === authorization?.payload.run)
        if (run?.status === 'running')
          await this.store.appendRepo(this.deps.repo, {
            actor: KERNEL,
            type: 'harvest.escalated',
            payload: {
              run: run.run,
              source: 'policy',
              reason: observation.attention,
              observations: run.observations,
            },
          })
      }
      if (observation.state === 'running') return
      let snapshots: {
        outcome: 'confirmed' | 'unknown'
        deleted?: number
        error?: string
      } = {
        outcome: 'unknown',
        error: 'provider did not report the snapshot purge',
      }
      if (owner.recovery !== undefined) {
        const reap = await owner.recovery.reap({
          provider: owner.name,
          ref: execution.environmentId,
          path: execution.environmentId,
          branch: '',
        })
        snapshots = {
          outcome: reap.snapshots.outcome === 'unknown' ? 'unknown' : 'confirmed',
          ...(reap.snapshots.deleted !== undefined ? { deleted: reap.snapshots.deleted } : {}),
          ...(reap.snapshots.error !== undefined ? { error: reap.snapshots.error } : {}),
        }
      } else {
        await owner.release({
          provider: owner.name,
          ref: execution.environmentId,
          path: execution.environmentId,
          branch: '',
        })
      }
      await this.store.appendRepo(this.deps.repo, {
        actor: DISPATCHER,
        type: 'harvest.execution.released',
        payload: {
          execution: execution.execution,
          environmentId: execution.environmentId,
          snapshots,
        },
      })
    } catch {
      // An unobservable harvest execution must not stall the rest of settlement;
      // the next tick retries it.
    }
  }

  /** A foreign hosted-harvest execution still open after this tick's
   * settlement, and observable by its owning provider: the guest is the live
   * supervisor of its run, so no launch (and so no runner-loss judgment on
   * its open session) may happen until settlement journals its release. An
   * unobservable execution never blocks — settlement could never release it. */
  private liveForeignHarvestExecution(open: readonly OpenHarvestExecution[]): boolean {
    if (open.length === 0) return false
    const active = this.deps.activeHarvestExecutions?.() ?? new Set<string>()
    return open.some(
      (execution) =>
        !active.has(execution.execution) &&
        execution.commandId !== undefined &&
        this.executionOwner(execution.provider)?.harvestExecution?.observe !== undefined,
    )
  }

  /** Durable idle settlement for operator sandboxes (AUT-340), staged after
   * harvest settlement: every journal-live environment whose latest evidence
   * is older than `[orchestrator].sandbox.idleMinutes` is stopped through the
   * provider (snapshot kept) and closed with a dispatcher-authored fact.
   * Because activity evidence is durably journaled, this one rule also
   * settles the orphan case — a dead `ab mcp` process stops appending
   * activity, so the next tick idles its environment out, exactly as harvest
   * executions are settled. A journal-live environment whose journaled
   * provider no longer matches the wired provider is likewise dispositioned
   * once idle: its trail is closed with an unconfirmed release fact (AUT-377)
   * — never a stop, since this dispatcher cannot reach a provider it is not
   * wired to — and if the old provider returns, the next sandbox.open
   * re-provisions and re-brackets the environment, so the disposition is
   * reachable again. The stage is a no-op unless `[orchestrator]` resolves
   * enabled for this dispatcher's host (`orchestratorEnabled` with
   * `orchestratorHost`) and the wired provider hosts the capability; `unsupported`
   * providers (local worktrees) are skipped silently. */
  private async settleOrchestratorSandboxes(
    report: TickReport,
    opts: TickOpts = {},
  ): Promise<void> {
    const config = this.deps.config
    if (config.orchestrator === undefined) return
    if (!orchestratorEnabled(config, this.deps.orchestratorHost ?? 'local')) return
    if (this.deps.workspaces.orchestratorSandbox === undefined) return
    const facts = this.store.repositoryFacts()
    const idleMs = config.orchestrator.sandbox.idleMinutes * 60_000
    for (const environment of facts.sandboxes.filter((env) => env.state === 'live')) {
      const lastEvidence = Date.parse(environment.lastEvidenceTs)
      if (Number.isFinite(lastEvidence) && this.deps.clock().getTime() - lastEvidence < idleMs)
        continue
      if (this.outOfBudget(opts)) break
      await this.settleOneOrchestratorSandbox(environment, idleMs, report)
    }
  }

  private async settleOneOrchestratorSandbox(
    environment: ReturnType<RepoViewStore['repositoryFacts']>['sandboxes'][number],
    idleMs: number,
    report: TickReport,
  ): Promise<void> {
    const capability = this.deps.workspaces.orchestratorSandbox
    if (capability === undefined) return
    const providerName = this.deps.workspaces.name
    try {
      await this.store.refreshJournal()
      const current = this.store
        .repositoryFacts()
        .sandboxes.find(
          (candidate) =>
            candidate.operator === environment.operator &&
            candidate.environmentId === environment.environmentId,
        )
      if (current === undefined || current.state !== 'live') return
      const currentEvidence = Date.parse(current.lastEvidenceTs)
      if (
        Number.isFinite(currentEvidence) &&
        this.deps.clock().getTime() - currentEvidence < idleMs
      ) {
        return
      }
      environment = current
      if (environment.provider !== providerName) {
        await this.store.appendRepo(this.deps.repo, {
          actor: DISPATCHER,
          type: 'orchestrator.sandbox.released',
          payload: {
            operator: environment.operator,
            environmentId: environment.environmentId,
            snapshots: {
              outcome: 'unknown',
              error: `environment owned by provider "${environment.provider}", not the wired provider "${providerName}" — unreachable at idle settlement`,
            },
          },
        })
        report.sandboxIdleStops += 1
        return
      }
      const outcome = await capability.stop({
        operator: environment.operator,
        environmentId: environment.environmentId,
      })
      if (outcome.outcome === 'unsupported') return
      if (outcome.outcome === 'stopped') {
        await this.store.appendRepo(this.deps.repo, {
          actor: DISPATCHER,
          type: 'orchestrator.sandbox.stopped',
          payload: {
            operator: environment.operator,
            environmentId: environment.environmentId,
            reason: 'idle',
          },
        })
        report.sandboxIdleStops += 1
      } else {
        await this.store.appendRepo(this.deps.repo, {
          actor: DISPATCHER,
          type: 'orchestrator.sandbox.released',
          payload: {
            operator: environment.operator,
            environmentId: environment.environmentId,
            snapshots: {
              outcome: 'unknown',
              error: 'environment absent at idle settlement',
            },
          },
        })
        report.sandboxIdleStops += 1
      }
    } catch (error) {
      rethrowAuthorityLapse(error)
      report.sandboxSettleFailures += 1
      report.janitorDiagnostics.push(
        `operator sandbox ${environment.environmentId}: idle settlement failed — ${error instanceof Error || isForgeFailure(error) ? error.message : String(error)}`,
      )
    }
  }

  // ── Background provisioning (durable supervision) ──────────────────────────

  /** The latest `workspace.provision-started` not yet followed by a
   * provisioned/released fact — an open provisioning marker. */
  private openProvisionMarker(events: CurrentBuildFacts): ProvisionMarker | undefined {
    return events.provisionMarker
  }

  /** Liveness of the lease behind an open provision marker: `live` means a
   * fresh heartbeat (someone is provisioning); `expired` means the owner died
   * within the last TTL and is adopted immediately; `absent` means the owner
   * may have crashed between marker and claim — adopted only after the
   * `provisionStaleMs` backstop. */
  private async provisionMarkerLiveness(slug: string): Promise<'live' | 'expired' | 'absent'> {
    const record = await this.store.getBuild(slug)
    if (record?.lease === undefined) return 'absent'
    return new Date(record.lease.expiresAt).getTime() > this.deps.clock().getTime()
      ? 'live'
      : 'expired'
  }

  /** Kick (or defer to) the background provisioning continuation for a remote
   * build with no open workspace. Returns what happened so the caller can
   * report progress without awaiting any of it. */
  private async ensureProvisionContinuation(
    record: BuildRecord,
    events: CurrentBuildFacts,
    tail: 'dispatch' | 'launch',
    seed?: {
      ticket: Ticket
      body: string
      authoredSession?: string
      autoMergeUser?: string
      autoMergeDefaultSeq?: number
      assets?: PinnedAsset[]
    },
  ): Promise<'kicked' | 'in-flight' | 'foreign-live' | 'slot-wait' | 'budget-wait'> {
    const slug = record.slug
    if (!this.accountsAvailable()) return 'in-flight'
    if (this.continuations.has(slug)) return 'in-flight'
    const marker = this.openProvisionMarker(events)
    if (marker !== undefined) {
      const liveness = await this.provisionMarkerLiveness(slug)
      const failedAttempt = events.latestWorkspaceFailureSeq > marker.seq
      if (liveness === 'live') return 'foreign-live'
      if (
        liveness === 'absent' &&
        !failedAttempt &&
        this.deps.clock().getTime() - new Date(marker.ts).getTime() < this.provisionStaleMs
      ) {
        // A lease-less marker is the crash window this backstop exists for:
        // the owner may still be between the append and its claim. A failed
        // attempt (dispatch.failed after the marker) adopts immediately.
        return 'foreign-live'
      }
      // Expired lease, failed attempt, or an old lease-less marker: adopt.
    }
    // A bounded invocation does not start provisioning it has no realistic
    // time left to finish; a later invocation starts it with a full budget.
    // Pure clock arithmetic: nothing is read or written.
    const estimate = this.deps.workspaces.provisionEstimateMs
    if (
      estimate !== undefined &&
      this.tickDeadlineAt !== undefined &&
      this.tickDeadlineAt - this.deps.clock().getTime() < estimate
    ) {
      await this.noteDeferral(
        slug,
        'provision',
        `${Math.max(0, this.tickDeadlineAt - this.deps.clock().getTime())} ms remain but a provision needs about ${estimate} ms`,
      )
      return 'budget-wait'
    }
    // A finished leaf waits for a slot before its continuation reserves one.
    // Nothing is written: the wait costs no attempt and raises no attention.
    if (tail === 'launch' && (await this.leafAdmission(slug)) !== 'admit') return 'slot-wait'
    const branch = record.branch ?? `ab/${slug}`
    const generation = events.workspaceGenerations
    // The latest attempt at this same generation was cut off by a recorded
    // dispatcher teardown and its lease is gone (the liveness gate above):
    // the provider may verify and finish it in place, uncharged.
    const adoptAbandoned = marker?.abandoned === 'teardown' && marker.generation === generation
    if (this.deps.holdsRepoAuthority?.() === false) return 'in-flight'
    await this.store.append(slug, {
      actor: DISPATCHER,
      type: 'workspace.provision-started',
      payload: { provider: this.deps.workspaces.name, branch, generation },
    })
    const entry: ProvisionContinuation = {
      slug,
      instance: `provision-${this.deps.ids('inst')}`,
      controller: new AbortController(),
      promise: Promise.resolve(),
    }
    // Registered synchronously before any await of the continuation itself so
    // a concurrent re-entry defers to it instead of double-kicking.
    this.continuations.set(slug, entry)
    entry.promise = this.runProvisionContinuation(entry, {
      branch,
      generation,
      seed,
      tail,
      adoptAbandoned,
    }).catch(() => {
      // Detached work must never reject into the dispatcher process. Failure
      // recording can itself fail on a store outage; durable boundaries and
      // lease expiry let the next tick repair or retry the unfinished work.
    })
    return 'kicked'
  }

  /** The background continuation: claim and heartbeat the build's execution
   * lease, provision, append the durable fact, then complete the remaining
   * boundaries and launch. Every provider call and boundary write is fenced
   * by the cancellation token, so a superseded supervisor exits without
   * colliding with its replacement. Failures append
   * `dispatch.failed {stage: 'workspace'}` (plus the infrastructure failure
   * when applicable) and stay retryable. */
  private async runProvisionContinuation(
    entry: ProvisionContinuation,
    input: {
      branch: string
      generation: number
      seed?:
        | {
            ticket: Ticket
            body: string
            authoredSession?: string
            autoMergeUser?: string
            autoMergeDefaultSeq?: number
            assets?: PinnedAsset[]
          }
        | undefined
      tail: 'dispatch' | 'launch'
      adoptAbandoned: boolean
    },
  ): Promise<void> {
    const store = this.store
    const { workspaces, config } = this.deps
    const slug = entry.slug
    let leaseClaimed = false
    let heartbeat: ReturnType<typeof setInterval> | undefined
    let boundary: 'workspace' | 'read' | 'dispatch' | 'launch' = 'workspace'
    const stage: EventPayload<'dispatch.failed'>['stage'] = 'workspace'
    try {
      if (entry.controller.signal.aborted) {
        // Signalled before the body even started (teardown raced the kick):
        // exit before claiming anything; stopProvisioning already released
        // the marker's lease so the next supervisor adopts immediately.
        return
      }
      if (await deferMixedVersion(store, slug)) return
      leaseClaimed = await store.claimLease(slug, entry.instance, BUILD_EXECUTION_LEASE_TTL_MS)
      if (!leaseClaimed) return // another live holder — the next tick re-evaluates
      heartbeat = setInterval(() => {
        void store.claimLease(slug, entry.instance, BUILD_EXECUTION_LEASE_TTL_MS).catch(() => {
          // Store unreachable: retry on the next beat; expiry fences.
        })
      }, PROVISION_HEARTBEAT_MS)
      heartbeat.unref?.()
      if (entry.controller.signal.aborted) {
        // Teardown: exit before provisioning. The finally releases the lease,
        // so the next supervisor adopts the marker immediately.
        return
      }
      const events = (await readBuildFacts(store, slug)).value
      if (mixedVersionDeferred(events.state)) {
        await deferMixedVersion(store, slug)
        return
      }
      const priorGenerations = events.workspaceGenerations
      const handle = await this.provisionWorkspace(
        slug,
        {
          // Local providers provision FROM the physical checkout; remote
          // providers ignore the value (their host seams are injected).
          repo: this.deps.checkout ?? this.deps.repo,
          baseBranch:
            events.state.kind === 'node' &&
            (events.state.integration?.cycle || proposeRunDue(events.state.optimization))
              ? input.branch
              : baseBranchOf(events, config),
          branch: input.branch,
          ...(priorGenerations > 0 || input.generation > 0
            ? {
                publication: await this.confirmedWorkspacePublication(events, slug),
                revision:
                  (proposeRunDue(events.state.optimization)
                    ? events.state.optimization?.proposal?.head
                    : undefined) ??
                  events.state.integration?.cycle?.head ??
                  this.recoveryCheckpoint(events),
                generation: Math.max(priorGenerations, input.generation),
              }
            : {}),
          ...(input.adoptAbandoned ? { adoptAbandoned: true } : {}),
          signal: entry.controller.signal,
          onProgress: (progress) => {
            if (entry.controller.signal.aborted) return
            entry.progress = {
              label: describeProvisionProgress(progress),
              since: this.deps.clock().getTime(),
            }
          },
        },
        entry.controller.signal,
      )
      // Providers receive the teardown signal and usually reject promptly, but
      // one that ignores it may still complete: the provisioned fact is then
      // true and welcome even though the signal landed mid-call. The token
      // check below still prevents a superseded supervisor from launching.
      await store.append(slug, {
        actor: DISPATCHER,
        type: 'workspace.provisioned',
        payload: {
          provider: handle.provider,
          ref: handle.ref,
          path: handle.path,
          ...(handle.localPath !== undefined ? { localPath: handle.localPath } : {}),
          remote: workspaces.publication !== undefined,
          branch: handle.branch,
          base: handle.base,
          ...(handle.restorationSkipped?.length
            ? { restorationSkipped: handle.restorationSkipped }
            : {}),
        },
      } satisfies EventWrite<'workspace.provisioned'>)
      // Release before the launch: the launcher re-claims the lease under the
      // runner's own instance. The tiny gap is safe because every downstream
      // action is single-flight in-process and lease-fenced cross-process.
      if (heartbeat !== undefined) {
        clearInterval(heartbeat)
        heartbeat = undefined
      }
      await store.releaseLease(slug, entry.instance)
      leaseClaimed = false
      if (entry.controller.signal.aborted) return
      boundary = 'read'
      const record = await store.getBuild(slug)
      if (record === null) return
      const queued = (await readBuildFacts(store, slug)).value.state.status === 'queued'
      boundary = input.tail === 'dispatch' || queued ? 'dispatch' : 'launch'
      if (boundary === 'dispatch') await this.completeDispatchBoundaries(record, input.seed)
      // Deliberately ungated: admission was decided when this continuation
      // was kicked, and its lease and map entry have held the slot since.
      else if (this.accountsAvailable()) await this.startRunner(slug, emptyTickReport())
    } catch (error) {
      // A lapsed repository lease started nothing: no failure fact. The
      // finally releases the execution lease; the successor adopts the marker.
      if (isRepositoryAuthorityLapse(error)) return
      // Teardown aborted this continuation and already recorded the
      // abandonment; a late provider failure after it is not a new fact, and
      // recording one would charge an attempt and spoil the adoptable marker.
      if (entry.controller.signal.aborted) return
      // Dispatch boundaries own their failure facts and exhaustion repair.
      // A failed tail read/write leaves durable unfinished work for the next
      // tick; it is not another provider workspace failure. Replacement
      // runner launch errors retain the existing infrastructure-budget path.
      if (await this.holdForMissingAccounts(error)) return
      if (boundary === 'read' || boundary === 'dispatch') return
      const events = (await readBuildFacts(store, slug)).value
      // Finishing a teardown-abandoned attempt that turns out unfinishable is
      // uncharged: a teardown abandonment never counts toward
      // `maxInfrastructureAttempts`. The cleanup-required fact still lets the
      // sweep reap and replace it.
      const uncharged = input.adoptAbandoned && error instanceof WorkspaceCleanupRequired
      if (workspaces.recovery !== undefined && !uncharged) {
        const open = openWorkspace(events)
        const latestRef = events.latestRelease
        await this.recordInfrastructureFailure(slug, events, {
          provider: workspaces.name,
          workspaceRef:
            open?.ref ??
            (latestRef?.type === 'workspace.released' && 'ref' in latestRef.payload
              ? latestRef.payload.ref
              : slug),
          operation: 'provision',
          error,
          cleanupPending: true,
        })
      }
      const attempt = events.dispatchFailureCount + 1
      const message = (
        error instanceof Error || isForgeFailure(error) ? error.message : String(error)
      ).trim()
      await store.append(slug, {
        actor: DISPATCHER,
        type: 'dispatch.failed',
        payload: {
          stage,
          attempt,
          error: message || 'dispatch failed without an error message',
        },
      })
    } finally {
      if (heartbeat !== undefined) clearInterval(heartbeat)
      if (leaseClaimed) {
        try {
          await store.releaseLease(slug, entry.instance)
        } catch {
          // Expiry fences an ambiguous release.
        }
      }
      if (this.continuations.get(slug)?.instance === entry.instance) {
        this.continuations.delete(slug)
      }
    }
  }

  /** Await every in-flight provisioning continuation. A test/observability
   * seam — a tick never awaits these; the durable facts remain the contract. */
  async drainProvisioning(): Promise<void> {
    await Promise.allSettled([...this.continuations.values()].map((entry) => entry.promise))
  }

  /** Whether any provisioning continuation is still running in this process.
   * A one-shot invocation consults it to keep awaiting (within its deadline)
   * instead of tearing the continuation down as abandoned. */
  provisioningInFlight(): boolean {
    return this.continuations.size > 0
  }

  /** Teardown: signal every live continuation, then record a durable failure
   * fact for any whose provisioning marker is still open (so the next
   * supervisor adopts it immediately rather than after the crash backstop),
   * then release each one's provisioning lease, in that order. Never awaited
   * by a tick. */
  async stopProvisioning(): Promise<void> {
    this.abortProvisioning()
    // Every signalled continuation, including one that already exited on its
    // abort since `abortProvisioning` ran at a bounded invocation's deadline.
    const entries = [...this.abortedContinuations.values()]
    this.abortedContinuations.clear()
    // Entries settle independently, each keeping fact-then-release order, so
    // one entry whose store call stalls cannot starve the others.
    await Promise.allSettled(
      entries.map(async (entry) => {
        try {
          const events = (await readBuildFacts(this.store, entry.slug)).value
          if (this.openProvisionMarker(events) !== undefined) {
            const attempt = events.dispatchFailureCount + 1
            await this.store.append(entry.slug, {
              actor: DISPATCHER,
              type: 'dispatch.failed',
              payload: {
                stage: 'workspace',
                attempt,
                error: provisioningAbandonmentMessage(
                  entry.progress,
                  entry.abortedAt ?? this.deps.clock().getTime(),
                ),
                abandoned: 'teardown',
              },
            })
          }
        } catch {
          // The durable marker plus the released lease still gate adoption.
        }
        try {
          await this.store.releaseLease(entry.slug, entry.instance)
        } catch {
          // Expiry fences an ambiguous release.
        }
      }),
    )
  }

  /** Synchronously signal every live provisioning continuation. A bounded
   * invocation calls it the moment its work deadline passes, so an aborted
   * provider call is classified as teardown abandonment, never a failure;
   * `stopProvisioning` later records the facts and releases the leases. */
  abortProvisioning(): void {
    for (const entry of this.continuations.values()) {
      this.abortedContinuations.set(entry.instance, entry)
      entry.abortedAt ??= this.deps.clock().getTime()
      entry.controller.abort()
    }
  }
  /** Continuations signalled for teardown whose abandonment `stopProvisioning`
   * has not recorded yet. An aborted continuation removes itself from
   * `continuations` as it exits, so teardown keeps its own record. */
  private readonly abortedContinuations = new Map<string, ProvisionContinuation>()

  // ── a. Janitor (SPEC §15.7, D1) ────────────────────────────────────────────

  /** Plan the janitor selection once per pass (shared by Place 5 `woken`,
   * Place 6 `due`, and the unbounded `janitor`). */
  private async ensureJanitorPlanned(report: TickReport): Promise<JanitorSelection> {
    if (this.janitorPlan !== undefined) return this.janitorPlan
    await this.expandDiscovery()
    const base = this.passStateBase
    const wake = this.tickWake
    const woken = wake === undefined || wake === 'unavailable' ? [] : wake.builds
    const now = (this.tickNow ?? this.deps.clock()).getTime()
    const safety = (base.safetyPolls ?? [])
      .filter(({ at }) => this.tickSafetyIntervalMs <= 0 || Date.parse(at) <= now)
      .map(({ slug }) => slug)
    const slugs = new Set([
      ...this.tickDiscoveryExpansion!,
      ...(base.placePending?.woken ?? []),
      ...this.midPassWokenPending,
      ...base.pending,
      ...(base.retry ?? []),
      ...woken,
      ...this.tickDue,
      ...safety,
      ...this.store.changedBuilds(),
    ])
    const wokenEntries = await this.store.buildEntries([...woken, ...this.midPassWokenPending])
    for (const { digest } of wokenEntries)
      for (const node of digest.nodeTargets ?? []) slugs.add(node)
    const allBuilds = await this.namedEntries(slugs)
    const entries = allBuilds.filter(
      ({ digest }) => isWorkDigest(digest) || digest.integrationAuditPending === true,
    )
    this.janitorEntries = allBuilds
    this.janitorBySlug = new Map(entries.map((entry) => [entry.record.slug, entry]))
    this.nodeChildren = undefined
    const plan = this.planJanitor([...wokenEntries, ...allBuilds], entries)
    this.janitorPlan = plan
    this.carriedWoken = new Set(plan.carriedWoken)
    this.janitorStageStarted = true
    this.midPassWokenPending.clear()
    if (this.wakeDiagnostic !== undefined && !this.wakeDiagnosticReported) {
      this.wakeDiagnosticReported = true
      report.janitorDiagnostics.push(this.wakeDiagnostic)
    }
    return plan
  }

  /** Run one janitor visit (shared by Place 5, Place 6, and unbounded janitor). */
  private async runOneJanitorVisit(
    entry: { record: BuildRecord; digest: BuildDigest },
    report: TickReport,
    launched: Set<string>,
    bounded: boolean,
  ): Promise<'finished' | 'retry'> {
    const { record } = entry
    const recoverReceipts = async (rec: BuildRecord, digest: BuildDigest) => {
      if (!receiptsDue(digest)) return
      try {
        await reportIntegrationFailures(this.store, rec.slug)
      } catch (error) {
        rethrowAuthorityLapse(error)
        report.janitorDiagnostics.push(
          `build ${rec.slug}: integration attention recovery failed — ${String(error)}`,
        )
      }
    }
    this.janitorStarted.add(record.slug)
    const visit: { cursor?: number; changes: ForgeChange[] } = { changes: [] }
    this.visitForgeChanges = visit
    let outcome: 'finished' | 'retry'
    try {
      outcome = await this.janitorPass.visit(record.slug, () =>
        this.janitorVisit(entry, report, launched, bounded, recoverReceipts),
      )
    } finally {
      this.visitForgeChanges = undefined
    }
    if (visit.cursor !== undefined) this.janitorVisitCursors.set(record.slug, visit.cursor)
    if (!(await this.identityDuty(entry)) && outcome === 'finished') outcome = 'retry'
    if (outcome === 'finished') {
      this.janitorFinished.add(record.slug)
      const finishedSeq = Math.max(visit.cursor ?? 0, this.store.lastAppendedSeq(record.slug) ?? 0)
      if (finishedSeq > 0) this.janitorFinishedSeq.set(record.slug, finishedSeq)
      if (this.janitorPlan !== undefined)
        await this.checkUnannounced(record.slug, this.janitorPlan, visit.changes, report)
    }
    return outcome
  }

  private async janitor(
    report: TickReport,
    launched: Set<string>,
    opts: TickOpts = {},
  ): Promise<void> {
    await this.webhookPassHealth(report)
    const plan = await this.ensureJanitorPlanned(report)
    const selected = plan.order
      .map((slug) => this.janitorBySlug.get(slug))
      .filter((entry): entry is NonNullable<typeof entry> => entry !== undefined)
    const recoverReceipts = async (record: BuildRecord, digest: BuildDigest) => {
      if (!receiptsDue(digest)) return
      try {
        await reportIntegrationFailures(this.store, record.slug)
      } catch (error) {
        rethrowAuthorityLapse(error)
        report.janitorDiagnostics.push(
          `build ${record.slug}: integration attention recovery failed — ${String(error)}`,
        )
      }
    }
    for (const { record, digest } of selected)
      if (receiptsDue(digest))
        await this.janitorPass.visit(record.slug, () => {
          enterJanitorOperation('receipt recovery')
          return recoverReceipts(record, digest)
        })
    for (const entry of selected) {
      if (this.outOfBudget(opts)) break
      await this.runOneJanitorVisit(entry, report, launched, false)
    }
    if (this.janitorEntries !== undefined) this.releaseIdentities(this.janitorEntries)
    await this.flushIdentities(true)
  }

  /** The hosted identity-coverage key (#1520); undefined for another source. */
  private identityKey(): IdentityKey | undefined {
    if (this.deps.tickets.name !== 'hosted' && this.deps.tickets.name !== 'database')
      return undefined
    return {
      source: this.deps.tickets.name,
      migrations: this.store.repositoryFacts().ticketMigrations.migrations.length,
    }
  }

  /** Durable identities, with this tick's resolutions over them and its
   * releases removed. */
  private currentIdentities(): TicketStarts['identities'] {
    const identities = { ...this.store.repositoryFacts().ticketStarts.identities }
    for (const slug of this.identityReleased) delete identities[slug]
    for (const [slug, identity] of this.identityOverlay) identities[slug] = identity
    return identities
  }

  /** One visited build's identity duty (#1520): project an open hosted
   * build's canonical identity once in its life with one `get`, or release
   * a terminal build's entry, buffered for one append after the janitor
   * loop. False when the projection failed, was rate limited or met the
   * per-tick cap; the source's health is the gate's to report. */
  private async identityDuty(entry: {
    record: BuildRecord
    digest: BuildDigest
  }): Promise<boolean> {
    if (this.identityKey() === undefined) return true
    const { tickets } = this.deps
    const want = identityNeed(
      entry.record,
      entry.digest,
      this.currentIdentities(),
      this.store.repositoryFacts().ticketMigrations,
      tickets.name,
    )
    if (want.need === 'none') return true
    if (want.need === 'release') {
      this.identityReleased.add(entry.record.slug)
      return true
    }
    return (await this.resolveIdentities([{ slug: entry.record.slug, ref: want.ref }])) === true
  }

  /** Resolve hosted identities live, within the per-tick cap unless
   * `uncapped`, into the overlay and the append buffer. True when every one
   * resolved; false on a failure or the cap; the rate-limit error itself
   * when the source limited. Another error propagates only when `strict`. */
  private async resolveIdentities(
    owed: readonly { slug: string; ref: TicketRef }[],
    { uncapped = false, strict = false } = {},
  ): Promise<boolean | TicketSourceRateLimitError> {
    let complete = true
    for (const { slug, ref } of owed) {
      if (!uncapped && this.identityResolutions >= IDENTITY_RESOLUTIONS_PER_TICK) return false
      this.identityResolutions++
      try {
        const ticket = await this.deps.tickets.get(ref.id)
        this.identityOverlay.set(slug, {
          recorded: ref.id,
          canonical: ticket?.ref.source === this.deps.tickets.name ? ticket.ref.id : ref.id,
        })
        this.identityBuffered.add(slug)
        this.identityReleased.delete(slug)
      } catch (error) {
        rethrowAuthorityLapse(error)
        if (strict) throw error
        if (error instanceof TicketSourceRateLimitError) return error
        complete = false
      }
    }
    return complete
  }

  /** Release only identities confirmed terminal by targeted evidence.
   * An entry absent from this pass is unknown, never completed. Zero reads. */
  private releaseIdentities(
    entries: readonly { record: BuildRecord; digest: BuildDigest }[],
  ): void {
    if (this.identityKey() === undefined) return
    const durable = this.store.repositoryFacts().ticketStarts.identities
    for (const { record, digest } of entries)
      if (durable[record.slug] !== undefined && digest.terminal !== undefined)
        this.identityReleased.add(record.slug)
  }

  /** Append buffered identities and releases in schema-sized batches,
   * guarded by authority. Best effort: on a failure the buffered builds'
   * visits count as unfinished (`fromJanitor`), so they stay owed. */
  private async flushIdentities(fromJanitor = false): Promise<boolean> {
    const durable = this.store.repositoryFacts().ticketStarts.identities
    const identities = [...this.identityBuffered].map((build) => ({
      build,
      ...this.identityOverlay.get(build)!,
    }))
    const released = [...this.identityReleased].filter((slug) => durable[slug] !== undefined)
    if (identities.length === 0 && released.length === 0) return true
    const failed = () => {
      if (fromJanitor) for (const slug of this.identityBuffered) this.janitorFinished.delete(slug)
      return false
    }
    if (this.deps.holdsRepoAuthority?.() === false) return failed()
    try {
      await this.store.ensureRepo(this.deps.repo)
      while (identities.length > 0 || released.length > 0) {
        const batch = identities.splice(0, IDENTITIES_PER_APPEND)
        const releases = released.splice(0, IDENTITY_RELEASES_PER_APPEND)
        await this.store.appendRepo(this.deps.repo, {
          actor: DISPATCHER,
          type: 'ticket.identity-recorded',
          payload: { identities: batch, ...(releases.length > 0 ? { released: releases } : {}) },
        })
        for (const { build } of batch) this.identityBuffered.delete(build)
      }
      this.identityReleased.clear()
      await this.store.refreshJournal()
      return true
    } catch (error) {
      rethrowAuthorityLapse(error)
      return failed()
    }
  }

  /** This pass's webhook delivery health and forge safety-poll interval,
   * from the repository facts the pass already refreshed (#1509). A
   * degradation whose hold ended and that a later delivery proved records
   * its recovery once, and the poll widens again this pass. */
  private async webhookPassHealth(report: TickReport): Promise<void> {
    const now = (this.tickNow ?? this.deps.clock()).getTime()
    let health = webhookDeliveryHealth(this.store.repositoryFacts().webhookDelivery, {
      now,
      forge: this.deps.config.forge,
    })
    if (health.status === 'degraded' && health.recoverable !== undefined) {
      try {
        await this.store.appendRepo(this.deps.repo, {
          actor: DISPATCHER,
          type: 'forge.webhook-recovered',
          payload: { forge: 'github', ...health.recoverable },
        })
        health = { status: 'verified', ...(health.latest ? { latest: health.latest } : {}) }
      } catch (error) {
        rethrowAuthorityLapse(error)
        report.janitorDiagnostics.push(
          `forge webhook delivery recovery not recorded — ${String(error)}`,
        )
      }
    }
    this.tickWebhook = health
    this.tickSafetyIntervalMs = forgeSafetyIntervalMs(
      health.status,
      this.deps.config.policy.forgeSafetyPollSeconds,
    )
  }

  /** Inside a janitor visit, record a forge change it observed and wrote. */
  private noteForgeChange(change: ForgeChange): void {
    this.visitForgeChanges?.changes.push(change)
  }

  /** After a visit only its safety poll selected, while delivery is
   * verified: a change it observed that no matching `forge.signaled` since
   * the build's previous visit announced is an unannounced change, and the
   * threshold's worth within the window degrades delivery (#1509). One tail
   * read from the previous visit's start, only when the visit found a
   * change; an unknown previous visit counts nothing. Best effort: a failed
   * health write never fails the visit or the pass. */
  private async checkUnannounced(
    slug: string,
    plan: JanitorSelection,
    changes: readonly ForgeChange[],
    report: TickReport,
  ): Promise<void> {
    if (this.tickWebhook.status !== 'verified' || changes.length === 0) return
    if (!plan.safetyOnly.has(slug)) return
    const since = previousVisitSeq(this.passStateBase, slug)
    if (since === undefined) return
    try {
      // Uncached: a signal another process appended during this pass counts.
      const signals = (await this.store.getEvents(slug, since, { waitSeconds: 0 })).flatMap(
        (event) => (event.type === 'forge.signaled' ? [event.payload] : []),
      )
      const unmatched = unmatchedChanges(changes, signals)
      if (unmatched.length === 0) return
      const written = await this.store.appendRepo(this.deps.repo, {
        actor: DISPATCHER,
        type: 'forge.webhook-unannounced',
        payload: { forge: 'github', slug, changes: changeKinds(unmatched) },
      })
      // The view folds its own appends, and any another process made.
      const facts = this.store.repositoryFacts().webhookDelivery
      if (facts.degraded !== undefined) return
      const recent = recentUnannounced(facts.unannounced, Date.parse(written.ts))
      if (recent.length < WEBHOOK_UNANNOUNCED_THRESHOLD) return
      const unannounced = recent.slice(-WEBHOOK_UNANNOUNCED_THRESHOLD)
      const degraded = await this.store.appendRepo(this.deps.repo, {
        actor: DISPATCHER,
        type: 'forge.webhook-degraded',
        payload: { forge: 'github', unannounced },
      })
      this.tickWebhook = webhookDeliveryHealth(
        { degraded: { since: degraded.ts, unannounced }, unannounced: [] },
        { now: Date.parse(degraded.ts), forge: this.deps.config.forge },
      )
      report.janitorDiagnostics.push(
        `forge webhook delivery degraded: ${unannounced.length} unannounced changes within 24h (${unannounced
          .map((change) => `${change.slug}: ${change.changes.join(', ')}`)
          .join('; ')}); forge safety poll every pass until delivery is verified again`,
      )
    } catch (error) {
      rethrowAuthorityLapse(error)
      report.janitorDiagnostics.push(
        `build ${slug}: webhook delivery check failed — ${String(error)}`,
      )
    }
  }

  /** This pass's janitor selection from the wake reads `runTick` made. A
   * tick that made none (or whose reads failed) selects every work entry. */
  private planJanitor(
    allBuilds: { record: BuildRecord; digest: BuildDigest }[],
    entries: { record: BuildRecord; digest: BuildDigest }[],
  ): JanitorSelection {
    const digests = new Map(allBuilds.map(({ record, digest }) => [record.slug, digest]))
    return planJanitorSelection({
      previous: this.passStateBase,
      wake: this.tickWake ?? 'unavailable',
      ...(this.tickRepositoryWakeSeq !== undefined
        ? { repositoryWakeSeq: this.tickRepositoryWakeSeq }
        : {}),
      now: (this.tickNow ?? this.deps.clock()).getTime(),
      backstopMs: this.deps.config.policy.dispatchBackstopSeconds * 1000,
      safetyIntervalMs: this.tickSafetyIntervalMs,
      entries: entries.map(({ record, digest }) => ({ slug: record.slug, digest })),
      nodeTargets: (slug) => digests.get(slug)?.nodeTargets ?? [],
      due: [...new Set([...this.tickDue, ...this.store.changedBuilds()])],
      ...(this.identityKey() !== undefined ? { identity: this.identityKey()! } : {}),
    })
  }

  /** One build's janitor visit, metered per operation (#1481). */
  private async janitorVisit(
    entry: { record: BuildRecord; digest: BuildDigest },
    report: TickReport,
    launched: Set<string>,
    bounded: boolean,
    recoverReceipts: (record: BuildRecord, digest: BuildDigest) => Promise<void>,
  ): Promise<'finished' | 'retry'> {
    const { record, digest } = entry
    if (this.boundedListings && (await this.checkCompatibility(entry))) return 'finished'
    // `retry` keeps the build pending for the next pass (#1493): a transient
    // deferral, or a live execution lease on a build the forge safety poll
    // does not revisit anyway (a lease release writes no event).
    let outcome: 'finished' | 'retry' = 'finished'
    await withForgeRequestContext({ build: record.slug }, async () => {
      if (bounded && receiptsDue(digest)) {
        enterJanitorOperation('receipt recovery')
        await recoverReceipts(record, digest)
        enterJanitorOperation('build read')
      }
      let previous: BuildState['janitor']
      // The stage in progress, named if this attempt's failure escalates.
      let operation: JanitorOperation = 'build state read'
      let attempted = false
      let failed = false
      try {
        // Once a record is known, contain its complete janitor path: loading
        // and reducing facts, cleanup, forge/ticket calls, and store writes.
        // Existing partial facts leave the same work due on the next tick.
        const initialFacts = await this.store.buildFacts(record.slug)
        let { state, workspace, log } = initialFacts
        if (this.visitForgeChanges !== undefined)
          this.visitForgeChanges.cursor ??= initialFacts.state.lastSeq
        previous = state.janitor
        // A node's janitor acknowledges every pending control itself, a
        // cancelling resume included; a leaf's resume that only cancelled a
        // never-acknowledged pause holds nothing back and waits out backoff.
        const commands = state.kind === 'node' ? state.pendingCommands : actionableCommands(state)
        const controlDue =
          commands.length > 0 ||
          state.discardRequest !== undefined ||
          (state.declined !== undefined && state.status !== 'done') ||
          (state.pr &&
            state.landing?.command &&
            state.landing.command.seq !== state.landing.acknowledgedSeq)
        // Every tick, independent of janitor backoff and idle node polling: an
        // hours budget must fire on a node with no other activity.
        if (state.optimization !== undefined && !mixedVersionDeferred(state)) {
          enterJanitorOperation('optimization')
          // The node's related builds, settled attempts included (#1512).
          const attempts = await this.relatedEntries({ childrenOf: record.slug })
          const builds = this.boundedListings
            ? await this.compatibleAttempts(record.slug, attempts)
            : attempts
          const deps = {
            store: this.store,
            clock: this.deps.clock,
            migrations: this.store.repositoryFacts().ticketMigrations,
            ticketSource: this.deps.tickets.name,
          }
          // Merges no settlement or marker recorded first, so a stopped
          // node's enforcer and completion see them as they are.
          if (await reconcileMergedAttempts(deps, record, state, builds))
            state = (await this.store.buildFacts(record.slug)).state
          // The active-hours clock: attempt runs since the last pass, and a
          // stopped node's one settlement, ahead of every early return.
          try {
            if (await recordOptimizationActivity(deps, record, state, builds))
              state = (await this.store.buildFacts(record.slug)).state
          } catch (error) {
            if (
              !(error instanceof BuildDigestCapabilityError) &&
              !(error instanceof ExecutionFactsMissingError)
            )
              throw error
            report.janitorDiagnostics.push(
              `build ${record.slug}: optimization activity not recorded — ${error.message}`,
            )
          }
          if (await enforceOptimizationStop(deps, record, state, builds))
            state = (await this.store.buildFacts(record.slug)).state
          enterJanitorOperation('build read')
        }
        // Read the clock only inside an episode, as before episodes could escalate.
        if (!controlDue && previous && !janitorDue(previous, this.deps.clock())) return
        if (mixedVersionDeferred(state)) {
          await deferMixedVersion(this.store, record.slug)
          return
        }
        // Independent of idle polling: a pending re-acceptance is read from
        // reduced state, so it survives a crash after `spec.revised`.
        if (objectiveAcceptancePending(state)) {
          enterJanitorOperation('optimization')
          if (await this.acceptRevisedObjective(record, state, report))
            state = (await this.store.buildFacts(record.slug)).state
          enterJanitorOperation('build read')
        }
        // An optimization node's pending rejected-role moves are a
        // post-terminal duty, like attachment reclaim: they run for open,
        // aborted and completed nodes alike, ahead of every early return.
        // Control commands go first, so a tracker refusing the move never
        // blocks an abort.
        if (state.kind === 'node' && state.optimization?.rejections.length && !controlDue) {
          operation = 'attempt rejection'
          enterJanitorOperation('attempt rejection')
          attempted = true
          if (await this.sweepAttemptRejections(record, state))
            state = (await this.store.buildFacts(record.slug)).state
          // A completed node polled only for this duty has nothing else due.
          if (
            state.status === 'done' &&
            digest.reclaimPending !== true &&
            digest.releasePending !== true &&
            digest.integrationAuditPending !== true
          )
            return
        }
        const executionLeaseLive = this.hasLiveExecutionLease(record)
        attempted = !executionLeaseLive
        if (executionLeaseLive && !waitsOnForge(digest)) outcome = 'retry'
        // Raw history, read at most once and only by a branch that acts on it:
        // the facts above answer every quiet-path question without it.
        let loaded: CurrentBuildFacts | undefined
        const history = async (): Promise<CurrentBuildFacts> => {
          loaded ??= (await readBuildFacts(this.store, record.slug)).value
          return loaded
        }
        // An ended execution's open sessions would hold the leaf's landing
        // decision; settle them in place before anything below reads it.
        if (
          state.kind !== 'node' &&
          initialFacts.open === null &&
          !executionLeaseLive &&
          !launched.has(record.slug) &&
          state.sessions.open.length > 0 &&
          state.executions.length > 0
        ) {
          const prior = operation
          operation = 'session settlement'
          const priorOp = enterJanitorOperation('session settlement')
          const facts = await this.store.buildFacts(record.slug)
          // A done or aborted build resumes nothing: no decision is needed
          // to end what its ended execution left open.
          const terminal = facts.state.status === 'done' || facts.state.status === 'aborted'
          const decision = terminal
            ? undefined
            : await this.decideBuild(record.slug, facts.state, facts.log, report)
          if (
            (terminal || decision !== undefined) &&
            (await this.settleEndedExecutionSessions(record.slug, facts, decision))
          )
            ({ state, log } = await this.store.buildFacts(record.slug))
          operation = prior
          if (priorOp !== undefined) enterJanitorOperation(priorOp)
        }
        const pollStart = state
        const pollChildren =
          state.kind === 'node' ? await this.nodePollingChildren(record.slug) : []
        const pollKey = nodeActivityKey(state, pollChildren)
        const pollSchedule =
          state.kind === 'node' && !nodePollingUnsettled(state)
            ? nodePollingSchedule(
                state,
                pollKey,
                this.deps.config.policy,
                this.deps.clock(),
                executionLeaseLive ||
                  initialFacts.open !== null ||
                  initialFacts.publication.pending() ||
                  initialFacts.publication.abandonedPending() ||
                  undefined,
              )
            : undefined
        if (
          state.kind === 'node' &&
          !controlDue &&
          digest.releasePending !== true &&
          pollSchedule &&
          !pollSchedule.due
        ) {
          attempted = false
          return
        }
        let incompleteObservation = false
        const diagnosticsBefore = report.janitorDiagnostics.length
        const completeNodePoll = async () => {
          enterJanitorOperation('node poll checkpoint')
          if (
            pollStart.kind !== 'node' ||
            !pollStart.nodeOpened ||
            incompleteObservation ||
            executionLeaseLive ||
            report.janitorDiagnostics.length !== diagnosticsBefore ||
            this.outOfBudget(this.tickOpts)
          )
            return
          const current = (await this.store.buildFacts(record.slug)).state
          if (nodePollingUnsettled(current) && current.status !== 'done') return
          const children = await this.nodePollingChildren(record.slug, true)
          const key = nodeActivityKey(current, children)
          // A command or child event arriving during observation stays due.
          const commandTypes = [
            'build.land-requested',
            'build.hold-requested',
            'node.restack-requested',
            'escalation.answered',
            'node.parent-requested',
          ]
          if (
            commandTypes.some(
              (type) => current.pollingActivity?.[type] !== pollStart.pollingActivity?.[type],
            ) ||
            nodeActivityKey(pollStart, children) !== pollKey
          )
            return
          const now = this.deps.clock().toISOString()
          const previousCheck = current.nodePolling
          if (!nodePollingCheckpointRequired(current, key, this.deps.config.policy, new Date(now)))
            return
          await this.store.appendIfCurrent(record.slug, current.lastSeq, {
            actor: DISPATCHER,
            type: 'node.poll-checked',
            payload: {
              activityKey: key,
              unchangedSince: nodePollingEvidenceValid(
                current,
                key,
                this.deps.config.policy,
                new Date(now),
              )
                ? previousCheck!.unchangedSince
                : now,
              nodeIdleAfterSeconds: this.deps.config.policy.nodeIdleAfterSeconds,
              nodeIdlePollSeconds: this.deps.config.policy.nodeIdlePollSeconds,
            },
          })
        }
        let observedPr: Awaited<ReturnType<Forge['getPrState']>> | undefined
        // A replacement head is followed first by a forge read and cancellation,
        // ahead of node cascade, controls, or any other action for this build.
        if (
          state.status !== 'done' &&
          state.status !== 'aborted' &&
          state.prState === 'open' &&
          state.pr &&
          state.landing?.native?.operation
        ) {
          operation = 'native auto-merge cancellation'
          enterJanitorOperation('native auto-merge cancellation')
          const path = this.forgeWorkspacePathOf(workspace)
          const observed = await this.deps.forge.getPrState(path, state.pr.number)
          observedPr = observed
          if (observed.state !== 'open') {
            await this.checkPr(
              record,
              {
                history,
                workspace,
                executionOpen: initialFacts.open !== null,
                observed: (pr) => {
                  incompleteObservation ||= pr.state === 'open' && pr.mergeable === null
                },
              },
              state,
              report,
              launched,
              executionLeaseLive,
              observedPr,
            )
            return
          }
          const result =
            observed.nativeAutoMerge === false
              ? { kind: 'applied' as const }
              : await this.deps.forge.setAutoMerge(path, state.pr.number, false)
          if (result.kind !== 'applied')
            throw new Error('Replacement-head native cancellation unconfirmed')
          observedPr = { ...observed, nativeAutoMerge: false }
        }
        // Pipeline/ticket/workspace state is settled, but release-asset cleanup
        // has its own crash window after build.completed. Revisit only pending
        // hosted handles; this never relaunches a runner or consumes capacity.
        if (
          state.kind === 'node' &&
          state.integration?.landing?.operation &&
          !state.integration.audit
        ) {
          operation = 'integration landing audit'
          enterJanitorOperation('integration landing audit')
          await this.withKernelRepository((path) =>
            auditIntegrationLanding({
              store: this.store,
              forge: this.kernelForge(),
              exec: this.kernelForge().kernelExec ?? this.deps.exec,
              workspacePath: path,
              slug: record.slug,
              id: this.deps.ids('esc'),
            }),
          )
        }
        if (state.status === 'done') {
          // A merged build's workspace release is a post-terminal duty: its
          // completion never waited on it (§15.7).
          if (digest.releasePending === true && state.prState === 'merged' && !executionLeaseLive) {
            operation = 'merged workspace release'
            enterJanitorOperation('workspace release')
            await this.releaseMergedWorkspace(
              record,
              state.mergedSha !== undefined ? { sha: state.mergedSha } : {},
              this.forgeWorkspacePathOf(workspace),
            )
          }
          if (digest.reclaimPending === true) {
            operation = 'PR attachment reclaim'
            enterJanitorOperation('attachment reclaim')
            await this.reclaimPrAttachments(record.slug, await history())
          }
          return
        }
        if (state.kind === 'node' && state.status !== 'aborted') {
          const command =
            state.pendingCommands.find((c) => c.command === 'abort') ?? state.pendingCommands.at(0)
          if (command !== undefined && !executionLeaseLive) {
            operation = 'control command'
            enterJanitorOperation('control command')
            await this.store.append(record.slug, {
              actor: DISPATCHER,
              type:
                command.command === 'abort'
                  ? 'build.aborted'
                  : command.command === 'pause'
                    ? 'build.paused'
                    : 'build.resumed',
              payload: {},
            })
            if (command.command === 'abort') {
              // The abort ended the janitor episode (§15.5).
              previous = undefined
              operation = 'abort cleanup'
              enterJanitorOperation('cleanup')
              await this.cleanupAborted(record, await history(), report)
            }
            return
          }
          if (state.nodeOpened) {
            operation = 'target observation'
            enterJanitorOperation('target observation')
            let primed = false
            if (
              record.branch &&
              state.baseBranch &&
              !((state.status === 'paused' || janitorBlocked(state)) && !state.pr)
            ) {
              primed = await this.primeNodeReads(record, state, report)
            }
            if (
              primed &&
              state.pr &&
              (
                await this.deps.forge.getPrState(
                  this.deps.checkout ?? this.deps.repo,
                  state.pr.number,
                )
              ).state !== 'open'
            ) {
              operation = 'PR check'
              enterJanitorOperation('PR check')
              await this.checkPr(
                record,
                {
                  history,
                  workspace,
                  executionOpen: initialFacts.open !== null,
                  observed: (pr) => {
                    incompleteObservation ||= pr.state === 'open' && pr.mergeable === null
                  },
                },
                state,
                report,
                launched,
                executionLeaseLive,
              )
              await completeNodePoll()
              return
            }
            const previousParent = state.baseBranch
            enterJanitorOperation('ticket target observation')
            await this.observeTicketTarget(record, state, report)
            loaded = undefined
            ;({ state, workspace, log } = await this.store.buildFacts(record.slug))
            enterJanitorOperation('target observation')
            if (record.branch && state.baseBranch && previousParent !== state.baseBranch) {
              await this.primeNodeReads(record, state, report)
            }
          }
          if ((state.status === 'paused' || janitorBlocked(state)) && !state.pr) return
          // A merged PR has nothing left to restack onto the target.
          if (state.nodeOpened && state.baseBranch && state.prState !== 'merged') {
            operation = 'target observation'
            enterJanitorOperation('target observation')
            if (
              await this.observeTarget(
                record.slug,
                state.baseBranch,
                log.restack.target?.sha,
                report,
              )
            ) {
              loaded = undefined
              ;({ state, workspace, log } = await this.store.buildFacts(record.slug))
            }
          }
          if (
            state.nodeOpened &&
            state.status !== 'paused' &&
            (!janitorBlocked(state) || integrationFailed(state)) &&
            state.prState !== 'merged' &&
            state.prState !== 'closed' &&
            !executionLeaseLive
          ) {
            operation = 'node cascade'
            enterJanitorOperation('node integration preparation')
            await this.prepareIntegration(record, state, report, launched, {
              refreshOnly: true,
            })
            ;({ state, workspace, log } = await this.store.buildFacts(record.slug))
            enterJanitorOperation('node cascade')
            // In-flight work is never cancelled at the janitor's cut: the
            // node transaction answers to the invocation budget.
            await this.cascadeNode(record, state, report, launched, this.tickOpts)
            loaded = undefined
            ;({ state, workspace, log } = await this.store.buildFacts(record.slug))
          }
          if (state.nodeOpened && !executionLeaseLive) {
            operation = 'node integration'
            enterJanitorOperation('node integration')
            await this.prepareIntegration(record, state, report, launched)
            loaded = undefined
            ;({ state, workspace, log } = await this.store.buildFacts(record.slug))
          }
          if (state.nodeOpened !== undefined && state.pr === undefined) {
            operation = 'empty node poll'
            enterJanitorOperation('empty node poll')
            await this.pollEmptyNode(record, state)
            await completeNodePoll()
            return
          }
        }
        // The dispatcher acknowledges any leaf abort with no runner to hear
        // it: queued, paused or blocked with no live execution lease. The
        // lease sweep and startup resume stand aside for the same builds, so
        // no workspace is provisioned and no runner started just to
        // acknowledge. Abort is destructive human judgment and therefore
        // outranks a queued discard when both requests raced into the same
        // stream.
        if (!executionLeaseLive && dispatcherAcknowledgesAbort(state)) {
          enterJanitorOperation('cleanup')
          await this.store.append(record.slug, {
            actor: DISPATCHER,
            type: 'build.aborted',
            payload: {},
          } satisfies EventWrite<'build.aborted'>)
          // The abort ended the janitor episode (§15.5).
          previous = undefined
          // The view folded the acknowledgement it just appended.
          loaded = undefined
          operation = 'abort cleanup'
          enterJanitorOperation('cleanup')
          await this.cleanupAborted(record, await history(), report)
          return
        }
        // Discard is a queued-only recovery control. A request that raced with
        // runner attachment is deliberately inert: it must never tear a live
        // runner's workspace down or return its ticket for a duplicate build.
        if (
          !executionLeaseLive &&
          janitorStatus(state) === 'queued' &&
          state.discardRequest !== undefined
        ) {
          operation = 'discard cleanup'
          enterJanitorOperation('cleanup')
          await this.cleanupDiscarded(record, await history(), report)
          return
        }
        if (!executionLeaseLive && state.status === 'aborted') {
          operation = 'abort cleanup'
          enterJanitorOperation('cleanup')
          await this.cleanupAborted(record, await history(), report)
          return
        }
        if (!executionLeaseLive && state.declined !== undefined) {
          operation = 'decline settlement'
          enterJanitorOperation('cleanup')
          await this.settleDeclinedAttempt(record, await history())
          return
        }
        operation = 'target observation'
        if (state.kind !== 'node' && state.status !== 'aborted') {
          enterJanitorOperation('ticket target observation')
          await this.observeTicketTarget(record, state, report)
        }
        enterJanitorOperation('target observation')
        if (
          state.kind !== 'node' &&
          state.status !== 'aborted' &&
          janitorStatus(state) !== 'queued' &&
          // A merged PR has nothing left to restack onto the target.
          state.prState !== 'merged'
        ) {
          const branch = await readBuildSelector(this.store, record.slug, 'baseBranch')
          if (branch !== undefined) {
            if (await this.observeTarget(record.slug, branch, log.restack.target?.sha, report)) {
              loaded = undefined
              ;({ state, workspace, log } = await this.store.buildFacts(record.slug))
            }
          }
        }
        if (
          state.kind !== 'node' &&
          janitorStatus(state) !== 'queued' &&
          state.status !== 'aborted' &&
          state.prState !== 'merged' &&
          state.prState !== 'closed'
        ) {
          enterJanitorOperation('target distance')
          const facts = await this.store.buildFacts(record.slug)
          const target = facts.log.restack.target
          if (target && target.branch === facts.state.baseBranch) {
            let sample = {
              branch: target.branch,
              sha: target.sha,
              head: null,
              count: null,
            } as EventPayload<'target.distance'>
            try {
              sample = await sampleTargetDistance({
                ...target,
                buildBranch: record.branch ?? `ab/${record.slug}`,
                ...(facts.workspace && !isRemoteWorkspace(facts.workspace)
                  ? { localPath: this.forgeWorkspacePathOf(facts.workspace) }
                  : {}),
                exec: this.deps.exec,
                forge: this.deps.forge,
              })
            } catch (error) {
              rethrowAuthorityLapse(error)
              if (janitorDeferral(error)) throw error
              if (facts.log.restack.distance?.count != null)
                report.janitorDiagnostics.push(
                  `build ${record.slug}: target distance failed — ${error instanceof Error ? error.message : String(error)}`,
                )
            }
            const current = await this.store.buildFacts(record.slug)
            if (
              current.state.status !== 'done' &&
              current.state.status !== 'aborted' &&
              current.state.prState !== 'merged' &&
              current.state.prState !== 'closed' &&
              current.state.baseBranch === target.branch &&
              current.log.restack.target?.sha === target.sha &&
              current.log.restack.completedAt === facts.log.restack.completedAt &&
              current.state.implement.commits?.head === facts.state.implement.commits?.head &&
              (current.log.restack.distance?.branch !== sample.branch ||
                current.log.restack.distance?.sha !== sample.sha ||
                current.log.restack.distance?.head !== sample.head ||
                current.log.restack.distance?.count !== sample.count)
            ) {
              await this.store.append(record.slug, {
                actor: DISPATCHER,
                type: 'target.distance',
                payload: sample,
              })
              loaded = undefined
            }
          }
        }
        if (state.pr) {
          operation = 'PR check'
          enterJanitorOperation('PR check')
          await this.checkPr(
            record,
            {
              history,
              workspace,
              executionOpen: initialFacts.open !== null,
              observed: (pr) => {
                incompleteObservation ||= pr.state === 'open' && pr.mergeable === null
              },
            },
            state,
            report,
            launched,
            executionLeaseLive,
            observedPr,
          )
        }
        await completeNodePoll()
      } catch (error) {
        // A lapsed repository lease is not this build's janitor failure.
        if (isRepositoryAuthorityLapse(error)) {
          attempted = false
          throw error
        }
        // The guarded forge already recorded a classified rate limit as repository
        // degradation; like the cooldown that follows it, it neither starts nor ages
        // this build's janitor episode.
        if (janitorDeferral(error)) {
          attempted = false
          outcome = 'retry'
          if (isRecoveryDeferred(error))
            await this.noteDeferral(
              record.slug,
              recoveryStepOf(error) ?? 'cleanup',
              errorText(error),
            )
          return
        }
        if (error instanceof MixedVersionDeferral) {
          attempted = false
          return
        }
        failed = true
        enterJanitorOperation('episode settlement')
        failJanitorVisit()
        const message =
          error instanceof Error || isForgeFailure(error) ? error.message : String(error)
        await recordJanitorFailure(
          this.store,
          record.slug,
          previous,
          message,
          this.deps.clock(),
          this.deps.config.policy,
          operation,
        )
        report.janitorFailed += 1
        report.janitorDiagnostics.push(`build ${record.slug}: janitor failed — ${message}`)
      } finally {
        if (attempted && !failed && previous) {
          enterJanitorOperation('episode settlement')
          await this.store.append(record.slug, {
            actor: DISPATCHER,
            type: 'build.janitor-recovered',
            payload: {},
          })
        }
      }
    })
    return outcome
  }

  /** The intake preflight's dependency listing (#1409). In a bounded pass the
   * listing is unfiltered, so each ready ticket's blocker build is checked
   * and a deferred one dropped (an older generation may then answer, as in
   * the filtered listing). `decidable` tells whether a build may count as
   * built: one with decisive facts only once checked. Unbounded, the listing
   * is already filtered and returned as is. */
  private async compatibleBlockers(
    entries: { record: BuildRecord; digest: BuildDigest }[],
    ready: readonly Ticket[],
    identity: (ref: TicketRef, build?: string) => string,
  ): Promise<{
    entries: { record: BuildRecord; digest: BuildDigest }[]
    decidable: (slug: string, digest: BuildDigest) => boolean
  }> {
    if (!this.boundedListings) return { entries, decidable: () => true }
    const kept = [...entries]
    const checked = new Set<string>()
    for (const ticket of ready)
      for (const id of ticket.blockedBy ?? [])
        for (;;) {
          const build = blockerBuild(kept, ticket.ref.source, id, identity)
          if (build === undefined || typeof build === 'string' || checked.has(build.record.slug))
            break
          if (!(this.boundedListings && (await this.checkCompatibility(build)))) {
            checked.add(build.record.slug)
            break
          }
          kept.splice(kept.indexOf(build as (typeof kept)[number]), 1)
        }
    return {
      entries: kept,
      decidable: (slug, digest) =>
        (digest.compatibility?.decisiveFacts ?? 0) === 0 || checked.has(slug),
    }
  }

  /** `builds` without the mixed-version deferred builds targeting `node`, in
   * a bounded pass (#1409): the optimization duties decide and write for a
   * node's attempt builds, and its unfiltered related builds must not hand them a
   * build this runtime cannot decide. Reads only attempts with decisive facts,
   * at most once a pass. */
  private async compatibleAttempts(
    node: string,
    builds: { record: BuildRecord; digest: BuildDigest }[],
  ): Promise<{ record: BuildRecord; digest: BuildDigest }[]> {
    if (!this.boundedListings) return builds
    const kept: { record: BuildRecord; digest: BuildDigest }[] = []
    for (const entry of builds)
      if (
        !digestNodeTargets(entry.digest).includes(node) ||
        !(this.boundedListings && (await this.checkCompatibility(entry)))
      )
        kept.push(entry)
    return kept
  }

  /** Priming saves requests but must not block parent recovery or ordinary observations. */
  private async primeNodeReads(
    record: BuildRecord,
    state: BuildState,
    report: TickReport,
  ): Promise<boolean> {
    if (!this.deps.forge.primeNodeReads || !record.branch || !state.baseBranch) return false
    try {
      await this.deps.forge.primeNodeReads({
        workspacePath: this.deps.checkout ?? this.deps.repo,
        parent: state.baseBranch,
        head: record.branch,
        ...(state.pr ? { prNumber: state.pr.number } : {}),
      })
      return true
    } catch (error) {
      rethrowAuthorityLapse(error)
      if (janitorDeferral(error)) throw error
      report.janitorDiagnostics.push(
        `build ${record.slug}: node read priming failed — ${error instanceof Error || isForgeFailure(error) ? error.message : String(error)}`,
      )
      return false
    }
  }

  private parentContext(): ParentContext {
    return {
      store: this.store,
      source: this.deps.tickets,
      repo: this.deps.repo,
      root: this.deps.config.baseBranch,
      configuredSource: this.deps.config.tickets.source,
      supportsRetarget: async () =>
        !!this.deps.forge.retargetPr && !!this.deps.forge.inspectLandingPr,
    }
  }

  /** Tracker observation can withhold a new parent, but cannot stop recovery
   * against the durable effective parent or observation of terminal PRs. */
  private async observeTicketTarget(record: BuildRecord, state: BuildState, report: TickReport) {
    try {
      if (state.kind === 'node') await this.observeNodeParent(record, state, report)
      else await this.observeWorkTarget(record, state, report)
    } catch (error) {
      rethrowAuthorityLapse(error)
      report.janitorDiagnostics.push(
        `build ${record.slug}: ticket target observation failed — ${error instanceof Error || isForgeFailure(error) ? error.message : String(error)}`,
      )
    }
  }

  private async clearParentRejection(record: BuildRecord, ticket: Ticket) {
    const state = (await this.store.buildFacts(record.slug)).state
    if (!state.nodeRestack?.parentRejection) return
    await this.store.appendIfCurrent(record.slug, state.lastSeq, {
      actor: DISPATCHER,
      type: 'node.parent-rejection-cleared',
      payload: { revision: ticket.revision, target: ticket.target ?? null },
    })
  }

  private async rejectParent(
    record: BuildRecord,
    ticket: Ticket,
    reason: string,
    report: TickReport,
  ) {
    const rejection = {
      revision: ticket.revision,
      target: ticket.target ?? null,
      reason,
    }
    const state = (await this.store.buildFacts(record.slug)).state
    if (!sameParentRejection(state.nodeRestack?.parentRejection, rejection)) {
      await this.store.append(record.slug, {
        actor: DISPATCHER,
        type: 'node.parent-rejected',
        payload: rejection,
      })
      this.noteTicketTargetChange(ticket)
    }
    report.janitorDiagnostics.push(`build ${record.slug}: ${reason}`)
  }

  /** A ticket's observed target change counts only on the GitHub ticket
   * source, whose issue edits a webhook announces (#1509). */
  private noteTicketTargetChange(ticket: Ticket): void {
    if (this.deps.config.tickets.source !== 'github') return
    this.noteForgeChange({ kind: 'ticket-target', source: 'github', id: ticket.ref.id })
  }

  private async observeWorkTarget(record: BuildRecord, state: BuildState, report: TickReport) {
    if (!record.ticket) return
    const ticket = await this.deps.tickets.get(await this.currentTicketId(record))
    if (!ticket) {
      report.janitorDiagnostics.push(
        `build ${record.slug}: claimed ticket cannot be read; frozen work target retained`,
      )
      return
    }
    const effective = state.target
      ? resolveTicketRef(
          this.store.repositoryFacts().ticketMigrations,
          state.target.ticket,
          this.deps.tickets.name,
          record.slug,
        ).id
      : undefined
    const canonical =
      effective && this.deps.config.tickets.source === 'hosted'
        ? ((await this.deps.tickets.get(effective))?.ref.id ?? effective)
        : effective
    if (ticket.target !== canonical)
      await this.rejectParent(
        record,
        ticket,
        'changing a claimed work ticket target requires abort and re-dispatch',
        report,
      )
    else await this.clearParentRejection(record, ticket)
  }

  /** Provider edits and interrupted caller writes converge through this same
   * durable path, independently of ticket readiness or caller liveness. */
  private async observeNodeParent(record: BuildRecord, state: BuildState, report: TickReport) {
    if (!record.ticket) return
    if (nodeParentBusy(state)) return
    if (
      state.pr &&
      (await this.deps.forge.getPrState(this.deps.checkout ?? this.deps.repo, state.pr.number))
        .state !== 'open'
    )
      return
    const node = state.nodeRestack
    if (node?.parentChange) {
      // Replay is frozen until its receipt, including through reconcile and
      // lease loss. Later source edits wait for both Git and PR acknowledgement.
      const move = node.parentChange
      if (node.parentReplay !== move.id) return
      const forge = this.deps.forge
      if (state.pr && node.parentPr !== move.id) {
        const path = this.deps.checkout ?? this.deps.repo
        if ((await forge.getPrState(path, state.pr.number)).state !== 'open') return
        const cancelled = await forge.setAutoMerge(path, state.pr.number, false)
        if (cancelled.kind !== 'applied') return
        await forge.retargetPr!(path, state.pr.number, move.next.branch)
        const inspected = await forge.inspectLandingPr!(path, state.pr.number)
        if (
          !inspected.open ||
          inspected.base !== move.next.branch ||
          inspected.head !== record.branch ||
          inspected.headSha !== node.inventory?.head
        )
          throw new Error('parent PR acknowledgement disagrees with effective target')
        await this.store.append(record.slug, {
          actor: DISPATCHER,
          type: 'node.parent-pr-retargeted',
          payload: { id: move.id, base: move.next.branch },
        })
      }
      await this.store.append(record.slug, {
        actor: DISPATCHER,
        type: 'node.parent-completed',
        payload: { id: move.id },
      })
      this.integrationInputs = undefined
      this.integrationPublicationInputs = undefined
      return
    }
    const ticket = await this.deps.tickets.get(await this.currentTicketId(record))
    if (!ticket) throw new Error('node ticket cannot be read; parent observation failed closed')
    const desired = ticket.target ?? null
    const request = node?.parentRequest
    const effective = state.target
      ? resolveTicketRef(
          this.store.repositoryFacts().ticketMigrations,
          state.target.ticket,
          this.deps.tickets.name,
          record.slug,
        ).id
      : undefined
    const canonical =
      effective && this.deps.config.tickets.source === 'hosted'
        ? ((await this.deps.tickets.get(effective))?.ref.id ?? effective)
        : effective
    if (!request && desired === (canonical ?? null)) {
      await this.clearParentRejection(record, ticket)
      return
    }
    // Settle the current writer before sampling any new destination.
    if (node?.active || state.sessions.open.length || this.hasLiveExecutionLease(record)) return
    const holder = this.deps.ids('parent-writer')
    if (!(await this.store.claimNodeWriter(record.slug, holder, 60_000))) return
    try {
      state = (await this.store.buildFacts(record.slug)).state
      if (
        nodeParentBusy(state) ||
        state.nodeRestack?.active ||
        state.nodeRestack?.parentChange ||
        state.nodeRestack?.parentRequest?.id !== request?.id
      )
        return
      if (
        request &&
        desired !==
          (request.next.target
            ? resolveTicketRef(
                this.store.repositoryFacts().ticketMigrations,
                request.next.target.ticket,
                this.deps.tickets.name,
                record.slug,
              ).id
            : null)
      ) {
        await this.store.appendIfCurrent(record.slug, state.lastSeq, {
          actor: DISPATCHER,
          type: 'node.parent-cancelled',
          payload: {
            id: request.id,
            reason: 'source readback does not confirm requested target',
          },
        })
        return
      }
      let next: EventPayload<'node.parent-accepted'>['next']
      try {
        next = await validateNodeParent(this.parentContext(), record, ticket)
        if (
          request &&
          (next.branch !== request.next.branch || next.target?.build !== request.next.target?.build)
        )
          throw new Error('destination generation changed; retry target update')
      } catch (error) {
        rethrowAuthorityLapse(error)
        if (request)
          await this.store.append(record.slug, {
            actor: DISPATCHER,
            type: 'node.parent-cancelled',
            payload: { id: request.id, reason: String(error) },
          })
        await this.rejectParent(
          record,
          ticket,
          error instanceof Error || isForgeFailure(error) ? error.message : String(error),
          report,
        )
        return
      }
      if (state.pr) {
        const path = this.deps.checkout ?? this.deps.repo
        if ((await this.deps.forge.getPrState(path, state.pr.number)).state !== 'open') return
        if ((await this.deps.forge.setAutoMerge(path, state.pr.number, false)).kind !== 'applied')
          return
      }
      if (!(await this.store.renewNodeWriter(record.slug, holder))) return
      const move = {
        id: request?.id ?? this.deps.ids('node-parent'),
        old: { target: state.target ?? null, branch: state.baseBranch! },
        next,
        revision: ticket.revision,
      }
      const accepted = await this.store.appendIfCurrent(record.slug, state.lastSeq, {
        actor: DISPATCHER,
        type: 'node.parent-accepted',
        payload: move,
      })
      // A source edit the tracker made, not a requested move.
      if (accepted !== null && request === undefined) this.noteTicketTargetChange(ticket)
      this.integrationInputs = undefined
      this.integrationPublicationInputs = undefined
    } finally {
      await this.store.releaseNodeWriter(record.slug, holder)
    }
  }

  private async observeTarget(
    slug: string,
    branch: string,
    _previous: string | undefined,
    report: TickReport,
  ): Promise<boolean> {
    try {
      const sha = await this.baseSha(branch)
      return (
        (await observeTarget({
          store: this.store,
          forge: this.deps.forge,
          slug,
          branch,
          sha,
          actor: DISPATCHER,
          onObservedChange: () => this.noteForgeChange({ kind: 'target', branch }),
          proveRewrite: (node, from) =>
            proveTargetLineage({
              store: this.store,
              forge: this.deps.forge,
              node,
              from,
              branch,
              sha,
            }),
        })) !== 'unchanged'
      )
    } catch (error) {
      rethrowAuthorityLapse(error)
      const message =
        error instanceof Error || isForgeFailure(error) ? error.message : String(error)
      this.discoveryOutstanding.add(slug)
      report.janitorDiagnostics.push(`build ${slug}: target observation failed — ${message}`)
      return false
    }
  }

  private forgeWorkspacePath(events: CurrentBuildFacts): string {
    return this.forgeWorkspacePathOf(openWorkspace(events))
  }

  private forgeWorkspacePathOf(open: OpenBuildWorkspace | null): string {
    if (open !== null && isRemoteWorkspace(open)) return this.deps.repo
    // Local forges run git with cwd = workspacePath: it must be the physical
    // checkout, never the store identity (an origin URL since the identity
    // change; a path only for origin-less fixtures).
    return open?.localPath ?? open?.path ?? open?.ref ?? this.deps.checkout ?? this.deps.repo
  }

  /** Slot rules the dispatcher lists `slotCandidates` and records idle
   * verdicts under (`slotIdleRules`). */
  private readonly slotRules = slotIdleRules(buildReadFactsReducer.version)

  /**
   * The builds a capacity measurement reads: the repository's slot
   * candidates (SPEC §7.2 `slotCandidates`), each from its record, persisted
   * digest and facts. Every open build without an idle verdict under this
   * dispatcher's slot rules is a candidate: every holder and waiter, every
   * optimization or time-dependent node, and every build changed since its
   * verdict. An omitted build holds and requests no slot and reads no clock,
   * so it adds nothing to occupancy, waiters, the carry witness, proposers,
   * stranded workspaces or `higherClaimsPossible`; open-PR counting reads its
   * own query (`withOpenPrBuilds`). No roster listing and no event rows.
   *
   * Deferral withholds decisions, but cannot free an existing capacity
   * reservation, so deferred builds are measured. A leaf's runner
   * reservation is this process's continuation or a launch this tick;
   * another process's continuation holds a heartbeat lease.
   *
   * An unserved measurement records an idle verdict (`slotIdle`) for each
   * candidate it finds idle: its digest and facts were read after the
   * listing, so they cover every event at or before the candidate's change
   * position, and the store records nothing once the build moved. A served
   * measurement never records: served facts can predate the listing.
   * Recording is a best-effort cache write. A store without the duty filters
   * fails with its typed unsupported-capability error: nothing falls back to
   * listing builds.
   */
  private async capacityBuilds(
    launched?: ReadonlySet<string>,
    /** Serve the facts this tick already read (`servedBuildFacts`). */
    served = false,
  ): Promise<CapacityBuild[]> {
    // An idle verdict reads no clock in substance: time moves only a node's
    // slot state, and a time-dependent node is never idle. Reuse the tick's
    // instant, read lazily, so measuring adds no clock reads.
    let now: Date | undefined
    const builds: CapacityBuild[] = []
    for (const candidate of await this.store.listWorkBuilds(this.deps.repo, {
      slotCandidates: this.slotRules,
    })) {
      const entry = served
        ? await this.servedBuildEntry(candidate.slug)
        : await this.buildEntry(candidate.slug)
      if (entry === undefined) continue
      const { record, digest } = entry
      const position = served ? undefined : candidate.changePosition
      if (digest.terminal !== undefined) {
        // An aborted build in cleanup is open, but holds and requests
        // nothing: its digest, read after the listing, decides it.
        if (position !== undefined) await this.recordSlotIdle(record.slug, position)
        continue
      }
      // A leaf with a runner provisioning or launched this tick has an
      // admission or launch record its served facts already include, so any
      // read this tick serves it, launch or not.
      const allocatedLeaf =
        digest.kind !== 'node' &&
        (this.continuations.has(record.slug) || !!launched?.has(record.slug))
      const facts = served
        ? ((allocatedLeaf ? this.store.retainedBuildFacts(record.slug) : undefined) ??
          (await this.store.servedBuildFacts(record.slug)))
        : await this.store.buildFacts(record.slug)
      const build = await this.capacityBuildOf(record, digest, facts, launched, served)
      builds.push(build)
      if (position === undefined) continue
      now ??= this.tickNow ?? this.deps.clock()
      if (slotIdle(build, now)) await this.recordSlotIdle(record.slug, position)
    }
    return builds
  }

  /** Record one idle slot verdict: a best-effort cache write. A lost race
   * (the build moved) or a server without the route only keeps the build a
   * candidate; only an authority lapse escapes. */
  private async recordSlotIdle(slug: string, position: string): Promise<void> {
    try {
      await this.store.recordSlotIdle(this.deps.repo, slug, { position, rules: this.slotRules })
    } catch (error) {
      rethrowAuthorityLapse(error)
    }
  }

  /**
   * `builds` plus every open root-PR build they omit, while open-PR
   * backpressure is configured or engaged (engaged but disabled still needs
   * the count its `cleared` fact records): the `openPr` duty query, a
   * superset `openPrBackpressure` confirms from facts, then one record,
   * digest and facts read per build not already measured. An idle build
   * with an open PR still counts toward the policy. Records nothing, and
   * returns a new array whenever it reads.
   */
  private async withOpenPrBuilds(
    builds: CapacityBuild[],
    launched: ReadonlySet<string> | undefined,
    served: boolean,
  ): Promise<CapacityBuild[]> {
    if (
      openPrBackpressurePolicy(this.deps.config.policy) === undefined &&
      this.store.repositoryFacts().openPrBackpressure === undefined
    )
      return builds
    const measured = new Set(builds.map((build) => build.record.slug))
    const merged = [...builds]
    for (const { slug } of await this.store.listWorkBuilds(this.deps.repo, { openPr: true })) {
      if (measured.has(slug)) continue
      const entry = served ? await this.servedBuildEntry(slug) : await this.buildEntry(slug)
      if (entry === undefined || entry.digest.terminal !== undefined) continue
      const facts = served
        ? await this.store.servedBuildFacts(slug)
        : await this.store.buildFacts(slug)
      merged.push(await this.capacityBuildOf(entry.record, entry.digest, facts, launched, served))
    }
    return merged
  }

  /** One nonterminal build's `CapacityBuild` from facts already read. */
  private async capacityBuildOf(
    record: BuildRecord,
    digest: BuildDigest,
    facts: CurrentBuildFacts,
    launched?: ReadonlySet<string>,
    served = false,
  ): Promise<CapacityBuild> {
    // A node's marker no longer holds a slot: it feeds the stranded
    // workspace release, the proposer skip and the anchor of a runner an
    // older dispatcher launched (`legacyNodeRunner`).
    const marker =
      digest.kind === 'node'
        ? served
          ? facts.provisionMarker
          : (await readBuildFacts(this.store, record.slug)).value.provisionMarker
        : undefined
    return {
      record,
      state: facts.state,
      workspace: facts.workspace !== null,
      provisioning:
        digest.kind === 'node'
          ? marker !== undefined
          : this.continuations.has(record.slug) || !!launched?.has(record.slug),
      ...(marker !== undefined ? { provisioningSeq: marker.seq } : {}),
      restackDue: landingRestackDue(facts.state, facts.log),
    }
  }

  /** Whether this tick's start barrier holds back admission of this kind at
   * this level (`admissionBarred`): the one guard waiting work (parked
   * leaves, nodes and proposers through `slotAdmission`), ordinary claims and
   * start passes consult. */
  private admissionBarred(kind: AdmissionKind, level: StartTier): boolean {
    return admissionBarred(this.startBarrier, kind, level)
  }

  /** Whether ticket claims can run this tick: the one predicate both
   * `dispatch` and the admission boundary use. */
  private claimsCanRun(opts: Pick<TickOpts, 'acceptNewWork'>, paused: boolean): boolean {
    return opts.acceptNewWork !== false && !paused && this.claimGateOpen()
  }

  /** Whether a ticket claim ranked above `level` can exist: in memory, over
   * builds the caller already read. Nothing outranks urgent. With the
   * source's priority capability any higher level can be on a ready ticket,
   * and normal tickets exist in every source, so low always may. Otherwise
   * only an open optimization node's attempts claim above normal, at the
   * node's level (`attemptClaimTiers`); this over-approximates a node with
   * no ready attempt by at most one deferral. */
  private higherClaimsPossible(level: BuildPriority, builds: readonly CapacityBuild[]): boolean {
    if (level === 'urgent') return false
    if (this.deps.tickets.priority || level === 'low') return true
    const rank = priorityRank(level)
    return builds.some(
      ({ state }) =>
        state.kind === 'node' &&
        state.status !== 'done' &&
        state.status !== 'aborted' &&
        state.optimization !== undefined &&
        state.optimization.stopped === undefined &&
        priorityRank(buildPriority(state)) < rank,
    )
  }

  /** Accounts are present and the forge is not cooling down: `dispatch`'s own
   * early returns. */
  private claimGateOpen(): boolean {
    if (!this.accountsAvailable()) return false
    const health = this.store.repositoryFacts().forgeHealth
    return !(health && Date.parse(health.resetAt) > this.deps.clock().getTime())
  }

  /** Ticket claims by level the latest admission scan found waiting for a
   * slot. In memory: the journal view is refreshed each tick. */
  private claims(): ClaimDemand {
    return this.tickAcceptsNewWork ? claimDemand(this.store.repositoryFacts()) : {}
  }

  /** Pending operator start requests by tier; nothing while no claim can
   * run. In memory, like `claims`. A bounded pass counts only the requests
   * it can still honor (`honorableStarts`, #1460). */
  private startClaims(): Partial<Record<StartTier, number>> {
    if (!this.claimGateOpen()) return {}
    const facts = this.store.repositoryFacts()
    if (this.passPlan === undefined) return startClaimDemand(facts)
    return facts.settings.paused ? {} : startDemandOf(this.honorableStarts())
  }

  /**
   * The pending start requests a bounded pass reserves capacity for (#1460):
   * every request it already evaluated that is still pending, plus as many
   * unevaluated requests, in read order, as preparations still fit in the
   * window that evaluates them. Early tiers (manual, urgent) fit in
   * admission, until `intakeAt`; late tiers in intake, until `intakeCut`.
   * Before a window begins it is measured from its own start; once it ended,
   * or stopped reading on the journal budget, it fits nothing. A request
   * whose ticket has an interrupted preparation reserves nothing: that
   * attempt already holds the slot. In memory over the tick's facts.
   */
  private honorableStarts(): PendingTicketStart[] {
    const plan = this.passPlan
    const facts = this.store.repositoryFacts()
    const pending = Object.values(facts.ticketStarts.pending)
    if (plan === undefined || pending.length === 0) return []
    const now = this.deps.clock().getTime()
    const p = this.preparationEstimateMs
    const earlyFit =
      this.earlyStartsEnded || this.earlyReadsClosed
        ? 0
        : startFit(
            plan.intakeAt,
            this.earlyStartsBegan ? now : Math.max(now, plan.floorAt),
            p,
            START_REQUESTS_PER_TICK,
          )
    const lateFit =
      this.intakeEnded || this.lateReadsClosed
        ? 0
        : startFit(
            plan.intakeCut,
            this.intakeBegan ? now : Math.max(now, plan.intakeAt),
            p,
            START_REQUESTS_PER_TICK,
          )
    const excluded = new Set<string>()
    for (const attempt of Object.values(facts.preparation))
      if (this.interruptedByDeadline(attempt)) excluded.add(ticketStartKey(attempt.ticket))
    return honorableStartsOf({
      pending,
      carried: this.carriedStarts,
      evaluated: this.startsEvaluated,
      earlyFit,
      lateFit,
      excluded,
    })
  }

  /** One parked waiter's admission into a free slot (SPEC §12 "Slot admission
   * order"): for each level, urgent first, its parked work and then its
   * claims. `occupied` counts every other build holding a slot. A waiter
   * defers while claims can run, this tick's dispatch has not yet evaluated
   * them, and a higher-level claim can exist (`higherClaimsPossible`). A
   * parked admission an earlier bounded pass carried never defers again
   * (#1435): it is decided against the latest durable claim demand. */
  private slotAdmission(
    slug: string,
    priority: BuildPriority,
    occupied: number,
    projection: DispatchCapacity,
    builds: readonly CapacityBuild[],
  ): 'admit' | 'wait' | 'defer' {
    if (this.admissionBarred('waiting', priority)) return 'wait'
    const ahead = reservedAhead(projection, { slug, priority })
    if (occupied + ahead >= this.deps.config.capacity) {
      // A bounded pass's early start requests that `early-starts` has not yet
      // evaluated reserve only by prediction (#1460): waiting work they alone
      // turn away is decided again after intake's scan, once `early-starts` has
      // ended and the prediction is settled.
      if (this.passPlan !== undefined && !this.earlyStartsEnded) {
        const unevaluated = startDemandOf(
          this.honorableStarts().filter(
            (request) =>
              EARLY_START_TIERS.includes(startTierOf(request)) &&
              !this.startsEvaluated.has(request.seq),
          ),
        )
        if (occupied + ahead - startsAhead(unevaluated, priority) < this.deps.config.capacity) {
          this.startDeferred.add(slug)
          return 'defer'
        }
      }
      return 'wait'
    }
    const boundary =
      this.admissionBoundary &&
      !this.carriedParked.has(slug) &&
      this.claimsCanRun({ acceptNewWork: this.tickAcceptsNewWork }, this.tickPaused) &&
      this.higherClaimsPossible(priority, builds)
    return boundary ? 'defer' : 'admit'
  }

  /** Whether a leaf may reserve a runner now (SPEC §12 "What holds a slot").
   * A leaf that holds its slot is admitted at once, and so are a leaf waiting
   * on the outside world and abort and pause acknowledgements, which are never
   * gated and confer no slot. Every other
   * leaf needs a free slot among every other build, after the work ahead of
   * it. Admission is the durable `slot.admitted` fact, appended on the state
   * this decision read before any lease claim, provisioning or launch, so a
   * crash after it keeps the slot; runner liveness never admits. A holding
   * leaf's launch appends one too, its launch record (`launchInFlight`),
   * unless one is already in flight or another runner's live lease will
   * refuse this launch; an acknowledgement appends none. A denial or
   * deferral is recorded only in memory, for this tick's intake reservation;
   * a deferral is retried after this tick's dispatch, and a bounded pass
   * whose retry does not run carries it to the next pass (#1435).
   * `measured` is the occupancy a carried admission rebuilt
   * (`serviceCarriedAdmissions`), used instead of measuring the fleet; an
   * admission updates its own entry in place. */
  private async leafAdmission(
    slug: string,
    measured?: CapacityBuild[],
  ): Promise<'admit' | 'wait' | 'defer'> {
    const carried = this.carriedParked.get(slug)
    if (carried !== undefined) carried.decided = true
    this.pendingParkedRetries.delete(slug)
    const facts = await this.store.buildFacts(slug)
    const { state } = facts
    const self = { state, restackDue: landingRestackDue(state, facts.log) }
    if (leafHoldsSlot(self)) {
      if (launchInFlight(escalationCarryInput(state))) return 'admit'
      // A live runner (a restarted dispatcher re-attempting a running build)
      // wins the lease claim, so this attempt launches nothing to record.
      const record = await this.store.getBuild(slug)
      if (record !== null && this.hasLiveExecutionLease(record)) return 'admit'
      const recorded = await this.store.appendIfCurrent(slug, state.lastSeq, {
        actor: DISPATCHER,
        type: 'slot.admitted',
        payload: {},
      })
      if (recorded === null) return 'wait'
      await this.store.servedBuildFacts(slug)
      return 'admit'
    }
    // A leaf waiting on the outside world can hold no slot, so what runs for
    // it (an acknowledgement) is neither gated nor admitted.
    if (
      leafOutsideWait(self) ||
      state.pendingCommands.some(
        (command) => command.command === 'abort' || command.command === 'pause',
      )
    )
      return 'admit'
    // A merged leaf never takes a slot (§12): its completion and cleanup are
    // the janitor's, and nothing a runner could do remains. Not a slot
    // waiter either, so it reserves no intake.
    if (state.prState === 'merged') return 'wait'
    const bounded = this.tickOpts.deadlineAt !== undefined
    // The position precedes the measurement, so the next pass's
    // changed-builds feed covers every change the measurement could miss.
    if (bounded && measured === undefined && this.tickPosition === undefined)
      this.tickPosition = await this.store.getRepoChangePosition(this.deps.repo)
    const builds = measured ?? (await this.capacityBuilds(this.tickLaunched))
    const others = builds.filter((build) => build.record.slug !== slug)
    const capacity = this.deps.config.capacity
    const now = this.deps.clock()
    const priority = buildPriority(state)
    let outcome = this.slotAdmission(
      slug,
      priority,
      this.measureCapacity(others, capacity, now).occupied,
      this.measureCapacity(builds, capacity, now, {
        claims: this.claims(),
        startRequests: this.startClaims(),
      }),
      builds,
    )
    if (outcome === 'admit') {
      const request = leafSlotRequest(self)
      const admitted = await this.store.appendIfCurrent(slug, state.lastSeq, {
        actor: DISPATCHER,
        type: 'slot.admitted',
        payload: request === undefined ? {} : { request },
      })
      if (admitted !== null) {
        this.slotWaiters.delete(slug)
        this.pass.admission('admitted', slug, priority)
        // Retain the admitted facts, so this tick's capacity counts the
        // build as holding its slot from here on.
        const served = await this.store.servedBuildFacts(slug)
        const entry = measured?.find((build) => build.record.slug === slug)
        if (entry !== undefined) entry.state = served.state
        return 'admit'
      }
      // The state moved under the decision: decide again next tick.
      outcome = 'wait'
    }
    this.discoveryOutstanding.add(slug)
    this.slotWaiters.set(slug, priority)
    if (outcome === 'defer') {
      if (!this.deferredAdmissions.has(slug)) this.deferredAdmissions.set(slug, 'leaf')
      this.pass.admission('deferred', slug, priority)
      if (bounded) {
        this.pendingParkedRetries.set(slug, priority)
        this.tickWitness = this.witnessOf(builds, now)
      }
    }
    return outcome
  }

  /** The occupancy one capacity measurement saw, as the carry hint records
   * it (#1435); undefined without a position or past the witness bounds. */
  private witnessOf(builds: readonly CapacityBuild[], now: Date): ParkedWitness | undefined {
    const position = this.tickPosition
    if (position === undefined) return undefined
    const bySlug = (a: string, b: string) => (a < b ? -1 : a > b ? 1 : 0)
    const holders: string[] = []
    const waiters: ParkedWitness['waiters'] = []
    const volatile: string[] = []
    for (const build of builds) {
      const slug = build.record.slug
      if (occupiesCapacity(build, now)) holders.push(slug)
      else if (slotRequest(build, now) !== undefined)
        waiters.push({ slug, level: buildPriority(build.state) })
      else if (nodeSlotTimeDependent(build.state)) volatile.push(slug)
    }
    if (
      holders.length > MAX_WITNESS_HOLDERS ||
      waiters.length > MAX_WITNESS_WAITERS ||
      volatile.length > MAX_WITNESS_VOLATILE
    )
      return undefined
    waiters.sort((a, b) => priorityRank(a.level) - priorityRank(b.level) || bySlug(a.slug, b.slug))
    return { position, holders: holders.sort(bySlug), waiters, volatile: volatile.sort(bySlug) }
  }

  /**
   * Retry every admission deferred this tick, once this tick's admission scan
   * has evaluated claims at every level. Each retry re-enters its generic path with
   * fresh state: a leaf through the lease sweep's per-build pass, a node
   * through node admission, a proposer through proposer admission. Without a
   * completed evaluation nothing launches: the waiters stay reserved in
   * `slotWaiters` against claims at their level and are decided again next tick.
   * A bounded pass's start-deferred waiters (#1460) are retried first and
   * need no completed evaluation: what held them back was a start request
   * reservation that admission has since settled.
   */
  private async admitDeferredParked(
    report: TickReport,
    launched: Set<string>,
    paused: boolean,
    opts: TickOpts,
  ): Promise<void> {
    // Start-deferred waiters first (#1460): once intake's scan is done, so
    // they never spend its listing, preflight or claim. `early-starts` has
    // ended, so a start request time stopped no longer reserves. Urgent first.
    const startDeferred = [...this.deferredAdmissions]
      .filter(([slug]) => this.startDeferred.has(slug))
      .sort(([a], [b]) => this.waiterRank(a) - this.waiterRank(b))
    for (const [slug] of startDeferred) {
      this.deferredAdmissions.delete(slug)
      this.startDeferred.delete(slug)
    }
    if (startDeferred.length > 0 && !this.budgetSpent(opts)) {
      if (this.claimsEvaluated) this.admissionBoundary = false
      for (const [slug, kind] of startDeferred) {
        if (!this.passItem(opts)) break
        await this.retryDeferredAdmission(
          slug,
          kind,
          report,
          launched,
          this.passPlan !== undefined ? this.tickPaused : paused,
          opts,
        )
        if (!this.budgetSpent(this.tickOpts)) this.pass.finish()
        await this.pollMidPassWakes()
      }
    }
    // Pre-floor overrun recovery (#1495): if a single unpreemptable pre-floor
    // launch or visit overran past `intakeAt` and skipped Place 9 (`admission`),
    // admit any undecided carried parked admissions and urgent waiting leaves
    // here (up to `intakeCut`) after intake's scan, carrying any remainder to
    // `parked`.
    if (this.passPlan !== undefined && !this.waitingLeavesReached && !this.budgetSpent(opts)) {
      if (this.claimsEvaluated) this.admissionBoundary = false
      if ([...this.carriedParked.values()].some((entry) => !entry.decided))
        await this.serviceCarriedAdmissions(report, launched, this.tickPaused, opts)
      const now = this.deps.clock().getTime()
      const urgentCandidates = (await this.discoveryEntries()).filter(
        ({ record, digest }) =>
          digest.kind !== 'node' &&
          digest.priority === 'urgent' &&
          !this.hasLiveExecutionLease(record) &&
          !this.runnerStarting(record.slug, launched) &&
          !this.tickPrioritized.has(record.slug) &&
          !this.tickSwept.has(record.slug),
      )
      for (const entry of urgentCandidates) {
        if (!this.passItem(opts)) {
          this.pendingParkedRetries.set(entry.record.slug, 'urgent')
          break
        }
        this.tickSwept.add(entry.record.slug)
        if (!(await this.versionDeferred(entry))) {
          await this.sweepContained(entry.record, report, launched, this.tickPaused, now)
        }
        if (!this.budgetSpent(this.tickOpts)) this.pass.finish()
        await this.pollMidPassWakes()
      }
    }
    // A retry that deferred again on the claims boundary is decided below.
    const deferred = [...this.deferredAdmissions]
    this.deferredAdmissions.clear()
    if (deferred.length === 0) {
      if (startDeferred.length === 0) this.lastForcedDeferralKey = undefined
      return
    }
    if (!this.claimsEvaluated) return
    if (this.budgetSpent(opts)) return
    this.admissionBoundary = false
    for (const [slug, kind] of deferred) {
      if (!this.passItem(opts)) return
      await this.retryDeferredAdmission(
        slug,
        kind,
        report,
        launched,
        this.passPlan !== undefined ? this.tickPaused : paused,
        opts,
      )
      if (!this.budgetSpent(this.tickOpts)) this.pass.finish()
      await this.pollMidPassWakes()
    }
    if (this.forcedDeferralKey !== undefined) this.lastForcedDeferralKey = this.forcedDeferralKey
  }

  /** A start-deferred waiter's level rank, from the slot waiters intake
   * reserved for it; normal when unrecorded (a node or proposer). */
  private waiterRank(slug: string): number {
    return priorityRank(
      this.slotWaiters.get(slug) ?? this.pendingParkedRetries.get(slug) ?? 'normal',
    )
  }

  /** One deferred admission's retry through its generic path, with fresh
   * state: a leaf through the lease sweep's per-build pass, a node through
   * node admission, a proposer through proposer admission. */
  private async retryDeferredAdmission(
    slug: string,
    kind: 'leaf' | 'node' | 'proposer',
    report: TickReport,
    launched: Set<string>,
    paused: boolean,
    opts: TickOpts,
  ): Promise<void> {
    if (launched.has(slug)) {
      this.pendingParkedRetries.delete(slug)
      return
    }
    try {
      const record = await this.store.getBuild(slug)
      if (record === null) return
      // The retry runs: nothing is carried for it (#1435).
      this.pendingParkedRetries.delete(slug)
      if (kind === 'leaf')
        await this.sweepBuild(record, report, launched, paused, this.deps.clock().getTime())
      else if (kind === 'node') {
        const builds = await this.capacityBuilds()
        const build = builds.find((entry) => entry.record.slug === slug)
        // A deferred reconcile launches only through the cascade.
        if (build && nodeSlotNeed(build, this.deps.clock())?.request === 'reconcile')
          await this.cascadeNode(record, build.state, report, launched, opts)
        else if (build) await this.admitNode(build, this.deps.clock(), report, launched)
      } else {
        const builds = await this.capacityBuilds()
        await this.admitProposers(builds, this.deps.clock(), report, launched, opts, slug)
      }
    } catch (error) {
      rethrowAuthorityLapse(error)
      if (isRecoveryDeferred(error)) {
        await this.noteDeferral(slug, recoveryStepOf(error) ?? 'resume', errorText(error))
        return
      }
      if (error instanceof ForgeRequestDeferred || error instanceof MixedVersionDeferral) return
      if (error instanceof ForgeCooldown) throw error
      const message =
        error instanceof Error || isForgeFailure(error) ? error.message : String(error)
      report.janitorDiagnostics.push(`build ${slug}: deferred admission failed — ${message}`)
    }
  }

  /** The deferral key a forced admission scan is bounded by: the deferred
   * slugs and the occupied count. */
  private deferralKey(occupied: number): string | undefined {
    if (this.deferredAdmissions.size === 0) return undefined
    return JSON.stringify([[...this.deferredAdmissions.keys()].sort(), occupied])
  }

  /** Admit every node awaiting verification that has a slot, in slug order,
   * through the janitor's own admission path, then every proposer the free
   * slots allow. Independent of `acceptNewWork`: node admission is existing
   * work, never intake. */
  private async admitWaitingNodes(
    report: TickReport,
    launched: Set<string>,
    opts: TickOpts,
  ): Promise<void> {
    // The open nodes alone (`openNodeEntries`): a leaf is never read here.
    // A deferred node counts as open: it only makes the stage look further.
    const entries = await this.openNodeEntries()
    if (!entries.some(({ digest }) => digest.terminal === undefined)) return
    const now = this.deps.clock()
    await this.advanceOptimizationNodes(report, opts, entries, now)
    if (this.outOfBudget(this.tickOpts) || this.hardStopReached()) return
    const builds = (await this.capacityBuilds()).sort((a, b) =>
      a.record.slug < b.record.slug ? -1 : a.record.slug > b.record.slug ? 1 : 0,
    )
    await this.releaseStrandedNodeWorkspaces(builds, now, launched, report, opts)
    if (this.outOfBudget(this.tickOpts) || this.hardStopReached()) return
    await this.adoptLegacyNodeRunners(builds, now, report)
    const waiting = builds.filter((build) => nodeRunnerWork(build, now)?.request === 'verification')
    const admitted = new Set<string>()
    this.passNodeAdmissions = admitted
    try {
      for (const build of waiting) {
        if (this.tickPrioritized.has(build.record.slug)) continue
        if (!this.passItem(opts)) return
        if (!(this.boundedListings && (await this.checkCompatibility(build, build.state))))
          await this.admitNode(build, now, report, launched)
        if (!this.budgetSpent(this.tickOpts)) this.pass.finish()
        await this.pollMidPassWakes()
      }
    } finally {
      this.passNodeAdmissions = undefined
    }
    // A node admitted this pass holds its slot whatever its provisioning or
    // launch did: the proposers' capacity counts it from its durable facts,
    // and a holder that merely relaunched is already counted.
    for (const build of waiting)
      if (admitted.has(build.record.slug))
        build.state = (await this.store.servedBuildFacts(build.record.slug)).state
    await this.admitProposers(builds, now, report, launched, opts)
  }

  /**
   * The version transition (SPEC §15 `slot.admitted`): record, once, the
   * admission of every node runner an older dispatcher launched without one
   * (`legacyNodeRunner`). The predicate counts such a runner as holding its
   * slot from the first tick, before this write; the fact keeps the slot
   * through a later crash or expired lease until that work is done. Pure over
   * the states this pass loaded, so nothing is read once no legacy runner
   * remains. An adopted entry is updated in place; a lost race is decided
   * again next pass.
   */
  private async adoptLegacyNodeRunners(
    builds: CapacityBuild[],
    now: Date,
    report: TickReport,
  ): Promise<void> {
    for (const build of builds) {
      const need = legacyNodeRunnerNeed(build, now)
      if (need === undefined) continue
      try {
        if (await this.admitNodeNeed(build.record.slug, build.state, need))
          build.state = (await this.store.servedBuildFacts(build.record.slug)).state
      } catch (error) {
        rethrowAuthorityLapse(error)
        report.janitorDiagnostics.push(
          `build ${build.record.slug}: node runner adoption failed — ${String(error)}`,
        )
      }
    }
  }

  /** One waiting node's admission: a measurement or its integration
   * verification, through the janitor's own admission path. `held` is a
   * continuation (#1491) whose facts, just read, show it holds its slot: it
   * needs no fleet measurement. */
  private async admitNode(
    { record, state }: CapacityBuild,
    now: Date,
    report: TickReport,
    launched: Set<string>,
    held = false,
  ): Promise<void> {
    if (
      launched.has(record.slug) ||
      this.hasLiveExecutionLease(record) ||
      !state.nodeOpened ||
      !janitorDue(state.janitor, now)
    )
      return
    await withForgeRequestContext({ build: record.slug }, async () => {
      try {
        if (!held && (await this.nodeAdmission(record.slug)) !== 'admit') return
        if (nodeMeasurementDue(state)) await this.prepareNodeMeasurement(record, report, launched)
        else await this.prepareIntegration(record, state, report, launched)
      } catch (error) {
        rethrowAuthorityLapse(error)
        report.janitorDiagnostics.push(
          `build ${record.slug}: node admission failed — ${String(error)}`,
        )
      }
    })
  }

  /**
   * Release every optimization node workspace that no work owns
   * (`strandedNodeWorkspace`), over the capacity states this pass already
   * loaded: no read for a node that holds none. A released entry is updated
   * in place, so this pass's admission sees the node free.
   */
  private async releaseStrandedNodeWorkspaces(
    builds: CapacityBuild[],
    now: Date,
    launched: Set<string>,
    report: TickReport,
    opts: TickOpts,
  ): Promise<void> {
    for (const build of builds) {
      if (launched.has(build.record.slug) || !strandedNodeWorkspace(build, now)) continue
      if (!this.passItem(opts)) return
      const { record } = build
      await withForgeRequestContext({ build: record.slug }, async () => {
        try {
          const facts = (await readBuildFacts(this.store, record.slug)).value
          if (openWorkspace(facts)) await this.releaseWorkspace(record.slug, facts)
          const current = await this.store.buildFacts(record.slug)
          build.workspace = current.workspace !== null
          build.state = current.state
        } catch (error) {
          rethrowAuthorityLapse(error)
          report.janitorDiagnostics.push(
            `build ${record.slug}: node workspace release failed — ${String(error)}`,
          )
        }
      })
      if (!this.budgetSpent(this.tickOpts)) this.pass.finish()
      await this.pollMidPassWakes()
    }
  }

  /**
   * Withdraw stale proposal requests and admit proposers (SPEC §13.1.1), over
   * the capacity states `admitWaitingNodes` already loaded: one capacity
   * computation, and no read for a waiter beyond the free slots.
   *
   * An undeposited request with no admitted session is withdrawn once it no
   * longer fits current state (a stop, a spent budget, or a room shrunk below
   * its allowance); the node requests again at the current room once room
   * exists. A session that already started keeps its allowance and resumes.
   * `only` restricts the pass to one deferred proposer's retry.
   */
  private async admitProposers(
    builds: CapacityBuild[],
    now: Date,
    report: TickReport,
    launched: Set<string>,
    opts: TickOpts,
    only?: string,
  ): Promise<void> {
    const proposers = builds.filter(
      (build) =>
        build.state.kind === 'node' &&
        proposeRunDue(build.state.optimization) &&
        (only === undefined || build.record.slug === only),
    )
    if (proposers.length === 0) return
    const projection = this.measureCapacity(builds, this.deps.config.capacity, now, {
      claims: this.claims(),
      startRequests: this.startClaims(),
    })
    const admission = { projection, occupied: projection.occupied, builds }
    for (const build of proposers) {
      if (this.tickPrioritized.has(build.record.slug)) continue
      if (!this.passItem(opts)) return
      await this.serveProposer(build, now, report, launched, admission)
      if (!this.budgetSpent(this.tickOpts)) this.pass.finish()
      await this.pollMidPassWakes()
    }
  }

  /** One proposer's pass: withdraw a stale request, admit a requester
   * against `admission` (its occupied count advances), and launch an admitted
   * one. A holder, one that lost its runner, relaunches with no admission:
   * a continuation (#1491) passes none. */
  private async serveProposer(
    build: CapacityBuild,
    now: Date,
    report: TickReport,
    launched: Set<string>,
    admission?: { projection: DispatchCapacity; occupied: number; builds: CapacityBuild[] },
  ): Promise<void> {
    const { record, state } = build
    if (
      launched.has(record.slug) ||
      this.hasLiveExecutionLease(record) ||
      build.provisioning ||
      (nodeMeasurementDue(state) && !proposeStarted(state))
    )
      return
    await withForgeRequestContext({ build: record.slug }, async () => {
      try {
        const withdrawal = proposeStarted(state)
          ? undefined
          : proposalWithdrawalDue(state.optimization, now)
        if (withdrawal !== undefined) {
          await this.store.appendIfCurrent(record.slug, state.lastSeq, {
            actor: DISPATCHER,
            type: 'optimization.proposal-withdrawn',
            payload: { request: state.optimization!.proposal!.id, reason: withdrawal },
          } satisfies EventWrite<'optimization.proposal-withdrawn'>)
          const facts = (await readBuildFacts(this.store, record.slug)).value
          if (strandedNodeWorkspace({ ...build, state: facts.state }, now))
            await this.releaseWorkspace(record.slug, facts)
          return
        }
        // An admitted proposer holds its slot (one that lost its runner
        // relaunches); otherwise it needs a free one.
        const holding = nodeHoldsSlot(build, now) || legacyNodeRunner(build, now)
        const need = holding ? undefined : nodeSlotNeed(build, now)
        if (
          (holding
            ? state.status === 'paused' || state.status === 'blocked'
            : need?.request !== 'propose') ||
          !state.nodeOpened ||
          !janitorDue(state.janitor, now)
        )
          return
        if (need !== undefined) {
          if (admission === undefined || !this.accountsAvailable()) return
          const outcome = this.slotAdmission(
            record.slug,
            buildPriority(state),
            admission.occupied,
            admission.projection,
            admission.builds,
          )
          if (outcome === 'defer') this.deferredAdmissions.set(record.slug, 'proposer')
          if (outcome !== 'admit') return
          if (!(await this.admitNodeNeed(record.slug, state, need))) return
          admission.occupied++
        }
        await this.launchProposer(record, report, launched)
      } catch (error) {
        rethrowAuthorityLapse(error)
        report.janitorDiagnostics.push(
          `build ${record.slug}: proposer admission failed — ${String(error)}`,
        )
      }
    })
  }

  /**
   * The creation keys of attempts a node deposited and has not recorded yet,
   * from the open nodes' digests alone (#1512): one indexed open-node query,
   * no per-node facts read, and one set lookup per ready ticket. A node
   * digest without the optimization signal (an older peer) fails closed:
   * every ready ticket with a creation key is withheld.
   */
  private async optimizationCreationHolds(): Promise<{
    holds: Map<string, { node: string; request: string }>
    failure?: string
  }> {
    const holds = new Map<string, { node: string; request: string }>()
    const nodes = await this.store.listWorkBuilds(this.deps.repo, { node: true })
    // Digest signals only: a deferred node's deposit still holds its tickets.
    // Open includes aborted nodes, so the terminal skip stays.
    for (const { record, digest } of await this.namedEntries(nodes.map((node) => node.slug))) {
      if (digest.terminal !== undefined) continue
      let signal: ReturnType<typeof digestOptimization>
      try {
        signal = digestOptimization(digest)
      } catch (error) {
        if (!(error instanceof BuildDigestCapabilityError)) throw error
        return { holds, failure: error.message }
      }
      const proposal = signal ? signal.proposal : undefined
      for (const id of proposal?.deposited?.ids ?? [])
        holds.set(attemptCreationKey(this.deps.repo, record.slug, id), {
          node: record.slug,
          request: proposal!.request,
        })
    }
    return { holds }
  }

  /** Provision a workspace for a starting or progress measurement. */
  private async prepareNodeMeasurement(
    record: BuildRecord,
    report: TickReport,
    launched: Set<string>,
  ): Promise<void> {
    if (!record.branch || !this.accountsAvailable()) return
    const facts = (await readBuildFacts(this.store, record.slug)).value
    if (!nodeMeasurementDue(facts.state)) return
    await this.provisionNodeAndLaunch(record, facts, report, launched)
  }

  /** Provision the node workspace at its proposal head. */
  private async launchProposer(
    record: BuildRecord,
    report: TickReport,
    launched: Set<string>,
  ): Promise<void> {
    const facts = (await readBuildFacts(this.store, record.slug)).value
    const proposal = facts.state.optimization?.proposal
    if (proposal === undefined || !record.branch) return
    if (openWorkspace(facts) === null && this.deps.workspaces.recovery) {
      const kicked = await this.ensureProvisionContinuation(record, facts, 'launch')
      if (kicked === 'kicked') report.provisioning++
      return
    }
    if (openWorkspace(facts) === null) {
      let handle: WorkspaceProvisionResult
      try {
        handle = await this.provisionWorkspace(record.slug, {
          repo: this.deps.checkout ?? this.deps.repo,
          baseBranch: record.branch,
          branch: record.branch,
          revision: proposal.head,
        })
      } catch (error) {
        if (await this.holdForMissingAccounts(error)) return
        throw error
      }
      await this.store.append(record.slug, {
        actor: DISPATCHER,
        type: 'workspace.provisioned',
        payload: {
          provider: handle.provider,
          ref: handle.ref,
          path: handle.path,
          localPath: handle.localPath,
          remote: false,
          branch: handle.branch,
          base: handle.base,
          ...(handle.restorationSkipped?.length
            ? { restorationSkipped: handle.restorationSkipped }
            : {}),
        },
      })
    }
    await this.launch(record.slug, launched, report)
  }

  /**
   * The optimization proposer stage (SPEC §13.1.1). Nodes are selected from
   * build digests alone: a plain node, a leaf, a stopped or idle optimization
   * node, and a deferred node with no wake since its deferral cost no read.
   * Every build read this stage makes precedes a write that changes the
   * node's digest. An older peer's digest without the optimization signal
   * fails the stage closed, never falling back to per-node reads.
   */
  private async advanceOptimizationNodes(
    report: TickReport,
    opts: TickOpts,
    entries: { record: BuildRecord; digest: BuildDigest }[],
    now: Date,
  ): Promise<void> {
    const due: {
      entry: { record: BuildRecord; digest: BuildDigest }
      record: BuildRecord
      kind: 'exhausted' | 'filing' | 'request'
    }[] = []
    try {
      for (const entry of entries) {
        const { record, digest } = entry
        if (digest.terminal !== undefined || !digest.nodeOpened) continue
        const signal = digestOptimization(digest)
        if (!signal) continue
        const kind = signalDue(signal, now, (digest.compatibility?.decisiveFacts ?? 0) > 0)
        // A node whose runner is working requests nothing until it ends.
        if (
          kind === 'request' &&
          (digest.executionOpen === true || this.hasLiveExecutionLease(record))
        )
          continue
        if (kind !== undefined) due.push({ entry, record, kind })
      }
    } catch (error) {
      if (!(error instanceof BuildDigestCapabilityError)) throw error
      report.janitorDiagnostics.push(`optimization proposing skipped — ${error.message}`)
      return
    }
    for (const { entry, record, kind } of due) {
      if (!this.passItem(opts)) return
      await withForgeRequestContext({ build: record.slug }, async () => {
        try {
          if (this.boundedListings && (await this.checkCompatibility(entry))) return
          if (kind === 'exhausted') await this.recordExhausted(record.slug)
          else if (kind === 'filing') await this.fileProposedAttempts(record, now)
          else await this.requestProposal(record, now)
        } catch (error) {
          rethrowAuthorityLapse(error)
          report.janitorDiagnostics.push(
            `build ${record.slug}: optimization proposing failed — ${String(error)}`,
          )
        }
      })
      if (!this.budgetSpent(this.tickOpts)) this.pass.finish()
      await this.pollMidPassWakes()
    }
  }

  /** Record a new proposal request, or a durable deferral naming what
   * blocks the proposer. */
  private async requestProposal(record: BuildRecord, now: Date): Promise<void> {
    const { state } = await this.store.buildFacts(record.slug)
    const optimization = state.optimization
    if (optimization === undefined || !record.branch) return
    if (!proposerAdmissible(state, now)) {
      const reason = proposerBlocker(state)
      if (reason !== undefined)
        await this.store.appendIfCurrent(record.slug, state.lastSeq, {
          actor: DISPATCHER,
          type: 'optimization.proposal-deferred',
          payload: { reason },
        } satisfies EventWrite<'optimization.proposal-deferred'>)
      return
    }
    const head = await this.baseSha(record.branch)
    await this.store.appendIfCurrent(record.slug, state.lastSeq, {
      actor: DISPATCHER,
      type: 'optimization.proposal-requested',
      payload: {
        id: this.deps.ids('proposal'),
        head,
        room: proposerRoom(optimization, now),
        budgetUsed: {
          attempts: optimization.attempts.filed,
          hours: optimizationElapsedHours(optimization, now),
        },
      },
    } satisfies EventWrite<'optimization.proposal-requested'>)
  }

  /** Two consecutive empty proposals stop the node with cause `exhausted`.
   * Only the cause is recorded here; what a stop does to running attempts
   * belongs to the stop policy. */
  private async recordExhausted(slug: string): Promise<void> {
    const { state } = await this.store.buildFacts(slug)
    if (!exhaustedStopDue(state.optimization)) return
    await this.store.appendIfCurrent(slug, state.lastSeq, {
      actor: DISPATCHER,
      type: 'optimization.stopped',
      payload: { cause: 'exhausted', mode: state.optimization!.objective.stop.mode },
    } satisfies EventWrite<'optimization.stopped'>)
  }

  /**
   * File a deposited proposal: one ready ticket per proposal, targeting the
   * node, each created under a key derived from the node and proposal id so
   * a retry after a crash adopts what an earlier attempt created. The
   * deposit is a commitment: every deposited proposal is filed and recorded
   * in one `attempts-proposed`, whatever revisions or stops landed since.
   * Until that record lands, intake withholds these keys.
   */
  private async fileProposedAttempts(record: BuildRecord, now: Date): Promise<void> {
    const { state } = await this.store.buildFacts(record.slug)
    const proposal = state.optimization?.proposal
    const deposited = proposal?.deposited
    if (proposal === undefined || deposited === undefined) return
    const escalate = async (question: string) => {
      await this.store.append(record.slug, {
        actor: KERNEL,
        type: 'escalation.raised',
        payload: {
          id: this.deps.ids('esc'),
          phase: 'propose',
          round: proposal.round,
          source: 'agent',
          question,
        },
      } satisfies EventWrite<'escalation.raised'>)
    }
    // A filing this node already escalated waits for the answer, durably.
    if (
      state.openEscalations.some(
        (escalation) => escalation.phase === 'propose' && escalation.round === proposal.round,
      )
    ) {
      await this.store.appendIfCurrent(record.slug, state.lastSeq, {
        actor: DISPATCHER,
        type: 'optimization.proposal-deferred',
        payload: { reason: 'blocked' },
      } satisfies EventWrite<'optimization.proposal-deferred'>)
      return
    }
    const artifact = await this.store.getArtifact(
      record.slug,
      deposited.artifact.kind,
      deposited.artifact.rev,
    )
    let document: ReturnType<typeof proposalsDocumentSchema.parse> | undefined
    try {
      if (artifact !== null)
        document = proposalsDocumentSchema.parse(
          JSON.parse(new TextDecoder().decode(artifact.content)),
        )
    } catch {
      document = undefined
    }
    if (
      document === undefined ||
      document.proposals.map((entry) => entry.id).join('\u0000') !== deposited.ids.join('\u0000')
    ) {
      await escalate(
        `Cannot file proposal ${proposal.id}: its attempts artifact ` +
          `${deposited.artifact.kind}@${deposited.artifact.rev} is missing or does not match the deposit.`,
      )
      return
    }
    const tickets = this.deps.tickets
    if (document.proposals.length > 0 && !tickets.integrationTree) {
      await escalate(
        `Cannot file proposal ${proposal.id}: ticket source ${tickets.name} lacks the ` +
          'integrationTree capability, so it cannot create attempts that target this node.',
      )
      return
    }
    const node = record.ticket
      ? resolveTicketRef(
          this.store.repositoryFacts().ticketMigrations,
          record.ticket,
          tickets.name,
          record.slug,
        )
      : undefined
    if (document.proposals.length > 0 && node === undefined) {
      await escalate(`Cannot file proposal ${proposal.id}: the node build has no ticket to target.`)
      return
    }
    // Attempts are dispatchable at creation: they carry every ready gate, plus
    // any configured creation labels. The source applies the ready assignee
    // itself, also to an adopted ticket.
    const ready = readyCriteria(this.deps.config)
    const assignees = creationAssignees(this.deps.config.tickets)
    const labels = creationLabels(this.deps.config.tickets, ready.labels) ?? []
    const filed: EventPayload<'optimization.attempts-proposed'>['proposals'] = []
    for (const entry of document.proposals) {
      const ticket = await tickets.create(
        {
          kind: 'work',
          target: node!.id,
          title: entry.title,
          body: entry.body,
          ...(labels.length > 0 ? { labels } : {}),
          ...(assignees !== undefined ? { assignees } : {}),
        },
        {
          state: ready.state,
          idempotencyKey: attemptCreationKey(this.deps.repo, record.slug, entry.id),
          idempotencyKeyReservedAt: deposited.at,
          ...(ready.assignee !== undefined ? { readyAssignee: ready.assignee } : {}),
        },
      )
      filed.push({
        id: entry.id,
        ticket: ticket.ref,
        title: entry.title,
        strategy: entry.strategy,
      })
    }
    const current = (await this.store.buildFacts(record.slug)).state
    if (current.optimization?.proposal?.id !== proposal.id) return
    await this.store.appendIfCurrent(record.slug, current.lastSeq, {
      actor: DISPATCHER,
      type: 'optimization.attempts-proposed',
      payload: {
        request: proposal.id,
        proposals: filed,
        ...(document.proposals.length === 0 && document.reason !== undefined
          ? { reason: document.reason }
          : {}),
      },
    } satisfies EventWrite<'optimization.attempts-proposed'>)
    // A crash or failure before this release, or a live lease now, leaves the
    // workspace to `releaseStrandedNodeWorkspaces` on a later pass.
    const facts = (await readBuildFacts(this.store, record.slug)).value
    if (
      strandedNodeWorkspace(
        {
          record,
          state: facts.state,
          workspace: openWorkspace(facts) !== null,
          provisioning: this.continuations.has(record.slug),
        },
        now,
      )
    )
      await this.releaseWorkspace(record.slug, facts)
    await this.recordExhausted(record.slug)
  }

  /** Whether a node may start runner work now (SPEC §12 "What holds a
   * slot"). A node that holds its slot is admitted at once: a relaunch after
   * a crashed runner or an expired lease, or continued provisioning. Every
   * other node's current request (`verification`, `reconcile` or `propose`)
   * needs a free slot among every other build, after the work ahead of it,
   * under the same tiers and urgent ordering as parked leaves. Admission is
   * the durable `slot.admitted {request, need}` fact, appended on the state
   * this decision read before anything is provisioned or launched, so a
   * crash or restart after it keeps the slot until that need is done. A
   * denial is recorded nowhere; a deferral is retried after this tick's
   * dispatch. */
  private async nodeAdmission(slug: string): Promise<'admit' | 'wait' | 'defer'> {
    const builds = await this.capacityBuilds()
    const now = this.deps.clock()
    const node = builds.find((build) => build.record.slug === slug)
    if (node === undefined) return 'wait'
    if (nodeHoldsSlot(node, now) || legacyNodeRunner(node, now)) return 'admit'
    const need = nodeSlotNeed(node, now)
    if (need === undefined) return 'wait'
    const capacity = this.deps.config.capacity
    const outcome = this.slotAdmission(
      slug,
      buildPriority(node.state),
      this.measureCapacity(
        builds.filter((build) => build.record.slug !== slug),
        capacity,
        now,
      ).occupied,
      this.measureCapacity(builds, capacity, now, {
        claims: this.claims(),
        startRequests: this.startClaims(),
      }),
      builds,
    )
    if (outcome === 'admit')
      return (await this.admitNodeNeed(slug, node.state, need)) ? 'admit' : 'wait'
    if (outcome === 'defer' && !this.deferredAdmissions.has(slug))
      this.deferredAdmissions.set(slug, 'node')
    return outcome
  }

  /** Record a node's admission for one runner need on the state the decision
   * read; false when the state moved under it (decided again next tick).
   * The admitted facts are retained so this tick's capacity counts the node
   * as holding its slot. */
  private async admitNodeNeed(
    slug: string,
    state: BuildState,
    need: NodeSlotNeed,
  ): Promise<boolean> {
    const admitted = await this.store.appendIfCurrent(slug, state.lastSeq, {
      actor: DISPATCHER,
      type: 'slot.admitted',
      payload: { request: need.request, need: need.key },
    } satisfies EventWrite<'slot.admitted'>)
    if (admitted === null) return false
    this.passNodeAdmissions?.add(slug)
    await this.store.servedBuildFacts(slug)
    return true
  }

  /** A node's runner may be relaunched by the sweep: it holds its slot (or is
   * a legacy runner counted as holding one), or an abort or pause awaits its
   * acknowledgement. */
  private nodeRelaunchAdmitted(record: BuildRecord, facts: CurrentBuildFacts): boolean {
    const { state } = facts
    if (
      state.pendingCommands.some(
        (command) => command.command === 'abort' || command.command === 'pause',
      )
    )
      return true
    const now = this.deps.clock()
    const build: CapacityBuild = {
      record,
      state,
      workspace: facts.workspace !== null,
      restackDue: landingRestackDue(state, facts.log),
    }
    return nodeHoldsSlot(build, now) || legacyNodeRunner(build, now)
  }

  /** A held conflicted node's start that no path has begun (#1471): no
   * recorded execution, workspace or provision marker. Each start leaves one
   * of those before its runner takes a lease, so their absence means nothing
   * is in flight and the sweep's first-claim grace protects nothing. Reads
   * only the facts the sweep already holds. */
  private unstartedConflictStart(record: BuildRecord, facts: CurrentBuildFacts): boolean {
    return (
      facts.open === null &&
      facts.workspace === null &&
      this.openProvisionMarker(facts) === undefined &&
      this.nodeRelaunchAdmitted(record, facts)
    )
  }

  private hasLiveExecutionLease(record: BuildRecord): boolean {
    return (
      record.lease !== undefined &&
      new Date(record.lease.expiresAt).getTime() > this.deps.clock().getTime()
    )
  }

  /** Complete abort cleanup as an ordered checkpointed saga. External effects
   * are idempotent; a fact after each one prevents already-settled work from
   * repeating on later ticks. `build.completed` is deliberately last. */
  /** Record a landed child's effective issue links on its target node, once
   * per child (SPEC "Forge issue links"). Reduced reads only: the child's
   * refreshed state and the node's union, never any child history. */
  private async recordNodeIssueLinks(slug: string): Promise<void> {
    const state = (await this.store.buildFacts(slug)).state
    if (state.target === undefined) return
    const issueLinks = contributedIssueLinks(state)
    if (issueLinks.length === 0) return
    const node = (await this.store.buildFacts(state.target.build)).state
    // Every contributing child gets its own fact, even when the union does
    // not change; the recorded set is the durable retry evidence.
    if (node.nodeIssueLinks?.builds.includes(slug)) return
    await this.store.append(state.target.build, {
      actor: DISPATCHER,
      type: 'node.issue-links-recorded',
      payload: { build: slug, issueLinks },
    } satisfies EventWrite<'node.issue-links-recorded'>)
  }

  // ── Optimization attempts (SPEC §15.7, RFC 0005 §6.3–§7.5) ─────────────────

  /** The child's attempt identity on its optimization node, under the
   * repository's ticket-migration identity: in flight, settled with its
   * rejected-role move pending, or not an attempt. */
  private attemptOf(
    node: Pick<BuildState, 'optimization'>,
    record: Pick<BuildRecord, 'ticket' | 'slug'>,
  ): { status: AttemptStatus; attempt?: InFlightAttempt | PendingRejection } {
    if (node.optimization === undefined || record.ticket === undefined) return { status: 'none' }
    const key = this.attemptKey()
    const inFlight = optimizationAttempt(node.optimization, record.ticket, key)
    if (inFlight) return { status: 'in-flight', attempt: inFlight }
    const rejection = optimizationRejection(node.optimization, record.ticket, key)
    if (rejection) return { status: 'settled', attempt: rejection }
    return { status: 'none' }
  }

  private attemptKey(): (ref: TicketRef) => string {
    const identity = migrationIdentity(
      this.store.repositoryFacts().ticketMigrations,
      this.deps.tickets.name,
    )
    return (ref) => identity(ref)
  }

  /** The nonterminal children of `nodeSlug`, read once per node per tick
   * from the children index (#1512). Attempts stay nonterminal while in
   * flight, and a build created later in the tick has never been overtaken,
   * so it cannot hold the turn. */
  private childrenOf(nodeSlug: string): Promise<BuildRecord[]> {
    this.nodeChildren ??= new Map()
    let children = this.nodeChildren.get(nodeSlug)
    if (children === undefined) {
      children = this.relatedEntries({ childrenOf: nodeSlug }).then((entries) =>
        entries
          .filter(
            ({ record, digest }) =>
              digest.terminal === undefined &&
              record.ticket !== undefined &&
              digestNodeTargets(digest).includes(nodeSlug),
          )
          .map(({ record }) => record),
      )
      this.nodeChildren.set(nodeSlug, children)
      // A failed read is not memoized: the next landing turn retries it.
      const memo = this.nodeChildren
      const read = children
      read.catch(() => {
        if (memo.get(nodeSlug) === read) memo.delete(nodeSlug)
      })
    }
    return children
  }

  /** The gate's verdict for one child of an optimization node, from the
   * child's and the node's reduced facts. The turn costs at most one reduced
   * read per other in-flight attempt, and only for a would-be request or
   * landing; its candidates come from the node's children index, so it never
   * lists the repository. */
  private async landingVerdict(
    record: BuildRecord,
    nodeSlug: string,
  ): Promise<{
    verdict: LandingGateVerdict
    state: BuildState
    node: BuildState
    status: AttemptStatus
    attempt?: InFlightAttempt | PendingRejection
    candidate?: string
    nodeHead?: string
  }> {
    const facts = await this.store.buildFacts(record.slug)
    const state = facts.state
    const node = (await this.store.buildFacts(nodeSlug)).state
    const digest = node.optimization!
    const { status, attempt } = this.attemptOf(node, record)
    const candidate = candidateHead(state)
    // The head the child would land on, once its candidate sits on it: a
    // measurement against any other base would be stale before it lands.
    const parent =
      state.kind === 'node'
        ? state.integration?.cycle?.parent
        : (facts.log.restack.completed?.targetBase ?? facts.log.restack.initialBase)
    const observed =
      state.kind === 'node' ? state.nodeRestack?.observedParent?.sha : facts.log.restack.target?.sha
    const nodeHead = observed !== undefined && observed === parent ? observed : undefined
    const lm = state.landingMeasurement
    const input = {
      digest,
      attempt: status,
      lm,
      candidate,
      nodeHead,
      self: record.slug,
      regressionAnswered:
        lm?.request !== undefined &&
        state.answeredEscalations.some((e) => e.id === regressionEscalationId(lm.request!.id)),
    }
    let verdict = landingMeasurementGate(input)
    if (verdict === 'land' || verdict === 'request') {
      const key = this.attemptKey()
      const self = record.ticket && key(record.ticket)
      if (digest.inFlight.some((entry) => key(entry.ticket) !== self)) {
        const wanted = new Set(digest.inFlight.map((entry) => key(entry.ticket)))
        const candidates: TurnCandidate[] =
          record.ticket !== undefined ? [{ slug: record.slug, ticket: record.ticket, state }] : []
        for (const other of await this.childrenOf(nodeSlug)) {
          if (other.slug === record.slug || !wanted.has(key(other.ticket!))) continue
          const otherState = (await this.store.buildFacts(other.slug)).state
          if (
            this.boundedListings &&
            (await this.checkCompatibility({ record: other }, otherState))
          )
            continue
          if (otherState.target?.build !== nodeSlug) continue
          candidates.push({ slug: other.slug, ticket: other.ticket!, state: otherState })
        }
        verdict = landingMeasurementGate({
          ...input,
          turn: selectTurnHolder(digest, candidates, key),
        })
      }
    }
    return { verdict, state, node, status, attempt, candidate, nodeHead }
  }

  /** Raise one kernel escalation on a child at landing, deduplicated by id
   * against open and answered escalations. */
  private async raiseLandingEscalation(
    slug: string,
    state: BuildState,
    id: string,
    question: string,
  ): Promise<void> {
    if (
      state.openEscalations.some((e) => e.id === id) ||
      state.answeredEscalations.some((e) => e.id === id)
    )
      return
    await this.store.append(slug, {
      actor: KERNEL,
      type: 'escalation.raised',
      payload: { id, phase: 'finalize', source: 'agent', question: question.slice(0, 8000) },
    } satisfies EventWrite<'escalation.raised'>)
  }

  /**
   * The measurement landing gate for a ready, authorized child of an
   * optimization node (SPEC §15.7). Returns the measured pair when the child
   * may land now; otherwise it did this poll's one action (request a
   * measurement, escalate, settle and close) or waits, and returns a reason
   * the caller stops on. The node writer lease is never held here.
   */
  private async optimizationLandingGate(
    record: BuildRecord,
    nodeSlug: string,
    workspacePath: string,
    pr: number,
  ): Promise<
    | { kind: 'land'; measured: { candidate: string; baseline: string } }
    | { kind: 'wait' }
    | { kind: 'closed'; result: Awaited<ReturnType<NonNullable<Forge['closePr']>>> }
  > {
    const gate = await this.landingVerdict(record, nodeSlug)
    const { verdict, state, node, attempt, candidate, nodeHead } = gate
    const digest = node.optimization!
    switch (verdict) {
      case 'land':
        return { kind: 'land', measured: { candidate: candidate!, baseline: nodeHead! } }
      case 'request': {
        if (gate.status === 'in-flight') {
          const harnessId = harnessEscalationId(candidate!)
          // An answered harness escalation still never measures this head.
          if (
            state.openEscalations.some((e) => e.id === harnessId) ||
            state.answeredEscalations.some((e) => e.id === harnessId)
          )
            return { kind: 'wait' }
          const recorded = headPathsFor(state, candidate)
          // Wait for the head's recorded paths, as `landing.deferred` does.
          if (!recorded.recorded) return { kind: 'wait' }
          const paths =
            recorded.record.total > recorded.record.preview.length
              ? (await readHeadPaths(this.store, record.slug, recorded.record)).paths
              : recorded.record.preview
          const matches = compilePathSelectors(digest.objective.metric.harness)
          const edited = paths.filter((path) => matches(path))
          if (edited.length > 0) {
            await this.raiseLandingEscalation(
              record.slug,
              state,
              harnessId,
              `Attempt head ${candidate} changes ${edited.length} harness path(s) of optimization node ${nodeSlug}: ${edited.slice(0, 20).join(', ')}${edited.length > 20 ? ', …' : ''}. An attempt may not change how it is measured, so this candidate will not be measured or landed. Revise the attempt without the harness edit, or abort it.`,
            )
            return { kind: 'wait' }
          }
        }
        await this.store.appendIfCurrent(record.slug, state.lastSeq, {
          actor: DISPATCHER,
          type: 'attempt.measurement-requested',
          payload: {
            id: this.deps.ids('measure'),
            node: nodeSlug,
            candidate: candidate!,
            baseline: nodeHead!,
            harnessPin: digest.accepted.harnessPin,
            revision: digest.revision,
            metric: digest.objective.metric,
            ...(digest.objective.metric.kind === 'panel'
              ? { purpose: digest.objective.purpose }
              : {}),
          },
        })
        return { kind: 'wait' }
      }
      case 'regressed': {
        const result = state.landingMeasurement!.result!
        const medians = result.medians
          ? `baseline median ${result.medians.baseline}, candidate median ${result.medians.candidate}`
          : `win rate ${result.winRate}`
        await this.raiseLandingEscalation(
          record.slug,
          state,
          regressionEscalationId(result.request),
          `Child ${record.slug} regresses optimization node ${nodeSlug}'s metric beyond epsilon: ${medians}, delta ${result.delta}, epsilon ${measurementThreshold(digest.objective, result)} (measured ${candidate} on ${nodeHead}). It will not land. Answer to measure it again, or abort it.`,
        )
        return { kind: 'wait' }
      }
      case 'no-improvement': {
        const result = state.landingMeasurement!.result!
        await settleAttempt(
          this.store,
          nodeSlug,
          {
            proposal: attempt!.proposal,
            ticket: attempt!.ticket,
            build: record.slug,
            ...(record.branch !== undefined && attemptBranchPublished(state)
              ? { branch: record.branch }
              : {}),
          },
          'no-improvement',
          { measurement: settlementMeasurement(result) },
        )
        return this.closeSettledAttempt(record, workspacePath, pr)
      }
      case 'settled':
        return this.closeSettledAttempt(record, workspacePath, pr)
      case 'pending':
      case 'wait-turn':
      case 'wait-progress':
      case 'stale':
        return { kind: 'wait' }
    }
  }

  /** Settle a merged attempt `accepted` with the measurement of the head
   * that landed. Without one (a forge-side human merge bypassed the gate) it
   * marks the attempt `attempt.merged-unmeasured` on the node, where it keeps
   * its slot until an operator settles it, and records one followup. */
  private async settleMergedAttempt(
    record: BuildRecord,
    state: BuildState,
    sha: string,
  ): Promise<void> {
    const attempt = await this.terminalAttempt(record, state)
    if (attempt.status !== 'in-flight') return
    const identity = {
      proposal: attempt.attempt!.proposal,
      ticket: attempt.attempt!.ticket,
    }
    const measured = mergedAttemptMeasurement(state.landingMeasurement, attempt.node, sha)
    if (measured.kind === 'measured') {
      await settleAttempt(
        this.store,
        attempt.node,
        { ...identity, build: record.slug },
        'accepted',
        { measurement: settlementMeasurement(measured.result), head: sha },
      )
      return
    }
    const marked = await markUnmeasuredMerge(this.store, attempt.node, identity, {
      build: record.slug,
      sha,
      reason: measured.reason,
      ...(measured.measuredCandidate !== undefined
        ? { measuredCandidate: measured.measuredCandidate }
        : {}),
    })
    if (marked)
      await this.store.append(record.slug, {
        actor: KERNEL,
        type: 'observation.recorded',
        payload: {
          id: this.deps.ids('obs'),
          kind: 'followup',
          summary: `Attempt ${identity.proposal} merged as ${sha} without a landing measurement of that head (${measured.reason}), so it cannot settle as accepted. It keeps its concurrency slot on node ${attempt.node} until an operator runs \`ab objective ${attempt.node} --settle-unmeasured ${identity.proposal} --policy release-unmeasured\`.`,
          refs: [sha],
        },
      })
  }

  /** Close a settled attempt's PR without merging. The `closed` epilogue
   * then completes the build; no implement round follows. */
  private async closeSettledAttempt(
    record: BuildRecord,
    workspacePath: string,
    pr: number,
  ): Promise<{ kind: 'closed'; result: Awaited<ReturnType<NonNullable<Forge['closePr']>>> }> {
    const closePr = this.deps.forge.closePr
    if (closePr === undefined)
      throw new Error(
        `selected forge "${this.deps.forge.name}" does not implement closePr; upgrade its plugin`,
      )
    const result = await closePr.call(this.deps.forge, workspacePath, pr)
    if (
      result.state === 'closed' &&
      (await this.store.buildFacts(record.slug)).state.prState !== 'closed'
    )
      await this.store.append(record.slug, {
        actor: DISPATCHER,
        type: 'pr.closed',
        payload: {},
      } satisfies EventWrite<'pr.closed'>)
    return { kind: 'closed', result }
  }

  /** Whether the pair measured for landing is still the gate's `land` pair:
   * the publication-time check inside the node writer, separate from the
   * measurement-independent readiness that admits the gate. */
  private async measuredPairCurrent(
    record: BuildRecord,
    nodeSlug: string,
    pair: { candidate: string; baseline: string },
  ): Promise<boolean> {
    await this.store.refreshBuild(record.slug)
    await this.store.refreshBuild(nodeSlug)
    const gate = await this.landingVerdict(record, nodeSlug)
    return (
      gate.verdict === 'land' &&
      gate.candidate === pair.candidate &&
      gate.nodeHead === pair.baseline
    )
  }

  /** The attempt status of a child at one of its terminal paths, from its
   * node's reduced facts: one read, not recurring. */
  private async terminalAttempt(
    record: BuildRecord,
    state: Pick<BuildState, 'target'>,
  ): Promise<{
    node: string
    status: AttemptStatus
    attempt?: InFlightAttempt | PendingRejection
  }> {
    if (state.target === undefined) return { node: '', status: 'none' }
    const node = (await this.store.buildFacts(state.target.build)).state
    return { node: state.target.build, ...this.attemptOf(node, record) }
  }

  /**
   * The node-side duties of each settled, non-accepted attempt, once its
   * build is done: delete a declined or no-improvement attempt's published
   * build branch (SPEC §15.7), then move its ticket to the rejected role
   * (SPEC §13), the one owner of that move. An entry waits until its attempt
   * build is done, so no terminal path can hand the ticket back to triage
   * afterwards. Zero reads while nothing is pending; otherwise at most one
   * reduced read per entry with work, which admission bounds by the node's
   * concurrency. Never lists the repository.
   */
  private async sweepAttemptRejections(record: BuildRecord, state: BuildState): Promise<boolean> {
    const rejectedState = this.deps.config.tickets.rejectedState
    // Without a rejected role only a branch obligation is work to do.
    const pending = (state.optimization?.rejections ?? []).filter(
      (entry) => entry.branch !== undefined || rejectedState !== undefined,
    )
    if (pending.length === 0) return false
    let wrote = false
    for (const entry of pending) {
      let attemptRecord: BuildRecord | null = null
      let attemptState: BuildState | undefined
      if (entry.build !== undefined) {
        attemptRecord = await this.store.getBuild(entry.build)
        if (attemptRecord !== null) {
          attemptState = (await this.store.buildFacts(entry.build)).state
          if (attemptState.status !== 'done') continue
        }
      }
      if (entry.branch !== undefined) {
        const cleanup = await this.cleanupAttemptBranch(
          record,
          state,
          entry,
          attemptRecord,
          attemptState,
        )
        if (cleanup !== 'unchanged') wrote = true
        // The ticket moves only once the obligation is met, so the entry
        // keeps its slot while cleanup is pending.
        if (cleanup !== 'deleted') continue
      }
      if (rejectedState === undefined) continue
      const id = resolveTicketRef(
        this.store.repositoryFacts().ticketMigrations,
        entry.ticket,
        this.deps.tickets.name,
        entry.build,
      ).id
      const ticket = await moveTicketToRole(
        this.deps.tickets,
        this.deps.config.tickets,
        id,
        'rejected',
      )
      const rejected = ticket.state ?? rejectedState
      await this.deps.tickets.comment(
        id,
        `attempt ${entry.proposal} settled as ${entry.outcome}; moved to ${rejected}`,
      )
      await this.store.append(record.slug, {
        actor: DISPATCHER,
        type: 'attempt.ticket-rejected',
        payload: { proposal: entry.proposal, ticket: entry.ticket, state: rejected },
      } satisfies EventWrite<'attempt.ticket-rejected'>)
      wrote = true
    }
    return wrote
  }

  /**
   * Delete one settled attempt's published build branch and record it, or
   * record why it could not be deleted. The guards refuse any branch that is
   * not exactly this done attempt build's own, so cleanup never touches the
   * node's branch, its base, or another build's contribution. A delete of an
   * already-absent branch succeeds; a crash before the record repeats it.
   * A failure is recorded only when its error changed, and the settlement is
   * never touched, so a retry cannot change the outcome.
   */
  private async cleanupAttemptBranch(
    node: BuildRecord,
    nodeState: BuildState,
    entry: PendingRejection,
    attemptRecord: BuildRecord | null,
    attemptState: BuildState | undefined,
  ): Promise<'deleted' | 'failed' | 'unchanged'> {
    const branch = entry.branch!
    const refusal =
      entry.build === undefined
        ? 'the settlement names no attempt build'
        : attemptRecord === null || attemptState === undefined
          ? `attempt build ${entry.build} does not exist`
          : attemptRecord.branch !== branch
            ? `branch ${branch} is not attempt build ${entry.build}'s branch`
            : attemptState.target?.build !== node.slug
              ? `attempt build ${entry.build} does not target node ${node.slug}`
              : branch === node.branch ||
                  branch === nodeState.baseBranch ||
                  branch === this.deps.config.baseBranch
                ? `branch ${branch} is the node's own or base branch`
                : undefined
    let error = refusal
    if (error === undefined) {
      const forge = this.deps.forge
      try {
        if (forge.deleteBranch === undefined)
          throw new Error(
            `selected forge "${forge.name}" does not implement deleteBranch; upgrade its plugin`,
          )
        // Local forges treat workspacePath as a git cwd: pass the physical
        // checkout, as abort cleanup does. API forges ignore the argument.
        await forge.deleteBranch.call(forge, this.deps.checkout ?? this.deps.repo, branch)
        await this.store.append(node.slug, {
          actor: DISPATCHER,
          type: 'attempt.branch-deleted',
          payload: { proposal: entry.proposal, build: entry.build!, branch },
        } satisfies EventWrite<'attempt.branch-deleted'>)
        return 'deleted'
      } catch (caught) {
        rethrowAuthorityLapse(caught)
        if (caught instanceof ForgeCooldown) throw caught
        error = caught instanceof Error || isForgeFailure(caught) ? caught.message : String(caught)
      }
    }
    const recorded = error.slice(0, 2000) || 'branch deletion failed'
    if (entry.branchCleanupError === recorded) return 'unchanged'
    await this.store.append(node.slug, {
      actor: DISPATCHER,
      type: 'attempt.branch-cleanup-failed',
      payload: {
        proposal: entry.proposal,
        ...(entry.build !== undefined ? { build: entry.build } : {}),
        branch,
        error: recorded,
      },
    } satisfies EventWrite<'attempt.branch-cleanup-failed'>)
    return 'failed'
  }

  private async cleanupAborted(
    record: BuildRecord,
    events: CurrentBuildFacts,
    report: TickReport,
  ): Promise<void> {
    const store = this.store
    const { tickets, forge } = this.deps
    const branch = record.branch
    if (events.state.target && branch && events.state.pr) {
      const target = await store.getBuild(events.state.target.build)
      if (target?.branch) {
        const active = (await store.buildFacts(target.slug)).state.nodeRestack?.active
        if (active?.operation === 'landing' && active.source === record.slug) {
          await this.withKernelRepository((workspacePath) =>
            landIntoNode({
              store,
              forge: this.kernelForge(),
              exec: forge.kernelExec ?? this.deps.exec,
              workspacePath,
              slug: record.slug,
              node: target.slug,
              branch,
              destination: target.branch!,
              pr: events.state.pr!.number,
              holder: this.deps.ids('node-writer'),
              id: active.id,
              eligible: async () => false,
            }),
          )
          if (
            (await store.buildFacts(target.slug)).state.nodeRestack?.active?.source === record.slug
          )
            return
          Object.assign(events, (await readBuildFacts(store, record.slug)).value)
        }
      }
    }
    if (
      events.state.kind === 'node' &&
      branch &&
      !(await this.withKernelRepository((workspacePath) =>
        settleClosedNode({
          store,
          forge: this.kernelForge(),
          exec: forge.kernelExec ?? this.deps.exec,
          workspacePath,
          slug: record.slug,
          branch,
          holder: this.deps.ids('node-writer'),
        }),
      ))
    )
      return
    // Whether this build ever owned a local checkout workspace, judged on the
    // provisioned facts (not the open one, which is null when the build never
    // provisioned or already released — only the former must skip the
    // local-branch git step; a released local workspace may still have left a
    // branch in the checkout). Remote workspaces never create a local branch
    // in the main checkout, and origin mode has no checkout at all: the
    // local-branch git step is skipped, and the saga's later steps tolerate
    // its absence.
    const hadLocalWorkspace = events.localWorkspace
    const has = (type: AbEvent['type']): boolean => events.seenTypes.includes(type)
    const append = async <T extends EventWrite['type']>(write: EventWrite<T>): Promise<void> => {
      const _event = await store.append(record.slug, write)
      Object.assign(events, (await readBuildFacts(store, record.slug)).value)
    }
    const fail = (operation: string, identity: string, error: unknown): never => {
      rethrowAuthorityLapse(error)
      if (error instanceof ForgeCooldown || isForgeFailure(error)) throw error
      const detail = error instanceof Error || isForgeFailure(error) ? error.message : String(error)
      throw new Error(
        `abort cleanup ${operation} failed for ${identity}; remaining cleanup will retry on next dispatcher tick — ${detail}`,
      )
    }

    if (record.lease !== undefined) {
      try {
        await store.releaseLease(record.slug, record.lease.holder)
      } catch (error) {
        fail('lease release', `build ${record.slug}`, error)
      }
    }

    const reduced = events.state
    if (reduced.pr !== undefined && !has('pr.closed') && !has('pr.merged')) {
      const closePr = forge.closePr
      if (closePr === undefined) {
        fail(
          'PR close',
          `${forge.name} PR #${reduced.pr.number}`,
          new Error(
            `selected forge "${forge.name}" does not implement closePr; upgrade its plugin`,
          ),
        )
      }
      try {
        const result = await closePr!.call(
          forge,
          this.forgeWorkspacePath(events),
          reduced.pr.number,
        )
        await append(
          result.state === 'merged'
            ? {
                actor: DISPATCHER,
                type: 'pr.merged',
                payload: await this.mergeEvidence(
                  record,
                  this.forgeWorkspacePath(events),
                  result.sha,
                  reduced.kind,
                ),
              }
            : { actor: DISPATCHER, type: 'pr.closed', payload: {} },
        )
      } catch (error) {
        fail('PR close', `${forge.name} PR #${reduced.pr.number}`, error)
      }
    }

    // A child the forge reports merged still carries its links up to its node.
    if (events.state.prState === 'merged') await this.recordNodeIssueLinks(record.slug)

    try {
      const released = await this.releaseWorkspace(record.slug, events, 'abort')
      if (released !== undefined)
        Object.assign(events, (await readBuildFacts(store, record.slug)).value)
    } catch (error) {
      fail('workspace release', `build ${record.slug}`, error)
    }

    // A provider push happens before its completion fact is appended. Always
    // attempt the exact idempotent delete so an abort in that crash window
    // cannot strand an otherwise unobservable remote branch.
    if (branch !== undefined && !has('abort.remote-branch-deleted')) {
      const deleteBranch = forge.deleteBranch
      if (deleteBranch === undefined) {
        fail(
          'remote branch deletion',
          `${forge.name} branch ${branch}`,
          new Error(
            `selected forge "${forge.name}" does not implement deleteBranch; upgrade its plugin`,
          ),
        )
      }
      try {
        // Local forges treat workspacePath as a git cwd: pass the physical
        // checkout, not the store identity (an origin URL in checkout mode).
        // API forges ignore the argument.
        await deleteBranch!.call(forge, this.deps.checkout ?? this.deps.repo, branch)
        await append({
          actor: DISPATCHER,
          type: 'abort.remote-branch-deleted',
          payload: { branch },
        })
      } catch (error) {
        fail('remote branch deletion', `${forge.name} branch ${branch}`, error)
      }
    }

    if (branch !== undefined && !has('abort.local-branch-deleted') && hadLocalWorkspace) {
      const ref = `refs/heads/${branch}`
      try {
        // Local-branch cleanup runs in the physical checkout — the store
        // identity is an origin URL (or a path only for origin-less fixtures),
        // and git with cwd = a URL fails the whole saga.
        const cwd = this.deps.checkout ?? this.deps.repo
        const valid = await this.deps.exec(['git', 'check-ref-format', ref], {
          cwd,
        })
        if (valid.exitCode !== 0) throw new Error(`invalid exact build ref ${ref}`)
        const deleted = await this.deps.exec(['git', 'update-ref', '-d', ref], {
          cwd,
        })
        if (deleted.exitCode !== 0) {
          throw new Error(
            deleted.stderr.trim() || deleted.stdout.trim() || `git exited ${deleted.exitCode}`,
          )
        }
        await append({
          actor: DISPATCHER,
          type: 'abort.local-branch-deleted',
          payload: { branch },
        })
      } catch (error) {
        fail('local branch deletion', ref, error)
      }
    }

    // Abort cleanup is the only writer for aborted builds: the first abort
    // request fixes whether an operator or a node stop caused it. The node moves the ticket
    // to the rejected role, so none of the triage hand-back below applies.
    const attempt = await this.terminalAttempt(record, events.state)
    if (attempt.status === 'in-flight')
      try {
        if (events.state.prState === 'merged' && events.state.mergedSha)
          await this.settleMergedAttempt(record, events.state, events.state.mergedSha)
        else
          await settleAttempt(
            store,
            attempt.node,
            {
              proposal: attempt.attempt!.proposal,
              ticket: attempt.attempt!.ticket,
              build: record.slug,
            },
            events.latestAbort?.payload.origin?.kind === 'optimization-stop'
              ? 'stopped'
              : 'aborted',
            { note: events.latestAbort?.payload.reason?.trim() || undefined },
          )
      } catch (error) {
        fail('attempt settlement', `build ${record.slug}`, error)
      }
    const handback = record.ticket !== undefined && attempt.status === 'none'

    if (handback && record.ticket !== undefined && !has('abort.ticket-returned')) {
      const label = 'autobuild:aborted'
      try {
        const id = await this.currentTicketId(record)
        const current = await tickets.get(id)
        if (current === null) throw new Error(`ticket no longer exists in ${tickets.name}`)
        // Labels are a union-only update, so blockedBy is never touched.
        if (!current.labels.includes(label)) {
          await tickets.update(id, {
            labels: [...current.labels, label],
          })
        }
        const requested = events.latestAbort?.payload.to ?? 'triage'
        const reason = events.latestAbort?.payload.reason?.trim() || undefined
        const missing =
          requested === 'ready' ? specConformance(current.body).missing : ([] as string[])
        const role: AbortDestination =
          requested === 'ready' && missing.length === 0 ? 'ready' : 'triage'
        const triageState = this.triageState()
        const state = role === 'ready' ? this.deps.config.tickets.readyState : triageState
        // The one ticket move: straight to the destination, never via triage.
        await tickets.transition(id, state)
        this.ticketsMoved()
        await tickets.comment(
          id,
          (missing.length > 0
            ? `build ${record.slug} aborted — returned to ${state} instead of ${this.deps.config.tickets.readyState}: ` +
              'the ticket does not conform to the spec standard (.agents/skills/ab-guide/references/spec-standard.md).\n' +
              `Missing: ${missing.join('; ')}.`
            : `build ${record.slug} aborted — returned to ${state}`) +
            (reason !== undefined ? `\nReason: ${reason}` : ''),
        )
        await append({
          actor: DISPATCHER,
          type: 'abort.ticket-returned',
          payload: {
            ticket: record.ticket,
            state,
            label,
            role,
            ...(requested !== role ? { requested } : {}),
            ...(reason !== undefined ? { reason: reason.slice(0, 2000) } : {}),
            ...(missing.length > 0 ? { missing } : {}),
          },
        })
      } catch (error) {
        fail('ticket handback', `${tickets.name} ticket ${record.ticket.id}`, error)
        return
      }
    }

    // Reported from the checkpoint, never a re-read of the ticket, so a
    // retry reports exactly what the committed move did.
    if (handback) {
      try {
        const returned = events.latestTicketReturned
        if (returned?.type !== 'abort.ticket-returned')
          throw new Error('abort.ticket-returned checkpoint is not readable')
        const checkpoint = returned.payload
        const role: AbortDestination =
          checkpoint.role ??
          (checkpoint.state === this.deps.config.tickets.readyState ? 'ready' : 'triage')
        await this.reportBuildHandback(record.slug, {
          ticket: await this.handbackTicket(record),
          build: record.slug,
          cause: 'abort',
          state: checkpoint.state,
          role,
          ...(checkpoint.requested !== undefined ? { requested: checkpoint.requested } : {}),
          ...(checkpoint.reason !== undefined ? { reason: checkpoint.reason } : {}),
          ...(checkpoint.missing !== undefined ? { missing: checkpoint.missing } : {}),
        })
      } catch (error) {
        fail('hand-back report', `build ${record.slug}`, error)
        return
      }
    }

    await append({
      actor: DISPATCHER,
      type: 'build.completed',
      payload: { outcome: 'abandoned' },
    })
    if (handback) await this.settleBuildHandback(record.slug)
    await this.reclaimPrAttachments(record.slug, events)
    report.abandoned += 1
  }

  /** Settle an optimization attempt its implementer declined (RFC 0005
   * §6.2): record `attempt.settled {declined}` on the node, release the
   * workspace and lease, then complete the build unmerged. The completion is
   * last, so a crash anywhere earlier retries on the next tick; an attempt no
   * longer in flight was already settled and is not settled again. The
   * node rejection sweep moves the ticket after completion. */
  private async settleDeclinedAttempt(record: BuildRecord, events: CurrentBuildFacts) {
    const store = this.store
    const declined = events.state.declined!
    const target = events.state.target
    const created = events.created
    // `ab done` refuses a decline outside an attempt, so a declined build
    // always targets a node; append nothing if that invariant is broken.
    if (target === undefined || created?.type !== 'build.created') return
    const node = (await store.buildFacts(target.build)).state
    const key = migrationIdentity(store.repositoryFacts().ticketMigrations, this.deps.tickets.name)
    const attempt = optimizationAttempt(node.optimization, created.payload.ticket, (ref) =>
      key(ref, record.slug),
    )
    if (attempt !== undefined)
      await settleAttempt(
        store,
        target.build,
        {
          proposal: attempt.proposal,
          ticket: attempt.ticket,
          build: record.slug,
          ...(record.branch !== undefined && attemptBranchPublished(events.state)
            ? { branch: record.branch }
            : {}),
        },
        'declined',
        { note: declined.reason },
      )
    if (record.lease !== undefined) await store.releaseLease(record.slug, record.lease.holder)
    await this.releaseWorkspace(record.slug, events)
    await store.append(record.slug, {
      actor: DISPATCHER,
      type: 'build.completed',
      payload: { outcome: 'closed-unmerged' },
    } satisfies EventWrite<'build.completed'>)
  }

  /** A discard is recovery from dispatcher plumbing, not judgment about the
   * ticket. Return it to the configured Ready state and terminalize last so
   * every partial cleanup is retried after a crash. */
  private async cleanupDiscarded(
    record: BuildRecord,
    events: CurrentBuildFacts,
    report: TickReport,
  ): Promise<void> {
    const store = this.store
    await this.releaseWorkspace(record.slug, events, 'discard')
    if (record.lease !== undefined) {
      await store.releaseLease(record.slug, record.lease.holder)
    }
    await this.returnBuildTicket(
      record,
      events,
      'discard',
      'ready',
      (state) => `build ${record.slug} was discarded during dispatch — returned to ${state}`,
    )
    await store.append(record.slug, {
      actor: DISPATCHER,
      type: 'build.completed',
      payload: { outcome: 'discarded' },
    } satisfies EventWrite<'build.completed'>)
    if (record.ticket !== undefined) await this.settleBuildHandback(record.slug)
    report.discarded += 1
  }

  /** Inspection is evidence, never a prerequisite for observing a merge. */
  private async mergeEvidence(
    record: BuildRecord,
    workspacePath: string,
    sha: string,
    kind?: 'work' | 'node',
  ): Promise<{ sha: string; buildTrailerPresent?: boolean }> {
    if (kind === 'node') await this.recoverNodeContributions({ slug: record.slug, sha })
    const read = this.deps.forge.readCommitMessage
    if (read === undefined) return { sha }
    try {
      const message = await read.call(this.deps.forge, workspacePath, sha)
      return {
        sha,
        buildTrailerPresent: hasBuildTrailer(message, record.slug),
      }
    } catch (error) {
      rethrowAuthorityLapse(error)
      await this.store.append(record.slug, {
        actor: KERNEL,
        type: 'observation.recorded',
        payload: {
          id: this.deps.ids('obs'),
          kind: 'followup',
          summary: `Merged commit ${sha} identity inspection failed; inspect its Autobuild-Build trailer manually: ${error instanceof Error || isForgeFailure(error) ? error.message : String(error)}`,
          refs: [sha],
        },
      })
      return { sha }
    }
  }

  /** Forge CI on a finished leaf (§15.7). Compares this poll's observation
   * with the reduced `ciFailure` in hand and appends only on a transition, so
   * an unchanged head reads no store rows. A failure recorded for a head the
   * PR no longer has is cleared first, on the proof of this poll's PR read
   * alone. Unknown CI (no capability, any read failure, a truncated listing
   * with no visible failure) records nothing: never green, never red, and
   * never a janitor failure. */
  private async observeHeadChecks(
    record: BuildRecord,
    state: BuildState,
    prState: Extract<PrState, { state: 'open' }>,
    workspacePath: string,
  ): Promise<void> {
    if (!ciChecksObservable(state)) return
    const pr = state.pr!
    const liveHead = prState.headSha ?? pr.headSha
    let prior = state.ciFailure
    const append = async (
      transition: (current: BuildState) => boolean,
      event: EventWrite<'pr.checks-failed'> | EventWrite<'pr.checks-cleared'>,
    ): Promise<boolean> => {
      const current = (await this.store.buildFacts(record.slug)).state
      if (!ciChecksObservable(current) || current.pr?.headSha !== pr.headSha) return false
      if (!transition(current)) return false
      // A lost race is observed again on the next poll.
      return (await this.store.appendIfCurrent(record.slug, current.lastSeq, event)) !== null
    }
    // An observed CI transition on the live head; a cleared failure for a
    // head the PR no longer has may follow the kernel's own push (#1509).
    const observed = () =>
      this.noteForgeChange({
        kind: 'pr-check',
        check: 'ci',
        pr: pr.number,
        head: liveHead,
        ...(state.baseBranch !== undefined ? { targetBranch: state.baseBranch } : {}),
      })
    if (prior && (prior.head !== liveHead || prior.buildHead !== pr.headSha)) {
      const stale = prior
      await append(
        (current) =>
          current.ciFailure !== undefined &&
          ciFailureKey(current.ciFailure) === ciFailureKey(stale),
        {
          actor: DISPATCHER,
          type: 'pr.checks-cleared',
          payload: { pr: pr.number, head: stale.head, cause: 'head-changed' },
        },
      )
      prior = undefined
    }
    const forge = this.deps.forge
    if (!forge.inspectHeadChecks) return
    let checks: HeadChecks
    try {
      checks = await forge.inspectHeadChecks(workspacePath, liveHead)
    } catch (error) {
      rethrowAuthorityLapse(error)
      return
    }
    if (checks.kind === 'unknown') return
    if (checks.failing.length > 0) {
      const payload = {
        pr: pr.number,
        head: liveHead,
        buildHead: pr.headSha,
        checks: checks.failing.slice(0, CI_FAILURE_PREVIEW),
        total: checks.failing.length,
        digest: failingSetDigest(checks.failing),
      }
      const key = ciFailureKey(payload)
      if (prior && ciFailureKey(prior) === key) return
      if (
        await append(
          (current) => current.ciFailure === undefined || ciFailureKey(current.ciFailure) !== key,
          { actor: DISPATCHER, type: 'pr.checks-failed', payload },
        )
      )
        observed()
      return
    }
    if (!prior) return
    const cleared = prior
    if (
      await append(
        (current) =>
          current.ciFailure !== undefined &&
          ciFailureKey(current.ciFailure) === ciFailureKey(cleared),
        {
          actor: DISPATCHER,
          type: 'pr.checks-cleared',
          payload: {
            pr: pr.number,
            head: cleared.head,
            cause: checks.pending ? 'pending' : 'passing',
          },
        },
      )
    )
      observed()
  }

  /** Post-PR epilogue (§15.7): poll the forge, emit `pr.*` facts (deduped
   * against the reduced `prState`), release/complete, project to the ticket. */
  private async checkPr(
    record: BuildRecord,
    // `workspace` is the open workspace fact; `history` loads the raw log, which
    // only the branches that act on a PR transition need.
    source: {
      history: () => Promise<CurrentBuildFacts>
      workspace: OpenBuildWorkspace | null
      /** An execution is recorded open (started, not yet ended). */
      executionOpen: boolean
      observed?: (pr: Awaited<ReturnType<Forge['getPrState']>>) => void
    },
    state: BuildState,
    report: TickReport,
    launched: Set<string>,
    executionLeaseLive: boolean,
    observedPr?: Awaited<ReturnType<Forge['getPrState']>>,
  ): Promise<void> {
    const store = this.store
    const { tickets, forge } = this.deps
    if (await deferMixedVersion(store, record.slug)) return
    const pr = state.pr
    if (!pr) return
    // Forge calls run from the workspace when it still exists (it does until
    // the build completes); fall back to the repo itself for odd logs.
    const workspacePath = this.forgeWorkspacePathOf(source.workspace)
    const integration = state.kind === 'node'
    const nodeTarget = state.target !== undefined
    const target = nodeTarget ? await store.getBuild(state.target!.build) : null
    const reservation = target
      ? (await store.buildFacts(target.slug)).state.nodeRestack?.active
      : undefined
    const recoverLanding =
      reservation?.operation === 'landing' && reservation.source === record.slug
    let prState: Awaited<ReturnType<typeof forge.getPrState>>
    try {
      prState = observedPr ?? (await forge.getPrState(workspacePath, pr.number))
    } catch (error) {
      if (!recoverLanding && state.prState !== 'merged') throw error
      prState = { state: 'open', mergeable: null }
    }
    source.observed?.(prState)
    if (state.prState === 'merged' && state.mergedSha)
      prState = {
        state: 'merged',
        sha: state.mergedSha,
        ...(prState.state === 'merged' && prState.headSha !== undefined
          ? { headSha: prState.headSha }
          : {}),
      }
    let nativeCancelled = false
    if (
      nodeTarget &&
      prState.state === 'open' &&
      !recoverLanding &&
      prState.nativeAutoMerge !== false
    ) {
      const cancelled = await forge.setAutoMerge(workspacePath, pr.number, false)
      if (cancelled.kind !== 'applied')
        throw new Error('node-target native auto-merge cancellation unconfirmed')
      nativeCancelled = true
    }
    // Keep a node PR's keyword lines on its set (refs-only into a parent). A
    // pure comparison with the last confirmed readback: no forge call while
    // nothing changed.
    const issueLinksPending =
      integration && prState.state === 'open' && !executionLeaseLive
        ? nodeIssueLinksSyncPending(state, forge)
        : undefined
    if (issueLinksPending) {
      await forge.updatePrIssueLinks!(workspacePath, pr.number, issueLinksPending)
      await store.append(record.slug, {
        actor: DISPATCHER,
        type: 'node.issue-links-published',
        payload: { pr: pr.number, issueLinks: issueLinksPending },
      } satisfies EventWrite<'node.issue-links-published'>)
    }
    // Converge native state on every poll, including paused and unready builds.
    // A replacement publication invalidates readiness, even if a stale enable
    // finished after the publisher confirmed cancellation.
    const ready = async (candidate: BuildState): Promise<boolean> => {
      if (
        integration
          ? executionLeaseLive ||
            candidate.status === 'paused' ||
            candidate.status === 'done' ||
            candidate.status === 'aborted' ||
            escalationsBeyondJanitor(candidate).length ||
            candidate.pendingCommands.length
          : leafLandingDeclineReason(candidate) !== undefined
      )
        return false
      if (integration) {
        const artifact = await store.getArtifact(record.slug, BUILD_EFFECTIVE_CONFIG_ARTIFACT)
        const config = artifact
          ? composeBuildConfig(parseEffectiveBuildConfig(artifact), this.deps.config)
          : this.deps.config
        return integrationVerified(
          candidate,
          await capturedBuildConfig(store, record.slug, candidate, config),
        )
      }
      const facts = await store.buildFacts(record.slug)
      const decision = await this.decideBuild(
        record.slug,
        withoutJanitorEscalation(facts.state),
        facts.log,
        report,
      )
      return decision?.kind === 'wait' && decision.reason === 'awaiting-pr'
    }
    const candidateOf = async (current: BuildState) =>
      integration
        ? current.integration?.cycle && {
            head: current.integration.cycle.head,
            parent: current.integration.cycle.parent,
            cycle: current.integration.cycle.id,
          }
        : // The leaf candidate's shared definition is `leafLandingCandidate`.
          current.pr && {
            head: current.pr.headSha,
            parent:
              (await store.buildFacts(record.slug)).log.restack.completed?.targetBase ??
              (await store.buildFacts(record.slug)).log.restack.initialBase ??
              '',
            cycle: String(current.finalizeCompletedSeq),
          }
    let isReady = prState.state === 'open' && (await ready(state))
    if (
      prState.state === 'open' &&
      !recoverLanding &&
      (!isReady ||
        !landingAuthorized(state.landing) ||
        !sameLandingCandidate(await candidateOf(state), state.landing?.decision?.candidate))
    ) {
      const cancellation =
        nativeCancelled || prState.nativeAutoMerge === false
          ? { kind: 'applied' as const }
          : await forge.setAutoMerge(workspacePath, pr.number, false)
      if (cancellation.kind !== 'applied') throw new Error('Native merge cancellation unconfirmed')
      nativeCancelled = true
    }
    if (isReady) {
      while (true) {
        const current = (await store.buildFacts(record.slug)).state
        const candidate = await candidateOf(current)
        if (!candidate?.parent || !(await ready(current))) {
          isReady = false
          break
        }
        if (sameLandingCandidate(candidate, current.landing?.decision?.candidate)) {
          state = current
          break
        }
        // A deferred candidate waits for its recorded changed paths: no ticket
        // read, evaluation or append until the head or the policy changes.
        const rules = this.deps.config.landing
        const policy = landingPolicyIdentity(rules)
        const deferral = current.landing?.deferral
        if (deferral?.policy === policy && sameLandingCandidate(candidate, deferral.candidate)) {
          isReady = false
          break
        }
        if (!record.ticket) throw new Error('Merge policy requires a readable source ticket')
        const ticket = await tickets.get(await this.currentTicketId(record))
        if (!ticket)
          throw new Error(
            `Merge policy source ticket ${record.ticket.id} is unavailable; retrying on next poll`,
          )
        const input = {
          from: integration ? ('node' as const) : ('leaf' as const),
          into: current.target
            ? {
                kind: 'node' as const,
                ticket: resolveTicketRef(
                  this.store.repositoryFacts().ticketMigrations,
                  current.target.ticket,
                  this.deps.tickets.name,
                  record.slug,
                ).id,
              }
            : { kind: 'root' as const },
          labels: ticket.labels,
        }
        // Path predicates read the head's already-reduced summary. Only a
        // reached path rule on a head beyond the preview reads the complete
        // set, once per new candidate.
        const recorded = headPathsFor(current, candidate.head)
        let decision = evaluateLandingPolicy(
          rules,
          input,
          recorded.recorded
            ? {
                recorded: true,
                complete: recorded.record.total === recorded.record.preview.length,
                paths: recorded.record.preview,
              }
            : { recorded: false },
        )
        if ('deferred' in decision && decision.deferred === 'paths-incomplete' && recorded.recorded)
          decision = evaluateLandingPolicy(rules, input, {
            recorded: true,
            complete: true,
            paths: (await readHeadPaths(store, record.slug, recorded.record)).paths,
          })
        if (!(await ready(current))) {
          isReady = false
          break
        }
        if ('deferred' in decision) {
          if (decision.deferred !== 'paths-unrecorded')
            throw new Error(
              `Merge policy evaluation stayed ${decision.deferred} on a complete path set`,
            )
          if (
            await store.appendIfCurrent(record.slug, current.lastSeq, {
              actor: DISPATCHER,
              type: 'landing.deferred',
              payload: {
                candidate,
                reason: decision.deferred,
                rule: decision.rule,
                policy,
              },
            })
          ) {
            isReady = false
            break
          }
          continue
        }
        if (
          await store.appendIfCurrent(record.slug, current.lastSeq, {
            actor: DISPATCHER,
            type: 'landing.decided',
            payload: { candidate, ...input, ...decision },
          })
        ) {
          state = (await store.buildFacts(record.slug)).state
          break
        }
      }
    }
    if (
      prState.state === 'open' &&
      !recoverLanding &&
      (nodeTarget || !isReady || !landingAuthorized(state.landing))
    ) {
      const result =
        nativeCancelled || prState.nativeAutoMerge === false
          ? { kind: 'applied' as const }
          : await forge.setAutoMerge(workspacePath, pr.number, false)
      if (result.kind !== 'applied')
        throw new Error('Native merge cancellation unconfirmed; retrying')
      const current = (await store.buildFacts(record.slug)).state
      if (current.landing?.native?.enabled !== false)
        await store.append(record.slug, {
          actor: DISPATCHER,
          type: 'landing.native-applied',
          payload: { enabled: false },
        })
    }
    const command = state.landing?.command
    if (
      command &&
      state.landing?.acknowledgedSeq !== command.seq &&
      (command.kind === 'land' || prState.state !== 'open' || !recoverLanding)
    )
      await store.append(record.slug, {
        actor: DISPATCHER,
        type: 'landing.command-acknowledged',
        payload: { commandSeq: command.seq },
      })
    if (!integration && !recoverLanding && prState.state === 'open')
      await this.observeHeadChecks(record, state, prState, workspacePath)

    // A positive conflict re-enters reconcile before any enable attempt. In
    // particular, an ungated fallback can never race ahead of the conflict
    // event and its full post-reconcile verification cycle.
    if (
      !integration &&
      !recoverLanding &&
      prState.state === 'open' &&
      prState.mergeable === false
    ) {
      // Dedupe: a reduced prState of 'conflicted' means reconcile is already
      // pending (a `reconcile.completed` returns it to 'open').
      if (state.prState === 'conflicted') return
      const events = await source.history()
      const baseSha = await this.baseSha(baseBranchOf(events, this.deps.config))
      const _conflicted = await store.append(record.slug, {
        actor: DISPATCHER,
        type: 'pr.conflicted',
        payload: { baseSha },
      } satisfies EventWrite<'pr.conflicted'>)
      Object.assign(events, (await readBuildFacts(this.store, record.slug)).value)
      if (openWorkspace(events) === null && this.deps.workspaces.recovery !== undefined) {
        // The reconcile workspace is provisioned by the tracked background
        // continuation, whose tail re-attaches the build-runner; this tick
        // never blocks on guest bootstrap.
        const kicked = await this.ensureProvisionContinuation(record, events, 'launch')
        if (kicked === 'kicked') report.provisioning += 1
        else if (kicked === 'budget-wait') report.provisioningDeferred += 1
        report.conflicted += 1
        return
      }
      // A finished build keeps its workspace while parked, even after its
      // environment was lost; the lease sweep reaps and replaces it once the
      // build is admitted, never a runner started in the lost environment.
      const retained = openWorkspace(events)
      if (
        retained !== null &&
        this.workspaceOwner(retained)?.recovery !== undefined &&
        (events.lastExecution === 'lost' || events.lastExecution === 'stopped') &&
        (epilogueLeaf(events.state) || waitParked(events.state))
      ) {
        report.conflicted += 1
        return
      }
      // The dispatcher never runs agents (§15.7): re-attach a build-runner,
      // which executes the reconcile epilogue phase.
      await this.launch(record.slug, launched, report)
      report.conflicted += 1
      return
    }

    // Enabling and the ungated fallback begin from the same durable intent
    // predicate. Only `applied` acknowledges native state. A direct merge is
    // owned solely by this janitor and only after the engine is parked at
    // awaiting-pr (all verify/finalize work complete).
    const commandSeq = state.landing?.command?.seq ?? state.landing?.decision?.seq
    const canApply = async (): Promise<boolean> => {
      if (integration ? executionLeaseLive : state.sessions.open.length > 0) return false
      await store.refreshBuild(record.slug)
      const latest = await store.buildFacts(record.slug)
      if (integration) {
        const artifact = await store.getArtifact(record.slug, BUILD_EFFECTIVE_CONFIG_ARTIFACT)
        const config = artifact
          ? composeBuildConfig(parseEffectiveBuildConfig(artifact), this.deps.config)
          : this.deps.config
        const candidate = latest.state
        if (
          !landingAuthorized(candidate.landing) ||
          candidate.landing?.decision?.seq !== state.landing?.decision?.seq ||
          candidate.status === 'paused' ||
          candidate.status === 'done' ||
          candidate.status === 'aborted' ||
          escalationsBeyondJanitor(candidate).length ||
          candidate.pendingCommands.length ||
          !integrationVerified(
            candidate,
            await capturedBuildConfig(store, record.slug, candidate, config),
          )
        )
          return false
        await this.observeIntegration(record.slug, true)
        if (!record.branch || !latest.state.baseBranch || !forge.compareBranches) return false
        const exact = await forge.compareBranches(latest.state.baseBranch, record.branch)
        const current = (await store.buildFacts(record.slug)).state
        const cycle = current.integration?.cycle
        return (
          landingAuthorized(current.landing) &&
          current.landing?.decision?.seq === state.landing?.decision?.seq &&
          current.status !== 'paused' &&
          current.status !== 'aborted' &&
          current.status !== 'done' &&
          !escalationsBeyondJanitor(current).length &&
          !current.pendingCommands.length &&
          integrationVerified(current, config) &&
          cycle?.head === exact.headSha &&
          cycle.parent === exact.parentSha
        )
      }
      const decision = await this.decideBuild(
        record.slug,
        withoutJanitorEscalation(latest.state),
        latest.log,
        report,
      )
      return (
        latest.state.pr?.number === pr.number &&
        latest.state.prState === 'open' &&
        landingAuthorized(latest.state.landing) &&
        latest.state.landing?.decision?.seq === state.landing?.decision?.seq &&
        sameLandingCandidate(await candidateOf(latest.state), state.landing?.decision?.candidate) &&
        decision?.kind === 'wait' &&
        decision.reason === 'awaiting-pr'
      )
    }
    const integrationPublicationDue =
      !integration ||
      prState.state === 'merged' ||
      this.integrationPollDue(
        this.integrationLandingPolls,
        record.slug,
        `${state.integration?.cycle?.id ?? ''}:${state.verify.results.at(-1)?.seq ?? ''}:${state.landing?.command?.seq ?? state.landing?.decision?.seq ?? ''}:${state.nodeComparison?.headSha ?? ''}:${state.nodeRestack?.observedParent?.sha ?? ''}`,
      )
    if (
      integrationPublicationDue &&
      nodeTarget &&
      (recoverLanding ||
        (prState.state === 'open' &&
          ((landingAuthorized(state.landing) && commandSeq !== undefined) ||
            (integration && state.integration?.intent !== undefined)))) &&
      !executionLeaseLive &&
      record.branch
    ) {
      const priorOp = enterJanitorOperation('publication settlement')
      try {
        if (target?.branch && target.branch === state.baseBranch) {
          if (!recoverLanding && !(await canApply())) {
            const intent = state.integration?.intent
            if (integration && intent)
              await store.append(record.slug, {
                actor: KERNEL,
                type: 'integration.abandoned',
                payload: {
                  id: intent.id,
                  reason: 'Nested merge eligibility changed before reservation',
                },
              })
            return
          }
          // A child of an optimization node also needs a fresh, decisive
          // measurement of its exact pair. Readiness above stays independent of
          // it, so a newly ready child reaches its first request.
          let measured: { candidate: string; baseline: string } | undefined
          let closure: Awaited<ReturnType<NonNullable<Forge['closePr']>>> | undefined
          const optimized = (await store.buildFacts(target.slug)).state.optimization !== undefined
          if (!recoverLanding && optimized) {
            const gate = await this.optimizationLandingGate(
              record,
              target.slug,
              workspacePath,
              pr.number,
            )
            if (gate.kind === 'wait') return
            if (gate.kind === 'land') measured = gate.measured
            else closure = gate.result
          }
          if (closure === undefined) {
            // Recovery of a reserved landing still publishes only a pair the
            // current gate lands: a revised epsilon or ruler since the
            // reservation makes the writer abandon it rather than publish, and
            // the next poll measures or settles it. A write that already
            // happened is recovered by readback before this check runs.
            const pair =
              recoverLanding && optimized && reservation
                ? { candidate: reservation.parent, baseline: reservation.expected }
                : measured
            const preflight = recoverLanding
              ? undefined
              : await preflightNodeLanding(
                  this.kernelForge(),
                  workspacePath,
                  pr.number,
                  record.branch,
                  target.branch,
                )
            const reason =
              preflight ??
              (await this.withKernelRepository((kernelPath) =>
                landIntoNode({
                  store,
                  forge: this.kernelForge(),
                  exec: forge.kernelExec ?? this.deps.exec,
                  workspacePath: kernelPath,
                  slug: record.slug,
                  node: target.slug,
                  branch: record.branch!,
                  destination: target.branch!,
                  pr: pr.number,
                  holder: this.deps.ids('node-writer'),
                  id: this.deps.ids('node-landing').replaceAll('_', '-'),
                  ...(integration
                    ? {
                        stack: {
                          head: state.integration!.cycle!.head,
                          parent: state.integration!.cycle!.parent,
                          cycle: state.integration!.cycle!.id,
                        },
                      }
                    : {}),
                  ...(pair !== undefined ? { measured: pair } : {}),
                  eligible:
                    pair === undefined
                      ? canApply
                      : async () =>
                          (await canApply()) &&
                          (await this.measuredPairCurrent(record, target.slug, pair)),
                }),
              ))
            if (reason && commandSeq !== undefined)
              await recordAutoMergeDeferralObservation(
                store,
                record.slug,
                reason,
                pr.number,
                commandSeq,
                this.deps.ids('obs'),
              )
            if (
              (await store.buildFacts(target.slug)).state.nodeRestack?.active?.source ===
              record.slug
            )
              return
          }
          await store.refreshBuild(record.slug)
          state = (await store.buildFacts(record.slug)).state
          if (closure !== undefined) prState = closure
          if (state.prState === 'merged') {
            if (state.mergedSha) prState = { state: 'merged', sha: state.mergedSha }
          }
        } else if (commandSeq !== undefined) {
          await recordAutoMergeDeferralObservation(
            store,
            record.slug,
            {
              code: 'unproven-gate-state',
              detail:
                'Frozen destination node generation is unavailable or disagrees with its branch. Native merge is withheld; human action required.',
            },
            pr.number,
            commandSeq,
            this.deps.ids('obs'),
          )
        }
      } finally {
        if (priorOp !== undefined) enterJanitorOperation(priorOp)
      }
    }
    const native = state.landing?.native
    const failure = state.landing?.applicationFailure
    const failureRetry =
      failure &&
      failure.decisionSeq === state.landing?.decision?.seq &&
      failure.commandSeq === state.landing?.command?.seq &&
      sameLandingCandidate(failure.candidate, state.landing?.decision?.candidate)
        ? failure
        : undefined
    const retry =
      failureRetry ??
      (native?.retry &&
      native.decisionSeq === state.landing?.decision?.seq &&
      native.commandSeq === state.landing?.command?.seq &&
      sameLandingCandidate(native.candidate, state.landing?.decision?.candidate)
        ? native.retry
        : undefined)
    const acknowledged = nativeLandingApplied(state.landing) && !state.landing?.nativeEnablePending
    // SPEC §15.7: an armed, acknowledged request gets the forge's identity
    // readback on every eligible poll. No consent read or event while it matches.
    const maintain =
      acknowledged &&
      prState.state === 'open' &&
      prState.nativeAutoMerge === true &&
      !nativeCancelled &&
      isReady
    // A landing that cannot be armed natively lands by polling; a quiet
    // polling tick needs no consent read, because the forge answers from the
    // poll's PR read and consent is rechecked before any merge. A landing
    // settled as awaiting a human merge makes no landing call at all; the PR
    // read above still records the human's merge.
    const fallback = currentLandingFallback(state.landing)
    const polling =
      fallback?.mode === 'polling' &&
      prState.state === 'open' &&
      prState.nativeAutoMerge !== true &&
      isReady
    if (
      !integration &&
      !nodeTarget &&
      prState.state === 'open' &&
      landingAuthorized(state.landing) &&
      fallback?.mode !== 'human-merge' &&
      (prState.nativeAutoMerge === false || !acknowledged || maintain) &&
      (!retry || Date.parse(retry.after) <= this.deps.clock().getTime()) &&
      commandSeq !== undefined &&
      (maintain || polling || (await canApply()))
    ) {
      const decision = state.landing!.decision!
      // The provider checks eligibility immediately before mutating. Inspection
      // deferrals therefore leave no uncertainty facts on quiet polls.
      let enableSeq = state.landing?.nativeEnablePending
      const settleFailedEnable = async () => {
        if (enableSeq === undefined) return
        const cancelled = await forge.setAutoMerge(workspacePath, pr.number, false)
        if (cancelled.kind !== 'applied')
          throw new Error('Native merge cancellation unconfirmed; retrying')
        const attempt = (retry?.attempt ?? 0) + 1
        await store.append(record.slug, {
          actor: DISPATCHER,
          type: 'landing.native-applied',
          payload: {
            enabled: false,
            enableSeq,
            candidate: decision.candidate,
            decisionSeq: decision.seq,
            ...(state.landing?.command ? { commandSeq: state.landing.command.seq } : {}),
            retry: {
              attempt,
              after: new Date(
                this.deps.clock().getTime() +
                  Math.min(300_000, 30_000 * 2 ** Math.min(attempt - 1, 4)),
              ).toISOString(),
            },
          },
        })
      }
      // An enabled request counts as applied only after the forge confirms
      // its method and identity message; a mismatch is repaired under consent.
      const result = await forge
        .setAutoMerge(workspacePath, pr.number, true, {
          buildSlug: record.slug,
          baseBranch: state.baseBranch ?? this.deps.config.baseBranch,
          ...issueLinksForForge(state, forge),
          ...(polling ? { polling: true } : {}),
          canApply: async () => {
            if (!(await canApply())) return false
            if (enableSeq === undefined)
              enableSeq = (
                await store.append(record.slug, {
                  actor: DISPATCHER,
                  type: 'landing.native-enable-started',
                  payload: {},
                })
              ).seq
            return true
          },
        })
        .catch(async (error: unknown) => {
          if (isForgeFailure(error)) {
            const attempt = (retry?.attempt ?? 0) + 1
            await store.append(record.slug, {
              actor: DISPATCHER,
              type: 'landing.application-failed',
              payload: {
                candidate: decision.candidate,
                decisionSeq: decision.seq,
                ...(state.landing?.command ? { commandSeq: state.landing.command.seq } : {}),
                message: error.message,
                attempt,
                after: new Date(
                  Math.max(
                    this.deps.clock().getTime() +
                      Math.min(300_000, 30_000 * 2 ** Math.min(attempt - 1, 4)),
                    error.details.kind === 'rate-limited' ? Date.parse(error.details.resetAt) : 0,
                  ),
                ).toISOString(),
              },
            })
            // An uncertain enable stays pending. Never spend another request during a limit.
            throw error
          }
          await settleFailedEnable()
          throw error
        })
      const fallbackFact = {
        candidate: decision.candidate,
        decisionSeq: decision.seq,
        ...(state.landing?.command ? { commandSeq: state.landing.command.seq } : {}),
      }
      const requireHumanMerge = (
        cause: EventPayload<'landing.human-merge-required'>['cause'],
        detail: string,
      ) =>
        store.append(record.slug, {
          actor: DISPATCHER,
          type: 'landing.human-merge-required',
          payload: { ...fallbackFact, cause, detail },
        })
      if (result.kind === 'human-merge') {
        // Settled once: later ticks make no landing call for this candidate.
        await requireHumanMerge(result.cause, result.detail)
      } else if (result.kind === 'polling') {
        // The forge never called the consent guard, so nothing was mutated.
        if (fallback?.mode !== 'polling')
          await store.append(record.slug, {
            actor: DISPATCHER,
            type: 'landing.polling-selected',
            payload: { ...fallbackFact, detail: result.detail },
          })
        if (
          result.clear &&
          prState.mergeable === true &&
          result.headSha === decision.candidate.head &&
          (await canApply())
        ) {
          try {
            // Re-reads the PR clear at the candidate head and rechecks
            // consent immediately before the merge request.
            await forge.squashMerge(workspacePath, pr.number, decision.candidate.head, {
              buildSlug: record.slug,
              baseBranch: state.baseBranch ?? this.deps.config.baseBranch,
              ...issueLinksForForge(state, forge),
              requireClearState: true,
              canApply,
            })
          } catch (error) {
            // Only the forge refusing a merge it reported clear settles;
            // pre-merge checks throw ordinary errors and poll again.
            if (!isForgeRejection(error)) throw error
            await requireHumanMerge(
              isForgeMergeQueueRejection(error) ? 'merge-queue-activity' : 'merge-refused',
              error.forgeMessage,
            )
          }
        }
      } else if (maintain && enableSeq === undefined) {
        // Quiet maintenance: no consent check passed, so nothing was mutated.
        // A vanished request is reconciled by the next poll's PR read.
        if (result.kind === 'deferred' && result.reason)
          await recordAutoMergeDeferralObservation(
            store,
            record.slug,
            result.reason,
            pr.number,
            commandSeq,
            this.deps.ids('obs'),
          )
      } else {
        // Only an attempt that reached the mutation guard needs cancellation.
        // Persist retry timing with its receipt so restart cannot reset backoff.
        if (result.kind !== 'applied') await settleFailedEnable()
        if (result.kind === 'applied') {
          const latest = (await store.buildFacts(record.slug)).state
          if (await canApply()) {
            if (
              latest.landing?.nativeEnablePending ||
              latest.landing?.native?.enabled !== true ||
              latest.landing.native.decisionSeq !== decision.seq ||
              latest.landing.native.commandSeq !== latest.landing.command?.seq
            )
              await store.append(record.slug, {
                actor: DISPATCHER,
                type: 'landing.native-applied',
                payload: {
                  enabled: true,
                  ...(enableSeq !== undefined ? { enableSeq } : {}),
                  candidate: decision.candidate,
                  decisionSeq: decision.seq,
                  ...(latest.landing?.command ? { commandSeq: latest.landing.command.seq } : {}),
                },
              })
          } else {
            // Enable may have won after cancellation. Repair immediately, and
            // again on the next poll if this process dies at this boundary.
            const cancelled = await forge.setAutoMerge(workspacePath, pr.number, false)
            if (cancelled.kind === 'applied')
              await store.append(record.slug, {
                actor: DISPATCHER,
                type: 'landing.native-applied',
                payload: {
                  enabled: false,
                  ...(enableSeq !== undefined ? { enableSeq } : {}),
                },
              })
          }
        } else if (result.kind === 'deferred' && result.reason) {
          await recordAutoMergeDeferralObservation(
            store,
            record.slug,
            result.reason,
            pr.number,
            commandSeq,
            this.deps.ids('obs'),
          )
        } else if (result.kind === 'ungated' && prState.mergeable === true && (await canApply())) {
          await forge.squashMerge(workspacePath, pr.number, result.headSha, {
            buildSlug: record.slug,
            baseBranch: state.baseBranch ?? this.deps.config.baseBranch,
            ...issueLinksForForge(state, forge),
          })
        }
      }
    }

    if (
      integration &&
      integrationPublicationDue &&
      !nodeTarget &&
      record.branch &&
      !executionLeaseLive &&
      (state.integration?.intent || (commandSeq !== undefined && (await canApply())))
    ) {
      const cycle = state.integration?.cycle
      const intent = state.integration?.intent
      if (cycle && commandSeq !== undefined)
        await this.withKernelRepository((path) =>
          landIntegrationRoot({
            store,
            forge: this.kernelForge(),
            exec: forge.kernelExec ?? this.deps.exec,
            workspacePath: path,
            slug: record.slug,
            branch: record.branch!,
            destination: state.baseBranch!,
            pr: pr.number,
            holder: this.deps.ids('node-writer'),
            id: this.deps.ids('integration-landing'),
            ...(intent?.commandSeq !== undefined ? { commandSeq: intent.commandSeq } : {}),
            decisionSeq: intent?.decisionSeq ?? state.landing?.decision?.seq,
            head: intent?.head ?? cycle.head,
            parent: intent?.parent ?? cycle.parent,
            cycle: intent?.cycle ?? cycle.id,
            eligible: canApply,
          }),
        )
      state = (await store.buildFacts(record.slug)).state
      source.observed?.(prState)
      if (state.prState === 'merged' && state.mergedSha)
        prState = { state: 'merged', sha: state.mergedSha }
    }
    // A merged or closed PR's settlement is the rest of the check; every
    // caller names its own next operation (#1481).
    if (prState.state !== 'open') enterJanitorOperation('merge settlement')
    let landed = integration && state.integration?.landing !== undefined
    if (integration && prState.state === 'merged' && !state.integration?.landing) {
      const head = prState.headSha
      landed = true
      await store.append(record.slug, {
        actor: DISPATCHER,
        type: 'integration.landed',
        payload: {
          head: head ?? 'unknown',
          landed: prState.sha,
          provenance: 'human',
          fenced: false,
          verified: !!head && integrationHeadVerified(state, head),
        },
      })
    }

    // A landing ends the node's verification: withdraw the runner's lease so
    // its next heartbeat stops the work. One write, no reads; it repeats only
    // while that runner still holds a live lease.
    if (landed && executionLeaseLive && record.lease !== undefined)
      await store.releaseLease(record.slug, record.lease.holder)
    // A withdrawn lease is not an ended execution: settle only once the
    // landed node's runner has recorded its end.
    const executionLive = executionLeaseLive || (landed && source.executionOpen)
    if (
      integration &&
      (prState.state === 'merged' || prState.state === 'closed') &&
      record.branch &&
      !executionLive
    ) {
      if (
        !(await this.withKernelRepository((kernelPath) =>
          settleClosedNode({
            store,
            forge: this.kernelForge(),
            exec: forge.kernelExec ?? this.deps.exec,
            workspacePath: kernelPath,
            slug: record.slug,
            branch: record.branch!,
            holder: this.deps.ids('node-writer'),
          }),
        ))
      )
        return
    }
    switch (prState.state) {
      case 'merged': {
        if (executionLive) return
        const events = await source.history()
        if (!landingAuthorized(state.landing) && !state.landing?.forgeMerge) {
          // Use our durable native-effect evidence, never provider origin.
          // Absence of a confirmed disabled receipt is indeterminate too.
          const classification =
            state.landing?.native?.enabled === false && !state.landing.nativeEnablePending
              ? ('human' as const)
              : ('possible-stale-enable' as const)
          const overrodeHold = state.landing?.command?.kind === 'hold'
          await store.append(record.slug, {
            actor: KERNEL,
            type: 'landing.forge-merged',
            payload: { classification, overrodeHold },
          })
          if (classification === 'possible-stale-enable')
            await store.append(record.slug, {
              actor: KERNEL,
              type: 'observation.recorded',
              payload: {
                id: this.deps.ids('obs'),
                kind: 'followup',
                summary:
                  'Merge contrary to policy: native auto-merge was armed or indeterminate when the forge merged without merge authorization. Operator attention required; the target has not been rewritten.',
                refs: ['landing-contrary-to-policy'],
              },
            })
        }
        // Emit the fact once (a crash between steps re-runs this block; the
        // reduced prState dedupes the event, the log dedupes the release).
        if (state.prState !== 'merged') {
          await store.append(record.slug, {
            actor: DISPATCHER,
            type: 'pr.merged',
            payload: await this.mergeEvidence(record, workspacePath, prState.sha, state.kind),
          } satisfies EventWrite<'pr.merged'>)
          this.noteForgeChange({ kind: 'merge', pr: pr.number })
        }
        // Before the child can become terminal, so a complete node already
        // folds every landed child's links; the node log dedupes a retry.
        await this.recordNodeIssueLinks(record.slug)
        // A merged attempt settles `accepted` with the measurement of the
        // head that landed, before the build can become terminal.
        if (nodeTarget) await this.settleMergedAttempt(record, state, prState.sha)
        if (record.ticket) {
          await tickets.transition(await this.currentTicketId(record), this.doneState)
          this.ticketsMoved()
          await tickets.comment(
            await this.currentTicketId(record),
            `build ${record.slug} merged: ${pr.url}`,
          )
        }
        // Complete before any workspace work: the merged commit is on the
        // target, so a stopped or unreachable workspace never holds the
        // build open (§15.7). Its release follows and, when it cannot
        // finish, stays pending on the completed build (`releasePending`).
        await store.append(record.slug, {
          actor: DISPATCHER,
          type: 'build.completed',
          payload: { outcome: 'merged' },
        } satisfies EventWrite<'build.completed'>)
        await this.reclaimPrAttachments(record.slug, events)
        report.merged += 1
        await this.releaseMergedWorkspace(record, prState, workspacePath)
        return
      }
      case 'closed': {
        if (executionLive) return
        const events = await source.history()
        // Closed without merge is a human decision — back to Triage (§15.7).
        if (state.prState !== 'closed') {
          await store.append(record.slug, {
            actor: DISPATCHER,
            type: 'pr.closed',
            payload: {},
          } satisfies EventWrite<'pr.closed'>)
          this.noteForgeChange({ kind: 'pr-check', check: 'closed', pr: pr.number })
        }
        await this.releaseWorkspace(record.slug, events)
        // A closed attempt goes to the rejected role through its node's
        // sweep, never back to triage. One a human closed settles `aborted`.
        const attempt = nodeTarget
          ? await this.terminalAttempt(record, state)
          : { node: '', status: 'none' as const }
        if (attempt.status === 'in-flight')
          await settleAttempt(
            store,
            attempt.node,
            {
              proposal: attempt.attempt!.proposal,
              ticket: attempt.attempt!.ticket,
              build: record.slug,
            },
            'aborted',
            { note: `PR ${pr.url} closed without merging` },
          )
        if (attempt.status === 'none')
          await this.returnBuildTicket(
            record,
            events,
            'pr-closed',
            'triage',
            (state) =>
              `build ${record.slug} PR closed without merging (${pr.url}) — returned to ${state}`,
          )
        await store.append(record.slug, {
          actor: DISPATCHER,
          type: 'build.completed',
          payload: { outcome: 'closed-unmerged' },
        } satisfies EventWrite<'build.completed'>)
        if (record.ticket && attempt.status === 'none') await this.settleBuildHandback(record.slug)
        await this.reclaimPrAttachments(record.slug, events)
        report.closed += 1
        return
      }
      case 'open':
        // Unknown mergeability and transient auto-merge classifications are
        // retried on a later poll; never guess.
        return
    }
  }

  /** Reclaim review-window release copies after terminal completion. Cleanup
   * is deliberately post-terminal and best-effort: a provider, timeout, or
   * store failure cannot roll back build.completed/ticket/workspace work.
   * Pending handles remain derivable and are retried on every later tick. */
  private async reclaimPrAttachments(slug: string, events: CurrentBuildFacts): Promise<void> {
    for (const hosted of events.pendingAttachments) {
      const priorAttempts = events.reclaimCounts[String(hosted.seq)] ?? 0
      try {
        const capability = this.deps.forge.prAttachments
        if (capability === undefined) {
          throw new Error(
            `forge ${this.deps.forge.name} does not support PR attachment reclamation`,
          )
        }
        await capability.reclaim({
          // Physical checkout for cwd-style reclaimers (local git), not the
          // store identity; API-based reclaimers ignore it.
          workspacePath: this.deps.checkout ?? this.deps.repo,
          asset: hosted.payload.asset,
        })
        await this.store.append(slug, {
          actor: DISPATCHER,
          type: 'pr-attachment.reclaimed',
          payload: { hostedSeq: hosted.seq },
        })
      } catch (error) {
        rethrowAuthorityLapse(error)
        if (error instanceof ForgeCooldown) throw error
        try {
          await this.store.append(slug, {
            actor: DISPATCHER,
            type: 'pr-attachment.reclaim-failed',
            payload: {
              hostedSeq: hosted.seq,
              attempt: priorAttempts + 1,
              error:
                (error instanceof Error || isForgeFailure(error)
                  ? error.message
                  : String(error)
                ).trim() || 'PR attachment reclamation failed without an error message',
            },
          })
        } catch {
          // The hosted fact remains pending; a later tick retries both the
          // idempotent delete and its durable acknowledgement.
        }
      }
    }
  }

  /** `signal` is a continuation's teardown token: a provider call that
   * rejects after teardown records no cleanup fact, so the abandoned marker
   * stays adoptable in the same generation. */
  private async provisionWorkspace(
    slug: string,
    input: Parameters<WorkspaceProvider['provision']>[0],
    signal?: AbortSignal,
  ) {
    const facts = (await readBuildFacts(this.store, slug)).value
    const { restoration, superseded } = supersedeRestorationHeads(
      facts.workspacePreservation?.payload.heads,
      facts.replacedHeads,
    )
    const local = this.deps.forge.name === 'local-git'
    // A leaf's first provision never adopts a pre-existing branch (#1261).
    // A node is exempt: the kernel opens its branch before any provision and
    // children merge into it, so that branch is the node's own work.
    // `owner` is unique to this build (an earlier same-slug build in another
    // store has another creation time) and stable across its retries.
    const fresh =
      facts.state.kind !== 'node' &&
      facts.workspaceGenerations === 0 &&
      input.revision === undefined &&
      input.generation === undefined &&
      input.baseBranch !== input.branch &&
      facts.created !== undefined
        ? {
            owner: createHash('sha256')
              .update(`${slug}\0${facts.created.ts}`)
              .digest('hex')
              .slice(0, 32),
          }
        : undefined
    try {
      const handle = await this.deps.workspaces.provision({
        ...input,
        ...(fresh !== undefined ? { fresh } : {}),
        restoration,
        ...(facts.replacedHeads.length ? { restorationReplaced: facts.replacedHeads } : {}),
        // Store reads happen only while provisioning a build whose receipt
        // keeps some head in the BuildStore.
        ...(restoration?.some((head) => head.storeBase !== undefined)
          ? {
              restoreStored: ({ exec, workspacePath, sha }) =>
                restoreRetainedHead(
                  {
                    store: this.store,
                    slug,
                    exec,
                    workspacePath,
                    local,
                    branch: input.branch,
                    targetBranch: facts.state.baseBranch ?? input.baseBranch,
                    exclude: sha,
                    archive: async () => {
                      throw new Error('restore only')
                    },
                  },
                  sha,
                ),
            }
          : {}),
        // Same predicate preservation archives under: only local-git keeps
        // archive refs in the local repository.
        ...(restoration?.length
          ? {
              restorationArchives: local ? 'local' : 'remote',
            }
          : {}),
      })
      const skipped = [
        ...superseded.map((sha) => ({ sha, reason: 'superseded' as const })),
        ...(handle.restorationSkipped ?? []).filter((skip) => !superseded.includes(skip.sha)),
      ]
      return skipped.length ? { ...handle, restorationSkipped: skipped } : handle
    } catch (error) {
      if (error instanceof WorkspaceCleanupRequired && signal?.aborted !== true) {
        await this.store.append(slug, {
          actor: DISPATCHER,
          type: 'workspace.cleanup-required',
          payload: {
            ...error.workspace,
            base: error.workspace.base ?? facts.latestWorkspace!.payload.base,
            remote: this.deps.workspaces.publication !== undefined,
          },
        })
      }
      throw error
    }
  }

  private async confirmedWorkspacePublication(events: CurrentBuildFacts, slug: string) {
    const sha = await readBuildSelector(this.store, slug, 'publishedBranchHead')
    return sha === undefined ? undefined : { sha, cacheHeads: events.gitTips }
  }

  private recoveryCheckpoint(events: CurrentBuildFacts): string | undefined {
    return events.recoveryCheckpoint
  }

  private async recordInfrastructureFailure(
    slug: string,
    events: CurrentBuildFacts,
    input: {
      provider: string
      workspaceRef: string
      operation: 'provision' | 'start' | 'wait' | 'stop' | 'delete' | 'reconcile'
      error: unknown
      cleanupPending: boolean
    },
  ): Promise<void> {
    if (await this.holdForMissingAccounts(input.error)) return
    const execution = events.state.executions.at(-1)
    const _appended = await appendInfrastructureFailure(
      { store: this.store, ids: this.deps.ids },
      {
        slug,
        events,
        maxAttempts: this.deps.config.policy.maxInfrastructureAttempts,
        provider: input.provider,
        workspaceRef: input.workspaceRef,
        instance: execution !== undefined ? execution.instance : 'dispatcher-recovery',
        ...(execution !== undefined && execution.environmentId !== undefined
          ? { environmentId: execution.environmentId }
          : {}),
        ...(execution !== undefined && execution.sessionId !== undefined
          ? { sessionId: execution.sessionId }
          : {}),
        operation: input.operation,
        error: input.error,
        cleanupPending: input.cleanupPending,
      },
    )
    Object.assign(events, (await readBuildFacts(this.store, slug)).value)
  }

  /** The provider that owns a recorded workspace: the one named on its
   * provisioned fact. A handle from any other provider (a build that outlived
   * a `[workspace].provider` change) is never handed to the current provider,
   * whose reap or release would misread the ref. */
  private workspaceOwner(open: { provider: string }): WorkspaceProvider | null {
    if (open.provider === this.deps.workspaces.name) return this.deps.workspaces
    return this.deps.retiredWorkspaces?.find((provider) => provider.name === open.provider) ?? null
  }

  /** A workspace a provider flagged `cleanup-required` is fenced, cleaned up
   * and released before its build's next generation is provisioned (leaf
   * dispatch retry, node verification and node conflict tails alike).
   * Returns the facts to continue from, or `undefined` when this tick must
   * stop: a foreign continuation holds a live lease, or the reap failed,
   * which is already durable against the build. */
  private async replaceFlaggedWorkspace(
    record: BuildRecord,
    facts: CurrentBuildFacts,
    launched: Set<string> | undefined,
  ): Promise<CurrentBuildFacts | undefined> {
    const flagged = openWorkspace(facts)
    if (
      flagged === null ||
      !cleanupRequiredWorkspace(facts) ||
      this.workspaceOwner(flagged)?.recovery === undefined
    )
      return facts
    if (this.hasLiveExecutionLease(record)) return undefined
    if (!(await this.reapStaleWorkspace(record.slug, facts, 'replacement'))) {
      // Also keeps this tick's sweep from reaping the same build again.
      launched?.add(record.slug)
      return undefined
    }
    return (await readBuildFacts(this.store, record.slug)).value
  }

  /** Fence and remove a stale remote environment. A replacement is created
   * only after exact-name cleanup is durably acknowledged. */
  private async reapStaleWorkspace(
    slug: string,
    events: CurrentBuildFacts,
    reason: 'pause' | 'blocked' | 'replacement',
  ): Promise<boolean> {
    const open = openWorkspace(events)
    if (open === null) return false
    const recovery = this.workspaceOwner(open)?.recovery
    if (recovery === undefined) return false
    // Last-chance settlement boundary (AUT-328): record the pending
    // publication's fate BEFORE the destructive reap. A guard failure is
    // recorded against the build — a stale workspace with an unrecorded
    // pending request is never reaped (the next tick retries).
    let step: WorkspaceRecoveryStep = 'fence'
    try {
      await preserveWorkspaceBeforeRelease({
        store: this.store,
        slug,
        owner: this.workspaceOwner(open)!,
        forge: this.deps.forge,
        exec: this.deps.exec,
        reason,
        now: this.deps.clock(),
        onStep: (next) => {
          step = next
        },
      })
      events = (await readBuildFacts(this.store, slug)).value
      step = 'preserve'
      events = await settlePublicationFactsBeforeRelease(
        { store: this.store, settlePublication: this.settlePublication },
        slug,
        events,
        reason,
      )
    } catch (error) {
      rethrowAuthorityLapse(error)
      // Keep this generation and its pending work until forge recovery,
      // while allowing the sweep to supervise the remaining builds.
      if (error instanceof ForgeRequestDeferred) return false
      // A repository-wide forge cooldown or version deferral is not this
      // build's failure; the tick-level handlers own it.
      if (error instanceof ForgeCooldown || error instanceof MixedVersionDeferral) throw error
      // The invocation deadline cut recovery short: nothing failed, so keep
      // the workspace and charge nothing; the next invocation runs it first.
      if (isRecoveryDeferred(error)) {
        await this.noteDeferral(slug, recoveryStepOf(error) ?? step, errorText(error))
        return false
      }
      // Any other preservation or settlement failure (an unknown fence, a
      // checkout that could not be inspected) retains the workspace and its
      // pending work and is attributed to this build, never to the tick.
      // The recorded error names the recovery step that failed.
      await this.recordInfrastructureFailure(slug, events, {
        provider: open.provider,
        workspaceRef: open.ref,
        operation: 'reconcile',
        error: stepAttributed(step, error),
        cleanupPending: true,
      })
      return false
    }
    const attempt = (events.cleanupCounts[JSON.stringify(open.ref)] ?? 0) + 1
    try {
      const outcome = await recovery.reap({
        provider: open.provider,
        ref: open.ref,
        path: open.path ?? open.ref,
        ...(open.localPath !== undefined ? { localPath: open.localPath } : {}),
        branch: open.branch,
      })
      const _cleaned = await this.store.append(slug, {
        actor: DISPATCHER,
        type: 'infrastructure.cleanup-attempted',
        payload: {
          provider: open.provider,
          workspaceRef: open.ref,
          operation: 'reconcile',
          attempt,
          outcome: outcome.outcome,
          snapshots: outcome.snapshots,
        },
      })
      Object.assign(events, (await readBuildFacts(this.store, slug)).value)
      const _released = await this.store.append(slug, {
        actor: DISPATCHER,
        type: 'workspace.released',
        payload: { ref: open.ref, reason },
      })
      Object.assign(events, (await readBuildFacts(this.store, slug)).value)
      return true
    } catch (error) {
      rethrowAuthorityLapse(error)
      // A cleanup the invocation deadline cut short is retried next time; it
      // is neither a cleanup attempt nor a failure.
      if (isRecoveryDeferred(error)) {
        await this.noteDeferral(slug, recoveryStepOf(error) ?? 'cleanup', errorText(error))
        return false
      }
      const failure = stepAttributed('cleanup', error)
      const message =
        failure instanceof Error || isForgeFailure(failure) ? failure.message : String(failure)
      const _failed = await this.store.append(slug, {
        actor: DISPATCHER,
        type: 'infrastructure.cleanup-attempted',
        payload: {
          provider: open.provider,
          workspaceRef: open.ref,
          operation: 'reconcile',
          attempt,
          outcome: 'unknown',
          error: message || 'cleanup failed without an error message',
        },
      })
      Object.assign(events, (await readBuildFacts(this.store, slug)).value)
      await this.recordInfrastructureFailure(slug, events, {
        provider: open.provider,
        workspaceRef: open.ref,
        operation: 'reconcile',
        error: failure,
        cleanupPending: true,
      })
      return false
    }
  }

  /** Release the build's workspace if the log shows one still provisioned;
   * append `workspace.released`. Log-deduped, so re-runs are no-ops. */
  private async releaseWorkspace(
    slug: string,
    events: CurrentBuildFacts,
    reason: 'completion' | 'abort' | 'pause' | 'blocked' | 'replacement' | 'discard' = 'completion',
  ): Promise<AbEvent | undefined> {
    const open = openWorkspace(events)
    if (!open) return undefined
    const owner = this.workspaceOwner(open)
    // No live provider can act on this ref; leave the fact open rather than
    // claim a release that never happened.
    if (owner === null) return undefined
    // Last-chance settlement boundary (AUT-328): settle or durably record the
    // pending publication BEFORE any provider cleanup call, while the
    // workspace still exists. The guard's append failure propagates — the
    // release never proceeds past an unrecorded pending request.
    if (reason === 'abort') {
      // Abort discards the build's work: preservation is best effort and the
      // pending publication is recorded lost without settling it, so a broken
      // workspace, guest or forge never holds the teardown hostage.
      await this.preserveBeforeAbortRelease(slug, owner)
      events = await recordPublicationLossBeforeRelease(
        { store: this.store },
        slug,
        (await readBuildFacts(this.store, slug)).value,
        reason,
      )
    } else {
      await preserveWorkspaceBeforeRelease({
        store: this.store,
        slug,
        owner,
        forge: this.deps.forge,
        exec: this.deps.exec,
        reason,
        now: this.deps.clock(),
      })
      events = (await readBuildFacts(this.store, slug)).value
      events = await settlePublicationFactsBeforeRelease(
        { store: this.store, settlePublication: this.settlePublication },
        slug,
        events,
        reason,
      )
    }
    return this.cleanupAndRelease(slug, open, owner, events, reason, { recordFailure: true })
  }

  /** The provider cleanup every release ends with: reap (recording the
   * attempt) or release, then `workspace.released`. A deadline deferral
   * records nothing and propagates. Any other reap failure records the
   * unknown cleanup attempt, and with `recordFailure` also charges the
   * build's infrastructure-failure budget, then propagates. */
  private async cleanupAndRelease(
    slug: string,
    open: OpenBuildWorkspace,
    owner: WorkspaceProvider,
    events: CurrentBuildFacts,
    reason: 'completion' | 'abort' | 'pause' | 'blocked' | 'replacement' | 'discard',
    options: { recordFailure: boolean },
  ): Promise<AbEvent> {
    const handle = {
      provider: open.provider,
      ref: open.ref,
      path: open.path ?? open.ref,
      branch: open.branch,
    }
    const recovery = owner.recovery
    if (recovery !== undefined) {
      const attempt = (events.cleanupCounts[JSON.stringify(open.ref)] ?? 0) + 1
      try {
        const outcome = await recovery.reap(handle)
        const _cleaned = await this.store.append(slug, {
          actor: DISPATCHER,
          type: 'infrastructure.cleanup-attempted',
          payload: {
            provider: open.provider,
            workspaceRef: open.ref,
            operation: 'delete',
            attempt,
            outcome: outcome.outcome,
            snapshots: outcome.snapshots,
          },
        })
        Object.assign(events, (await readBuildFacts(this.store, slug)).value)
      } catch (error) {
        rethrowAuthorityLapse(error)
        // Deferred to the next invocation: record nothing, keep the workspace.
        if (isRecoveryDeferred(error)) throw error
        const failure = stepAttributed('cleanup', error)
        const message =
          failure instanceof Error || isForgeFailure(failure) ? failure.message : String(failure)
        const _failed = await this.store.append(slug, {
          actor: DISPATCHER,
          type: 'infrastructure.cleanup-attempted',
          payload: {
            provider: open.provider,
            workspaceRef: open.ref,
            operation: 'delete',
            attempt,
            outcome: 'unknown',
            error: message || 'cleanup failed without an error message',
          },
        })
        Object.assign(events, (await readBuildFacts(this.store, slug)).value)
        if (options.recordFailure)
          await this.recordInfrastructureFailure(slug, events, {
            provider: open.provider,
            workspaceRef: open.ref,
            operation: 'delete',
            error: failure,
            cleanupPending: true,
          })
        throw error
      }
    } else {
      await owner.release(handle)
    }
    return this.store.append(slug, {
      actor: DISPATCHER,
      type: 'workspace.released',
      payload: { ref: open.ref, reason },
    } satisfies EventWrite<'workspace.released'>)
  }

  /** Release a merged build's workspace (SPEC §15.7). The merged commit is on
   * the target, so nothing is fenced, preserved or resumed. A pending
   * publication the merged PR already contains is recorded lost without
   * settlement; one it does not contain is settled as every release does.
   * Runs after `build.completed`: a deferral or failure here leaves the build
   * completed with `releasePending` in its digest, and the janitor retries it
   * under janitor-failure backoff. Log-deduped, so re-runs are no-ops. */
  private async releaseMergedWorkspace(
    record: BuildRecord,
    merged: { sha?: string; headSha?: string },
    path: string,
  ): Promise<void> {
    const slug = record.slug
    let facts = (await readBuildFacts(this.store, slug)).value
    const open = openWorkspace(facts)
    if (open === null) return
    const owner = this.workspaceOwner(open)
    if (owner === null)
      throw new Error(
        `merged workspace ${open.ref} has no configured provider "${open.provider}"; cleanup stays pending`,
      )
    // A live runner still owns the workspace; the next visit releases it.
    if (this.hasLiveExecutionLease(record)) return
    const request = facts.publication.latestUncompletedRequest()
    if (request !== undefined && !facts.publication.lostRecorded(request)) {
      let headSha = merged.headSha
      const pr = facts.state.pr
      if (headSha === undefined && pr !== undefined) {
        const observed = await this.deps.forge.getPrState(path, pr.number)
        if (observed.state === 'merged') headSha = observed.headSha
      }
      const forge = this.deps.forge
      const covered = await mergedHeadCovers(
        request.payload.sha,
        [headSha, merged.sha],
        forge.isCommitAncestor
          ? (ancestor, descendant) => forge.isCommitAncestor!(ancestor, descendant)
          : undefined,
      )
      facts = covered
        ? await recordPublicationLossBeforeRelease(
            { store: this.store },
            slug,
            facts,
            `completion: merged PR already contains ${request.payload.sha}`,
            request,
          )
        : await settlePublicationFactsBeforeRelease(
            { store: this.store, settlePublication: this.settlePublication },
            slug,
            facts,
            'completion',
          )
    }
    await this.cleanupAndRelease(slug, open, owner, facts, 'completion', { recordFailure: false })
  }

  /**
   * One best-effort preservation attempt ahead of an abort release. Only three
   * refusals stop the release: lost repository authority, a mixed-version
   * deferral, and a live execution lease. Every other failure records
   * `workspace.commits-lost` and returns so teardown continues.
   *
   * This is the one place a forge deferral (`ForgeRequestDeferred`, including
   * `ForgeCooldown`) does not propagate. The guarded forge has already refused
   * the archive and recorded the degradation, so no further forge call is made;
   * the archive is best effort under abort, and the release that follows is a
   * provider call, not a forge call. Do not route this catch through `fail()`
   * or a shared transient classifier: deferrals would gate teardown again.
   */
  private async preserveBeforeAbortRelease(slug: string, owner: WorkspaceProvider): Promise<void> {
    try {
      await preserveWorkspaceBeforeRelease({
        store: this.store,
        slug,
        owner,
        forge: this.deps.forge,
        exec: this.deps.exec,
        reason: 'abort',
        now: this.deps.clock(),
      })
    } catch (error) {
      rethrowAuthorityLapse(error)
      if (error instanceof MixedVersionDeferral || error instanceof WorkspaceLeaseLive) throw error
      await recordAbortPreservationFailure({ store: this.store, slug, error })
    }
  }

  /** Only the authoritative forge may resolve a destination tip. */
  private async baseSha(baseBranch: string): Promise<string> {
    const read = this.deps.forge.remoteBranchSha
    if (!read) throw new Error('forge remoteBranchSha capability unavailable')
    const sha = await read.call(this.deps.forge, baseBranch)
    assertTargetOid(sha)
    return sha
  }

  private dispatchBudget(slug: string): Promise<boolean> {
    return ensureDispatchBudget(
      this.store,
      this.deps.ids,
      slug,
      this.deps.config.policy.maxDispatchAttempts,
      this.deps.workspaces.recovery !== undefined,
    )
  }

  // ── b. Interrupted dispatch recovery ───────────────────────────────────────

  /** The claim-time `build.created` payload. Assets and issue links are
   * omitted when the ticket had none, so such a build's log is exactly what it
   * was before. */
  /** Ready tickets whose labels select two or more profiles (SPEC §9). They
   * are never claimed; each gets a ticket diagnostic until relabelled. Pure
   * over the listing the scan already holds. */
  private profileConflicts(tickets: readonly Ticket[]): {
    tickets: Set<Ticket>
    diagnostics: string[]
  } {
    const conflicting = new Set<Ticket>()
    const diagnostics: string[] = []
    for (const ticket of tickets) {
      const selection = selectProfile(this.deps.config.profiles, ticket.labels)
      if (selection.kind !== 'conflict') continue
      conflicting.add(ticket)
      diagnostics.push(profileConflictDiagnostic(ticket.ref.id, selection.matches))
    }
    return { tickets: conflicting, diagnostics }
  }

  /** The profile a ticket's labels select at claim, if exactly one. */
  private selectedProfile(ticket: Ticket): { profile: string } | Record<string, never> {
    const selection = selectProfile(this.deps.config.profiles, ticket.labels)
    return selection.kind === 'selected' ? { profile: selection.name } : {}
  }

  private buildCreatedPayload(
    ticket: TicketRef,
    repo: string,
    seed:
      | {
          profile?: string
          autoMergeUser?: string
          autoMergeDefaultSeq?: number
          assets?: PinnedAsset[]
          issueLinks?: IssueLink[]
          kind?: 'work' | 'node'
          target?: EventPayload<'build.created'>['target']
          baseBranch?: string
          priority?: 'urgent'
          level?: 'high' | 'low'
        }
      | undefined,
  ): EventPayload<'build.created'> {
    const { config } = this.deps
    return {
      ticket,
      repo,
      baseBranch: seed?.baseBranch ?? config.baseBranch,
      ...(seed?.kind !== undefined ? { kind: seed.kind } : {}),
      ...(seed?.target !== undefined ? { target: seed.target } : {}),
      ...(seed?.autoMergeUser !== undefined ? { autoMergeRequestedBy: seed.autoMergeUser } : {}),
      ...(seed?.autoMergeDefaultSeq !== undefined
        ? { autoMergeDefaultSeq: seed.autoMergeDefaultSeq }
        : {}),
      ...(config.pr !== undefined ? { pr: config.pr } : {}),
      ...(seed?.assets !== undefined && seed.assets.length > 0 ? { assets: seed.assets } : {}),
      ...(seed?.issueLinks !== undefined && seed.issueLinks.length > 0
        ? {
            issueLinks: seed.issueLinks.map(({ issue, intent }) => ({
              issue,
              intent,
            })),
          }
        : {}),
      ...(seed?.profile !== undefined ? { profile: seed.profile } : {}),
      ...(seed?.priority !== undefined ? { priority: seed.priority } : {}),
      ...(seed?.level !== undefined ? { level: seed.level } : {}),
    }
  }

  /** The level a claim freezes on `build.created`: a non-manual start
   * request's own level, otherwise the ticket's claim tier (`tierOf`). */
  private claimedLevel(
    ticket: Ticket,
    tier: StartTier,
    tierOf: (ticket: Ticket) => BuildPriority,
  ): BuildPriority {
    return tier === 'manual' ? tierOf(ticket) : tier
  }

  /** Every boundary before runner attachment is derived from durable facts.
   * Missing facts are the todo list; successful provider calls are followed
   * immediately by their facts, so an ordinary later tick can continue. */
  // ── b. Interrupted dispatch recovery ─────────────────────────────────────────

  /** Every boundary before runner attachment is derived from durable facts.
   * Missing facts are the todo list; successful provider calls are followed
   * immediately by their facts, so an ordinary later tick can continue.
   *
   * Remote (recovery-capable) providers never provision inline: the workspace
   * stage kicks a tracked background continuation and returns `deferred`, so a
   * tick never blocks on guest bootstrap. The continuation provisions, then
   * completes the remaining boundaries and the launch. Local providers keep
   * the original inline provisioning byte-for-byte. */
  private async attemptDispatchCompletion(
    record: BuildRecord,
    launched: Set<string>,
    report: TickReport,
    seed?: {
      ticket: Ticket
      body: string
      authoredSession?: string
      autoMergeUser?: string
      autoMergeDefaultSeq?: number
      assets?: PinnedAsset[]
      priority?: 'urgent'
      level?: 'high' | 'low'
    },
  ): Promise<DispatchOutcome> {
    if (!this.accountsAvailable()) return 'parked'
    const store = this.store
    const { config } = this.deps
    if (await deferMixedVersion(this.store, record.slug)) return 'parked'
    if (!(await this.dispatchBudget(record.slug))) return 'parked'
    let stage: EventPayload<'dispatch.failed'>['stage'] = 'create'
    try {
      let events = (await readBuildFacts(store, record.slug)).value
      if (events.created === undefined) {
        if (events.state.lastSeq !== 0 || record.ticket === undefined) {
          throw new Error(
            'build record lacks the immutable ticket facts needed to reconstruct build.created',
          )
        }
        // Legacy path: a record an older dispatcher left with an empty stream.
        // New claims write `build.created` atomically with the record, so this
        // can only sample the ticket's current assets (SPEC §6.3).
        const assets =
          seed?.assets ??
          (await preparePinnedAssets(
            this.deps.tickets,
            store,
            record.repo,
            await this.currentTicketId(record),
          ).catch((error) => {
            // Preserve legacy recovery only without native assets. Native preparation
            // must never publish an empty pin after losing the source bytes.
            if (this.deps.tickets.assets || this.deps.tickets.name === 'hosted') throw error
            return []
          }))
        await store.appendIfCurrent(record.slug, 0, {
          actor: DISPATCHER,
          type: 'build.created',
          payload: this.buildCreatedPayload(record.ticket, record.repo, {
            ...seed,
            assets,
            ...(seed?.ticket.issueLinks !== undefined
              ? { issueLinks: seed.ticket.issueLinks }
              : {}),
            ...(seed !== undefined ? this.selectedProfile(seed.ticket) : {}),
          }),
        })
        events = (await readBuildFacts(store, record.slug)).value
        if (events.created === undefined) {
          throw new Error('build.created reconstruction lost its conditional append race')
        }
      }

      const created = events.created
      if (created.payload.kind === 'node')
        return this.completeDispatchBoundaries(record, seed, report, launched)

      stage = 'workspace'
      // A retry never launches into a flagged environment: release it, then
      // provision the next generation below. A live lease means a foreign
      // continuation still owns the build; a failed reap is already durable
      // against it.
      const replaced = await this.replaceFlaggedWorkspace(record, events, launched)
      if (replaced === undefined) return 'parked'
      events = replaced
      if (openWorkspace(events) === null) {
        if (this.deps.workspaces.recovery !== undefined) {
          // Recovery-capable provider: durable marker + tracked background
          // continuation. The tick makes durable progress and returns; the
          // continuation provisions, then completes the remaining boundaries
          // and the launch.
          const kicked = await this.ensureProvisionContinuation(record, events, 'dispatch', seed)
          if (kicked === 'kicked') report.provisioning += 1
          else if (kicked === 'budget-wait') report.provisioningDeferred += 1
          launched.add(record.slug)
          return 'deferred'
        }
        const priorGenerations = events.workspaceGenerations
        const handle = await this.provisionWorkspace(record.slug, {
          // Local providers provision FROM the physical checkout; remote
          // providers ignore the value (their host seams are injected).
          repo: this.deps.checkout ?? this.deps.repo,
          baseBranch: baseBranchOf(events, config),
          branch: record.branch ?? `ab/${record.slug}`,
          ...(priorGenerations > 0
            ? {
                publication: await this.confirmedWorkspacePublication(events, record.slug),
                revision: events.state.integration?.cycle?.head ?? this.recoveryCheckpoint(events),
                generation: priorGenerations,
              }
            : {}),
        })
        await store.append(record.slug, {
          actor: DISPATCHER,
          type: 'workspace.provisioned',
          payload: {
            provider: handle.provider,
            ref: handle.ref,
            path: handle.path,
            ...(handle.localPath !== undefined ? { localPath: handle.localPath } : {}),
            remote: this.deps.workspaces.publication !== undefined,
            branch: handle.branch,
            base: handle.base,
            ...(handle.restorationSkipped?.length
              ? { restorationSkipped: handle.restorationSkipped }
              : {}),
          },
        } satisfies EventWrite<'workspace.provisioned'>)
        events = (await readBuildFacts(store, record.slug)).value
      }
    } catch (error) {
      rethrowAuthorityLapse(error)
      if (await this.holdForMissingAccounts(error)) return 'parked'
      if (error instanceof MixedVersionDeferral) return 'parked'
      const events = (await readBuildFacts(store, record.slug)).value
      if (stage === 'workspace' && this.deps.workspaces.recovery !== undefined) {
        const open = openWorkspace(events)
        await this.recordInfrastructureFailure(record.slug, events, {
          provider: this.deps.workspaces.name,
          workspaceRef: open?.ref ?? record.slug,
          operation: 'provision',
          error,
          cleanupPending: true,
        })
      }
      const attempt = events.dispatchFailureCount + 1
      const message = (
        error instanceof Error || isForgeFailure(error) ? error.message : String(error)
      ).trim()
      await store.append(record.slug, {
        actor: DISPATCHER,
        type: 'dispatch.failed',
        payload: {
          stage,
          attempt,
          error: message || 'dispatch failed without an error message',
        },
      })
      report.dispatchFailed += 1
      await this.dispatchBudget(record.slug)
      return 'failed'
    }
    return this.completeDispatchBoundaries(record, seed, report, launched)
  }

  /** The post-workspace dispatch boundaries — spec, comment, launch — shared
   * by the synchronous local path and the background continuation. Stage
   * failures record their own durable `dispatch.failed` fact. */
  private async completeDispatchBoundaries(
    record: BuildRecord,
    seed?: {
      ticket: Ticket
      body: string
      authoredSession?: string
      autoMergeUser?: string
      autoMergeDefaultSeq?: number
      assets?: PinnedAsset[]
    },
    report?: TickReport,
    launched?: Set<string>,
  ): Promise<Exclude<DispatchOutcome, 'deferred'>> {
    const store = this.store

    if (await deferMixedVersion(this.store, record.slug)) return 'parked'
    if (!(await this.dispatchBudget(record.slug))) return 'parked'
    let stage: EventPayload<'dispatch.failed'>['stage'] = 'spec'
    let authored = false
    try {
      const events = (await readBuildFacts(store, record.slug)).value
      const state = events.state
      if (state.status !== 'queued' || state.discardRequest !== undefined) return 'parked'
      if (!events.specRecorded) {
        let ticket: Ticket
        if (seed?.ticket !== undefined) {
          ticket = seed.ticket
        } else {
          const ticketId = record.ticket?.id
          if (ticketId === undefined) {
            throw new Error('build record has no ticket to recover its spec from')
          }
          const recoveredTicket = await this.deps.tickets.get(ticketId)
          if (recoveredTicket === null) {
            throw new Error(`claimed ticket ${ticketId} is no longer readable`)
          }
          ticket = recoveredTicket
        }

        let body = seed?.body ?? ticket.body
        const refusals = objectiveRefusals(body, {
          kind: state.kind ?? 'work',
          rejectedState: this.rejectedState(),
        })
        if (refusals.length > 0)
          throw new Error(`claimed ticket's spec cannot open as dispatched: ${refusals.join('; ')}`)
        let conformance = specConformance(body)
        let authoredSession = seed?.authoredSession
        if (
          !conformance.conforms &&
          objectiveBlocks(body).length === 0 &&
          this.deps.authorSpec !== undefined
        ) {
          const candidate = await this.deps.authorSpec(ticket)
          if (candidate !== null && objectiveBlocks(candidate).length === 0) {
            conformance = specConformance(candidate)
            if (conformance.conforms) {
              body = candidate
              authoredSession = this.deps.ids('s')
            }
          }
        }
        if (!conformance.conforms) {
          throw new Error(
            `claimed ticket no longer conforms to the spec standard: ${conformance.missing.join('; ')}`,
          )
        }

        const spec = {
          kind: 'spec',
          content: body,
          metadata: { ticket: ticket.ref.id, source: ticket.ref.source },
        }
        if (authoredSession !== undefined) {
          const session = authoredSession
          await store.appendWithArtifacts(record.slug, [spec], (deposited) => ({
            actor: agentActor('spec', session),
            type: 'spec.authored' as const,
            payload: { artifact: artifactRefOf(deposited), session },
          }))
          authored = true
        } else {
          await store.appendWithArtifacts(record.slug, [spec], (deposited) => ({
            actor: DISPATCHER,
            type: 'spec.imported' as const,
            payload: {
              artifact: artifactRefOf(deposited),
              ticket: ticket!.ref,
            },
          }))
        }
      }

      stage = 'comment'
      if (record.ticket !== undefined && !events.commentPosted) {
        await this.deps.tickets.comment(
          await this.currentTicketId(record),
          dispatchCommentBody(record.slug),
        )
        await store.append(record.slug, {
          actor: DISPATCHER,
          type: 'dispatch.comment-posted',
          payload: {},
        })
      }

      if (state.kind === 'node') {
        stage = 'branch'
        await store.refreshBuild(record.slug)
        const current = (await store.buildFacts(record.slug)).state
        if (current.status !== 'queued' || current.pendingCommands.length > 0) return 'parked'
        await this.openNode(record, current)
        return 'completed'
      }

      stage = 'launch'
      // Discard validation and recovery selection happened before several
      // provider awaits. Re-read immediately before launch so a request made
      // during those boundaries parks cleanly for the next janitor pass.
      await store.refreshBuild(record.slug)
      const launchState = (await readBuildFacts(store, record.slug)).value.state
      if (launchState.status !== 'queued' || launchState.discardRequest !== undefined) {
        return 'parked'
      }
      if (!this.accountsAvailable()) return 'parked'
      if (launched === undefined) await this.startRunner(record.slug, report ?? emptyTickReport())
      else await this.launch(record.slug, launched, report)
      if (authored && report !== undefined) report.authored += 1
      return 'completed'
    } catch (error) {
      rethrowAuthorityLapse(error)
      if (await this.holdForMissingAccounts(error)) return 'parked'
      const events = (await readBuildFacts(store, record.slug)).value
      const attempt = events.dispatchFailureCount + 1
      const message = (
        error instanceof Error || isForgeFailure(error) ? error.message : String(error)
      ).trim()
      await store.append(record.slug, {
        actor: DISPATCHER,
        type: 'dispatch.failed',
        payload: {
          stage,
          attempt,
          error: message || 'dispatch failed without an error message',
        },
      })
      if (report !== undefined) report.dispatchFailed += 1
      await this.dispatchBudget(record.slug)
      return 'failed'
    }
  }

  // ── Continuations (#1491) ───────────────────────────────────────────────

  /** Whether `slug` has a runner launched this tick or provisioning in this
   * process. */
  private runnerStarting(slug: string, launched: ReadonlySet<string>): boolean {
    return launched.has(slug) || this.continuations.has(slug)
  }

  /** A node continuation's need (`nodeContinuationNeed`) that a launch path
   * honors now: its janitor backoff is due, and a verification or propose
   * need is only served once the node opened, as node admission does. */
  private nodeContinuation(build: CapacityBuild, now: Date): NodeSlotNeed | undefined {
    const need = nodeContinuationNeed(build, now)
    if (need === undefined || !janitorDue(build.state.janitor, now)) return undefined
    if (need.request !== 'reconcile' && !build.state.nodeOpened) return undefined
    return need
  }

  /** The builds that may be continuations and that nothing this pass has
   * visited, from named wake/due/carry discovery and owed work-index sweeps.
   * Nonterminal, with no open execution and no live lease, not launched or
   * provisioning, and not served, swept, classified or carried this pass.
   * Settlement's freshly settled builds bypass their stale digest's open
   * execution. Ordered by `updatedAt`, then slug, so the longest-waiting
   * come first and the next pass continues down the same list. */
  private async leaseDueSlugs(now: number): Promise<Set<string>> {
    if (this.tickLeaseDueAt !== undefined && now <= this.tickLeaseDueAt) return this.tickLeaseDue
    const due = await this.store.listWorkBuilds(this.deps.repo, {
      dueBy: new Date(now).toISOString(),
    })
    this.tickLeaseDue = new Set(
      due
        .filter(({ due: d }) => d?.lease !== undefined && Date.parse(d.lease) <= now)
        .map(({ slug }) => slug),
    )
    this.tickLeaseDueAt = now
    return this.tickLeaseDue
  }

  private async continuationCandidates(): Promise<{ record: BuildRecord; digest: BuildDigest }[]> {
    const now = this.deps.clock().getTime()
    const dueLeases = await this.leaseDueSlugs(now)
    const entries = (await this.discoveryEntries(false, dueLeases)).filter(
      ({ record }) =>
        !this.hasLiveExecutionLease(record) &&
        !this.runnerStarting(record.slug, this.tickLaunched) &&
        !this.tickPrioritized.has(record.slug) &&
        !this.tickSwept.has(record.slug) &&
        !this.continuationClassified.has(record.slug) &&
        !this.tickDeferrals.has(record.slug) &&
        !this.carriedOutstanding.has(record.slug),
    )
    return entries.sort(
      (a, b) =>
        Date.parse(a.record.updatedAt) - Date.parse(b.record.updatedAt) ||
        (a.record.slug < b.record.slug ? -1 : a.record.slug > b.record.slug ? 1 : 0),
    )
  }

  /** Classify every candidate not yet visited this pass, then launch the due
   * ones in priority order, while the work deadline and the running place's
   * hard stop allow. Returns true when all current candidates and queued
   * continuations were drained without hitting a stop or preemption. */
  private async serviceContinuations(
    report: TickReport,
    launched: Set<string>,
    paused: boolean,
  ): Promise<boolean> {
    if (this.passPlan === undefined) return true
    const classifiedAll = await this.classifyContinuations(await this.continuationCandidates())
    const servedAll = await this.serveContinuations(report, launched, paused)
    return classifiedAll && servedAll
  }

  private async classifyContinuations(
    candidates: { record: BuildRecord; digest: BuildDigest }[],
  ): Promise<boolean> {
    for (const { record } of candidates)
      if (!this.continuationClassified.has(record.slug))
        this.continuationUnreached.set(record.slug, record)
    for (const entry of candidates) {
      const { record } = entry
      if (this.continuationClassified.has(record.slug)) continue
      if (!this.placeGate()) return false
      const classified = await this.classifyContinuation(entry, this.tickPaused)
      this.continuationUnreached.delete(record.slug)
      if (classified === 'observable-open') continue
      this.continuationClassified.add(record.slug)
      if (classified === undefined) continue
      this.continuationQueue.set(record.slug, classified)
    }
    return true
  }

  /** One candidate's classification: its queue entry when it is a due
   * continuation (including an expired-lease running build whose open
   * execution is NOT provider-observable), `'observable-open'` when an open
   * execution must first be observed by Place 3 (`settlement`), or undefined. */
  private async classifyContinuation(
    entry: { record: BuildRecord; digest: BuildDigest },
    paused: boolean,
  ): Promise<
    | { record: BuildRecord; facts: CurrentBuildFacts; node?: NodeSlotNeed }
    | 'observable-open'
    | undefined
  > {
    const { record } = entry
    if (await this.versionDeferred(entry)) return undefined
    const facts = await this.store.buildFacts(record.slug)
    const { state } = facts
    // Provider-observable open executions must pass through Place 3
    // (`settlement`) so the liveness gate never relaunches a still-running guest.
    if (facts.open !== null) {
      const owner = this.executionOwner(facts.open.provider)
      if (facts.open.commandId !== undefined && owner?.buildExecution?.observe !== undefined)
        return 'observable-open'
    }
    if (
      mixedVersionDeferred(state) ||
      heldByRepositoryPause(state, paused) ||
      dispatcherAcknowledgesAbort(state) ||
      state.discardRequest !== undefined ||
      state.pendingCommands.some(({ command }) => command === 'pause' || command === 'abort')
    )
      return undefined
    const restackDue = landingRestackDue(state, facts.log)
    if (state.kind !== 'node') {
      const due =
        continuationDue({ state, restackDue }) ||
        // Non-observable open execution whose lease expired: relaunch in Place 2 (#1495).
        (state.openExecution !== undefined &&
          (state.status === 'queued' || state.status === 'running') &&
          leafHoldsSlot({ state, restackDue }))
      return due ? { record, facts } : undefined
    }
    const now = this.deps.clock()
    const build: CapacityBuild = {
      record,
      state,
      workspace: facts.workspace !== null,
      restackDue,
    }
    let node = this.nodeContinuation(build, now)
    if (
      node === undefined &&
      state.openExecution !== undefined &&
      state.slotAdmittedSeq !== undefined &&
      state.status !== 'paused' &&
      nodeHoldsSlot(build, now) &&
      janitorDue(state.janitor, now)
    ) {
      const need = nodeRunnerWork(build, now)
      if (need !== undefined && (need.request === 'reconcile' || state.nodeOpened)) node = need
    }
    return node === undefined ? undefined : { record, facts, node }
  }

  /** The due continuations in launch order: priority, then `updatedAt`,
   * then slug. */
  private continuationOrder(): {
    record: BuildRecord
    facts: CurrentBuildFacts
    node?: NodeSlotNeed
  }[] {
    return [...this.continuationQueue.values()].sort(
      (a, b) =>
        priorityRank(buildPriority(a.facts.state)) - priorityRank(buildPriority(b.facts.state)) ||
        Date.parse(a.record.updatedAt) - Date.parse(b.record.updatedAt) ||
        (a.record.slug < b.record.slug ? -1 : a.record.slug > b.record.slug ? 1 : 0),
    )
  }

  private async serveContinuations(
    report: TickReport,
    launched: Set<string>,
    paused: boolean,
  ): Promise<boolean> {
    for (const { record, facts, node } of this.continuationOrder()) {
      const slug = record.slug
      if (!this.continuationQueue.has(slug)) continue
      if (this.runnerStarting(slug, launched)) {
        this.continuationQueue.delete(slug)
        continue
      }
      if (!this.placeGate()) return false
      this.pass.start()
      this.continuationQueue.delete(slug)
      this.tickPrioritized.add(slug)
      this.continuationServing = slug
      const outcome = await this.serveContinuation(
        record,
        facts,
        node,
        report,
        launched,
        this.tickPaused,
      )
      this.continuationServing = undefined
      if (outcome !== 'waiting' && !this.budgetSpent(this.tickOpts)) this.pass.finish()
      await this.pollMidPassWakes()
      if (this.activePlace === 'continuations' && this.hasHigherPreFloorWork('continuations'))
        return false
    }
    void paused
    return true
  }

  /** One continuation's launch, by the path that owns its kind of start: a
   * queued leaf with a ticket completes its dispatch; any other leaf and a node's held
   * reconcile get the lease sweep's pass, with the first-claim grace kept; a
   * node's verification or propose runner starts through node admission's
   * own path, with no fleet measurement since it holds its slot. Failures
   * are contained per build. */
  private async serveContinuation(
    record: BuildRecord,
    facts: CurrentBuildFacts,
    node: NodeSlotNeed | undefined,
    report: TickReport,
    launched: Set<string>,
    paused: boolean,
  ): Promise<'done' | 'waiting' | 'failed'> {
    const { state } = facts
    if (heldByRepositoryPause(state, paused)) return 'done'
    const now = this.deps.clock()
    // A queued leaf completes its dispatch; one whose record names no ticket
    // has no dispatch to complete and gets the lease sweep's pass, as
    // dispatch recovery leaves it to.
    if (state.kind !== 'node' && state.status === 'queued' && record.ticket !== undefined) {
      try {
        return await this.completeQueuedDispatch(record, state, report, launched, paused)
      } catch (error) {
        return this.containBuildFailure(record.slug, report, error, 'continuation')
      }
    }
    if (node === undefined || node.request === 'reconcile')
      return this.sweepContained(record, report, launched, paused, now.getTime(), {
        facts,
        keepGrace: true,
      })
    const build: CapacityBuild = {
      record,
      state,
      workspace: facts.workspace !== null,
      restackDue: landingRestackDue(state, facts.log),
    }
    if (node.request === 'verification') await this.admitNode(build, now, report, launched, true)
    else await this.serveProposer(build, now, report, launched)
    return 'done'
  }

  /** Carry the continuation whose serve the work deadline cut before its
   * launch began, every continuation this bounded pass classified and did
   * not serve, then every candidate it never classified, to the next pass as a
   * `launch` entry of the deferred-work hint, which that pass's first stage
   * serves (re-classifying each). Counted on the stage records. Once a
   * pass; the hint write follows with the pass's own. */
  private finalizeContinuationCarries(): void {
    if (this.passPlan === undefined || this.continuationCarriesFinalized) return
    this.continuationCarriesFinalized = true
    const skip = (slug: string) =>
      this.runnerStarting(slug, this.tickLaunched) ||
      this.tickPrioritized.has(slug) ||
      this.tickSwept.has(slug) ||
      this.tickDeferrals.has(slug) ||
      this.carriedOutstanding.has(slug)
    const carry = (slug: string, detail: string) => {
      if (skip(slug)) return
      this.tickDeferrals.set(slug, { step: 'launch', detail })
      this.tickContinuationCarries.add(slug)
    }
    // A serve the work deadline cut before its runner start began: no cut
    // launch settlement, provision continuation or noted deferral owns it,
    // so it is carried like the rest.
    const serving = this.continuationServing
    if (
      serving !== undefined &&
      !this.tickStartsBegun.has(serving) &&
      !this.continuations.has(serving) &&
      !this.tickDeferrals.has(serving) &&
      !this.carriedOutstanding.has(serving)
    ) {
      this.tickDeferrals.set(serving, {
        step: 'launch',
        detail: 'the work deadline cut its launch',
      })
      this.tickContinuationCarries.add(serving)
    }
    for (const { record } of this.continuationOrder())
      carry(record.slug, 'its next run did not fit this pass')
    for (const slug of this.continuationUnreached.keys()) carry(slug, 'the pass did not reach it')
    const carriedCount = this.nextContinuationCarryList().length
    if (carriedCount > 0)
      this.pass.carryOn(
        this.floorContinuationsRan ? 'floor-continuations' : 'continuations',
        carriedCount,
      )
    this.continuationQueue.clear()
    this.continuationUnreached.clear()
  }

  private async recoverDispatches(
    report: TickReport,
    launched: Set<string>,
    paused: boolean,
    opts: TickOpts = {},
  ): Promise<void> {
    const candidates = await this.discoveryEntries(false)
    for (const { record } of candidates) this.discoveryUnreached.add(record.slug)
    for (const entry of candidates) {
      const { record } = entry
      if (
        record.ticket === undefined ||
        launched.has(record.slug) ||
        this.continuations.has(record.slug) ||
        this.tickPrioritized.has(record.slug) ||
        this.continuationClassified.has(record.slug)
      ) {
        this.discoveryUnreached.delete(record.slug)
        continue
      }
      if (this.outOfBudget(opts)) break
      this.discoveryUnreached.delete(record.slug)
      if (await this.versionDeferred(entry)) continue
      const { state } = await this.store.buildFacts(record.slug)
      if (state.status === 'queued') this.tickSwept.add(record.slug)
      if (
        state.status !== 'queued' ||
        state.discardRequest !== undefined ||
        dispatcherAcknowledgesAbort(state) ||
        heldByRepositoryPause(state, paused)
      ) {
        continue
      }
      const outcome = await this.attemptDispatchCompletion(record, launched, report)
      if (outcome === 'completed') report.recovered += 1
      if (outcome === 'failed') {
        launched.add(record.slug)
        this.discoveryOutstanding.add(record.slug)
      }
    }
  }

  // ── c. Dispatch-command startup resume (SPEC §2.2, §15.6-C) ────────────────

  private async resumeCurrent(
    report: TickReport,
    launched: Set<string>,
    paused: boolean,
    opts: TickOpts = {},
  ): Promise<void> {
    const store = this.store
    const candidates = await this.discoveryEntries(true)
    for (const { record } of candidates) this.discoveryUnreached.add(record.slug)
    for (const entry of candidates) {
      const { record } = entry
      if (launched.has(record.slug)) {
        this.discoveryUnreached.delete(record.slug)
        continue
      }
      if (this.outOfBudget(opts)) break
      this.discoveryUnreached.delete(record.slug)
      if (await this.versionDeferred(entry)) continue

      const facts = await store.buildFacts(record.slug)
      const state = facts.state
      if (
        state.status === 'done' ||
        state.status === 'aborted' ||
        (state.status === 'queued' && state.discardRequest !== undefined) ||
        dispatcherAcknowledgesAbort(state) ||
        heldByRepositoryPause(state, paused)
      ) {
        continue
      }

      if (
        state.status === 'queued' &&
        !state.pendingCommands.some((command) => command.command === 'abort') &&
        !(await this.dispatchBudget(record.slug))
      )
        continue
      const decision = await this.decideBuild(record.slug, state, facts.log, report)
      if (decision === undefined) continue
      if (decision.kind === 'wait') {
        if (decision.reason === 'blocked' && state.openEscalations.length > 0) {
          report.blockedDiagnostics.push(
            `build ${record.slug} skipped: open escalations ${state.openEscalations
              .map((escalation) => escalation.id)
              .join(', ')}`,
          )
        }
        continue
      }
      if (this.deps.workspaces.recovery !== undefined) continue
      const result = await this.launch(record.slug, launched, report)
      if (result === 'scheduled') report.resumed += 1
    }
  }

  // ── c'. Ticket waits (SPEC §11 "Ticket waits") ─────────────────────────────

  /**
   * Validate every pending `wait.requested` against the ticket source: the
   * dispatcher holds the source for local and hosted builds alike, so a
   * build session needs no ticket credential to declare a wait. Accepted, the
   * missing blockers are added to the build's ticket and `wait.entered` parks
   * the build; refused, `wait.refused` writes nothing to the ticket and the
   * declaring phase re-runs with the reason as guidance.
   *
   * Runs from the lease sweep's wait part (`serviceTicketWaits`), before the
   * per-build sweep, whether or not the repository is paused or accepting new
   * work: waits are bookkeeping for existing work.
   *
   * Per-tick cost: none beyond the waiting builds' digests the wait part
   * reads. Only a build whose digest marks a pending request (`waitPending`) is read
   * further — one reduced `buildFacts` read plus its ticket-source calls. A
   * request is pending for one tick per declaration, plus retries after a
   * source failure, plus the ticks its remote commit publication takes to
   * settle (no ticket calls while it does).
   */
  private async serviceWaitRequests(record: BuildRecord, report: TickReport): Promise<void> {
    const { state } = await this.store.buildFacts(record.slug)
    const request = pendingWaitRequest(state)
    if (request === undefined || state.kind === 'node') return
    try {
      await this.serviceWaitRequest(record, state, request)
    } catch (error) {
      rethrowAuthorityLapse(error)
      // A source failure writes nothing; the request is decided next tick.
      const message =
        error instanceof Error || isForgeFailure(error) ? error.message : String(error)
      report.janitorFailed += 1
      report.janitorDiagnostics.push(
        `build ${record.slug}: ticket wait ${request.id} not checked — ${message}`,
      )
    }
  }

  private async serviceWaitRequest(
    record: BuildRecord,
    state: BuildState,
    request: NonNullable<BuildState['waitRequest']>,
  ): Promise<void> {
    const refuse = async (
      cause: EventPayload<'wait.refused'>['cause'],
      tickets: string[],
      message: string,
    ): Promise<void> => {
      await this.store.appendIfCurrent(record.slug, state.lastSeq, {
        actor: DISPATCHER,
        type: 'wait.refused',
        payload: { id: request.id, cause, tickets, message },
      })
    }
    // An implement declaration's commits are published before the wait is
    // entered. Until the settlement stage records `wait.published` the
    // request stays pending; a recorded loss refuses it.
    const publication = request.publication
    if (publication !== undefined && !publication.published) {
      if (publication.lost)
        return refuse(
          'publication-lost',
          request.tickets,
          "publishing this build's commits before the wait failed: the publication was lost, " +
            'so your local commits were not published; continue, or declare the wait again',
        )
      return
    }
    const tickets = this.deps.tickets
    if (!record.ticket)
      return refuse(
        'no-source-ticket',
        request.tickets,
        'this build has no source ticket to record blockers on; continue without waiting, or escalate',
      )
    const found: Ticket[] = []
    const unknown: string[] = []
    for (const id of request.tickets) {
      const ticket = await tickets.get(id)
      if (ticket === null) unknown.push(id)
      else found.push(ticket)
    }
    if (unknown.length)
      return refuse(
        'unknown-ticket',
        unknown,
        `not found in the ${tickets.name} ticket source: ${unknown.join(', ')}; check the ids and declare the wait again, or continue without it`,
      )
    const ownId = await this.currentTicketId(record)
    const own = found.filter((ticket) => ticket.ref.id === ownId).map((ticket) => ticket.ref.id)
    if (own.length)
      return refuse(
        'own-ticket',
        own,
        `${ownId} is this build's own ticket; a build cannot wait on itself`,
      )
    const rejectedState = this.rejectedState()
    const completed = found
      .filter((ticket) => ticket.resolved && !holdsState(ticket.state, rejectedState))
      .map((ticket) => ticket.ref.id)
    if (completed.length)
      return refuse(
        'completed',
        completed,
        `already completed: ${completed.join(', ')}; continue without waiting on them`,
      )
    const canonical = [...new Map(found.map((ticket) => [ticket.ref.id, ticket.ref])).values()]
    const self = await tickets.get(ownId)
    if (self === null) throw new Error(`build ticket ${ownId} is missing from ${tickets.name}`)
    const missing = canonical
      .map((ref) => ref.id)
      .filter((id) => !(self.blockedBy ?? []).includes(id))
    if (missing.length) await changeBlockers(tickets, ownId, missing, 'block')
    const escalation = this.deps.ids('esc')
    const names = canonical.map((ref) => ref.id).join(', ')
    await this.store.appendIfCurrent(record.slug, state.lastSeq, {
      actor: DISPATCHER,
      type: 'wait.entered',
      payload: {
        id: request.id,
        escalation,
        tickets: canonical.map((ref) => ({
          source: ref.source,
          id: ref.id,
          ...(ref.url !== undefined ? { url: ref.url } : {}),
          ...(ref.title !== undefined ? { title: ref.title } : {}),
        })),
        reason: request.reason,
        question:
          `Waiting on ${names} to complete: ${request.reason}. ` +
          `The wait ends when they all complete; answer to end it early, and ${request.phase} resumes with the answer.`,
      },
    })
  }

  /**
   * End open ticket waits whose tickets settled (SPEC §11 "Ticket waits").
   * Every waited ticket completed: `wait.ended {cause: automatic}`, and the
   * build resumes ahead of claims at its level. Any waited ticket rejected (the
   * configured rejected role) or deleted: one `policy/wait-unresolvable`
   * escalation naming it, which the reducer reads as the wait's end. A wait
   * with tickets still pending stays in place.
   *
   * Runs once per tick from the lease sweep's wait part
   * (`serviceTicketWaits`), before its per-build pass, whether or not the
   * repository is paused or accepting new work.
   *
   * Per-tick cost: the waiting builds' digests `serviceTicketWaits` already
   * read, so no store read is added. With no open wait it
   * makes no call; otherwise one batched `dependencyStates` over the unique
   * waited ids. A build's reduced `buildFacts` is read only when the stage
   * is about to write for it — once per wait end. A source failure writes
   * nothing and the waits are checked again next tick.
   */
  private async releaseTicketWaits(
    entries: readonly { record: BuildRecord; digest: BuildDigest }[],
    report: TickReport,
    opts: TickOpts,
  ): Promise<void> {
    const tickets = this.deps.tickets
    const migrations = this.store.repositoryFacts().ticketMigrations
    const waiting: {
      entry: { record: BuildRecord; digest: BuildDigest }
      record: BuildRecord
      wait: BuildDigestTicketWait
      ids: string[]
    }[] = []
    for (const entry of entries) {
      const { record, digest } = entry
      const wait = digest.ticketWait
      if (digest.terminal !== undefined || digest.kind === 'node' || wait === undefined) continue
      try {
        const ids = wait.tickets.map(
          (ref) => resolveTicketRef(migrations, ref, tickets.name, record.slug).id,
        )
        waiting.push({ entry, record, wait, ids })
      } catch (error) {
        const message = error instanceof Error ? error.message : String(error)
        report.janitorFailed += 1
        report.janitorDiagnostics.push(
          `build ${record.slug}: ticket wait ${wait.id} not checked — ${message}`,
        )
      }
    }
    if (waiting.length === 0 || this.outOfBudget(opts)) return
    const nodes = new Map<string, DependencyNode>()
    try {
      const rejectedState = this.rejectedState()
      const states = await tickets.dependencyStates([...new Set(waiting.flatMap(({ ids }) => ids))])
      for (const state of states) nodes.set(state.id, markRejected(state, rejectedState))
    } catch (error) {
      rethrowAuthorityLapse(error)
      const message =
        error instanceof Error || isForgeFailure(error) ? error.message : String(error)
      report.janitorFailed += 1
      report.janitorDiagnostics.push(`ticket waits not checked — ${message}`)
      return
    }
    for (const { entry, record, wait, ids } of waiting) {
      const release = ticketWaitRelease(ids, nodes)
      if (release === undefined) continue
      if (this.outOfBudget(opts)) return
      try {
        if (await this.versionDeferred(entry)) continue
        const { state } = await this.store.buildFacts(record.slug)
        const open = openTicketWait(state)
        if (open?.id !== wait.id) continue
        if (release.kind === 'complete')
          await this.store.appendIfCurrent(record.slug, state.lastSeq, {
            actor: DISPATCHER,
            type: 'wait.ended',
            payload: { id: open.id, cause: 'automatic', message: waitReleasedText(ids) },
          })
        else
          await this.store.appendIfCurrent(record.slug, state.lastSeq, {
            actor: DISPATCHER,
            type: 'escalation.raised',
            payload: {
              id: this.deps.ids('esc'),
              phase: open.phase,
              round: open.round,
              source: 'policy',
              policyCause: 'wait-unresolvable',
              question: waitUnresolvableQuestion(ids, release.tickets, tickets.name),
              refs: release.tickets.map((ticket) => ticket.id),
            },
          })
      } catch (error) {
        rethrowAuthorityLapse(error)
        const message =
          error instanceof Error || isForgeFailure(error) ? error.message : String(error)
        report.janitorFailed += 1
        report.janitorDiagnostics.push(
          `build ${record.slug}: ticket wait ${wait.id} not released — ${message}`,
        )
      }
    }
  }

  /** Bounded Place 4 (`waits`) ticket-wait release pass: pending-first,
   * allows its first release item while `< floorAt`, then runs until half the
   * time left before `floorAt`. */
  private async releaseTicketWaitsBounded(
    entries: readonly { record: BuildRecord; digest: BuildDigest }[],
    report: TickReport,
    checked?: { nodes: Map<string, DependencyNode>; queried: Set<string> },
  ): Promise<{ allChecked: boolean; stopped: boolean; preempted: boolean; unreached: string[] }> {
    const tickets = this.deps.tickets
    const migrations = this.store.repositoryFacts().ticketMigrations
    const waiting: {
      entry: { record: BuildRecord; digest: BuildDigest }
      record: BuildRecord
      wait: BuildDigestTicketWait
      ids: string[]
    }[] = []
    for (const entry of entries) {
      const { record, digest } = entry
      const wait = digest.ticketWait
      if (digest.terminal !== undefined || digest.kind === 'node' || wait === undefined) continue
      try {
        const ids = wait.tickets.map(
          (ref) => resolveTicketRef(migrations, ref, tickets.name, record.slug).id,
        )
        waiting.push({ entry, record, wait, ids })
      } catch (error) {
        const message = error instanceof Error ? error.message : String(error)
        report.janitorFailed += 1
        report.janitorDiagnostics.push(
          `build ${record.slug}: ticket wait ${wait.id} not checked — ${message}`,
        )
      }
    }
    if (waiting.length === 0)
      return { allChecked: true, stopped: false, preempted: false, unreached: [] }
    const ordered = pendingFirst(waiting, ({ record }) => record.slug, this.carriedWaits)
    if (this.outOfBudget(this.tickOpts) || this.hardStopReached()) {
      return {
        allChecked: false,
        stopped: true,
        preempted: false,
        unreached: ordered.map(({ record }) => record.slug),
      }
    }
    const nodes = checked?.nodes ?? new Map<string, DependencyNode>()
    const queried = checked?.queried ?? new Set<string>()
    const missingIds = [...new Set(ordered.flatMap(({ ids }) => ids))].filter(
      (id) => !queried.has(id),
    )
    if (missingIds.length > 0) {
      try {
        const rejectedState = this.rejectedState()
        const states = await tickets.dependencyStates(missingIds)
        for (const state of states) nodes.set(state.id, markRejected(state, rejectedState))
        for (const id of missingIds) queried.add(id)
      } catch (error) {
        rethrowAuthorityLapse(error)
        const message =
          error instanceof Error || isForgeFailure(error) ? error.message : String(error)
        report.janitorFailed += 1
        report.janitorDiagnostics.push(`ticket waits not checked — ${message}`)
        return { allChecked: false, stopped: false, preempted: false, unreached: [] }
      }
    }
    for (let i = 0; i < ordered.length; i++) {
      const { entry, record, wait, ids } = ordered[i]!
      const release = ticketWaitRelease(ids, nodes)
      if (release === undefined) continue
      if (!this.placeGate()) {
        return {
          allChecked: false,
          stopped: true,
          preempted: false,
          unreached: ordered.slice(i).map(({ record }) => record.slug),
        }
      }
      this.pass.start()
      try {
        if (!(await this.versionDeferred(entry))) {
          const { state } = await this.store.buildFacts(record.slug)
          const open = openTicketWait(state)
          if (open?.id === wait.id) {
            if (release.kind === 'complete') {
              await this.store.appendIfCurrent(record.slug, state.lastSeq, {
                actor: DISPATCHER,
                type: 'wait.ended',
                payload: { id: open.id, cause: 'automatic', message: waitReleasedText(ids) },
              })
              this.continuationClassified.delete(record.slug)
            } else {
              await this.store.appendIfCurrent(record.slug, state.lastSeq, {
                actor: DISPATCHER,
                type: 'escalation.raised',
                payload: {
                  id: this.deps.ids('esc'),
                  phase: open.phase,
                  round: open.round,
                  source: 'policy',
                  policyCause: 'wait-unresolvable',
                  question: waitUnresolvableQuestion(ids, release.tickets, tickets.name),
                  refs: release.tickets.map((ticket) => ticket.id),
                },
              })
            }
          }
        }
      } catch (error) {
        rethrowAuthorityLapse(error)
        const message =
          error instanceof Error || isForgeFailure(error) ? error.message : String(error)
        report.janitorFailed += 1
        report.janitorDiagnostics.push(
          `build ${record.slug}: ticket wait ${wait.id} not released — ${message}`,
        )
      }
      if (!this.budgetSpent(this.tickOpts)) this.pass.finish()
      await this.pollMidPassWakes()
      if (this.hasHigherPreFloorWork('waits')) {
        return {
          allChecked: false,
          stopped: false,
          preempted: true,
          unreached: ordered.slice(i + 1).map(({ record }) => record.slug),
        }
      }
    }
    return { allChecked: true, stopped: false, preempted: false, unreached: [] }
  }

  // ── d. Lease sweep (SPEC §15.6-C) ──────────────────────────────────────────

  /**
   * Predicate: lease expired or absent + the engine has runner work →
   * re-attach a runner. Actionability is `decideNext`'s, not a status
   * heuristic — the two must agree or work the engine would decide is never
   * executed (a runner is the only pendingCommands/decision consumer). Every
   * non-`wait` decision re-attaches; that covers phase work, but also:
   *
   * - pending operator commands on paused/blocked builds (D2, §15.2.7: "a
   *   runner that is dead still receives its commands on resume" — the
   *   request does not change status, only the kernel's acknowledgement
   *   does, so a status gate would strand resume/abort forever);
   * - post-PR phase work while prState is 'open' (§15.7: the verify re-run
   *   after `reconcile.completed`; §5: finalize post-steps still due after
   *   `finalize.completed`) and the reconcile run while 'conflicted';
   * - engine-side escalation raises (stall/policy) a dead runner never
   *   appended.
   *
   * Every `wait` reason is correctly parked: blocked/paused (human), awaiting
   * spec (human lands rev N+1; the next tick sees run-phase plan), awaiting
   * PR (janitor duty), done/aborted (janitor duty). The supervising launcher
   * reserves the execution lease and the child renews it; the reduced log tells it where to resume
   * (started-without-terminal work re-runs from the phase start).
   *
   * Reads: named wake/due/carry candidates with no lease holder,
   * and one indexed `dueBy` read for builds whose lease
   * due time has passed; a build with a live lease is never swept, though
   * its pending wait request is still served in visit order. A bounded pass
   * serves the builds the previous one did not reach first.
   */
  private async leaseSweep(
    report: TickReport,
    launched: Set<string>,
    paused: boolean,
    opts: TickOpts = {},
  ): Promise<void> {
    const now = this.deps.clock().getTime()
    await this.serviceTicketWaits(report, opts)
    // The sweep's candidates: selected builds with no lease holder, plus
    // builds whose lease due time has passed, from the work-build index. A
    // build with a live lease is healthy and never visited. Terminal builds
    // are filtered on the digest before the lease and TTL checks, so a zero
    // TTL cannot fall through to a log read.
    const due = new Set(
      (await this.store.listWorkBuilds(this.deps.repo, { dueBy: new Date(now).toISOString() }))
        .filter(({ due }) => due?.lease !== undefined && Date.parse(due.lease) <= now)
        .map(({ slug }) => slug),
    )
    const sweepable = ({ record }: { record: BuildRecord }) =>
      record.lease === undefined || due.has(record.slug)
    const requested = ({ digest }: { digest: BuildDigest }) =>
      digest.waitPending === true && digest.kind !== 'node'
    // A build with a pending wait request joins the loop whatever its lease:
    // its request is served at its own place in the visit order, so a slot
    // one build's accepted wait frees is seen only by the builds after it,
    // as before #1510.
    const candidates = (await this.discoveryEntries(false, due)).filter(
      (entry) => sweepable(entry) || requested(entry),
    )
    for (const entry of candidates) {
      const { record } = entry
      if (this.outOfBudget(opts)) break
      this.tickSwept.add(record.slug)
      if (await this.versionDeferred(entry)) continue
      if (requested(entry)) {
        await this.serviceWaitRequests(record, report)
        const fresh = (await this.store.buildEntries([record.slug]))[0]
        if (fresh?.digest.waitPending) this.discoveryOutstanding.add(record.slug)
      }
      if (!sweepable(entry)) continue
      if (this.runnerStarting(record.slug, launched)) continue
      if (this.tickPrioritized.has(record.slug)) continue
      await this.sweepContained(record, report, launched, paused, now)
    }
  }

  private async serviceTicketWaits(report: TickReport, opts: TickOpts): Promise<void> {
    const waiting = await this.store.listWorkBuilds(this.deps.repo, { ticketWait: true })
    if (waiting.length === 0) return
    const entries: { record: BuildRecord; digest: BuildDigest }[] = []
    for (const { slug } of waiting) {
      const record = await this.store.getBuild(slug)
      if (record === null) continue
      const digest = { slug, ...(await readPersistedBuildDigest(this.store, slug)).value }
      // The index may still list a completed build.
      if (digest.terminal !== undefined || digest.kind === 'node') continue
      // A deferred build's waits stay undecided, as the filtered listing
      // kept them out; the check reads nothing without decisive facts.
      if (await this.versionDeferred({ record, digest })) continue
      entries.push({ record, digest })
    }
    await this.releaseTicketWaits(entries, report, opts)
  }

  /** One build's lease-sweep pass under the sweep's per-build containment:
   * one build's failure never stops the caller from advancing the others.
   * Workspace failures are already durable against the build; a
   * repository-wide cooldown or an authority lapse still ends the tick.
   * `waiting` is a try-again-later outcome (a forge, mixed-version or budget
   * deferral); `failed` is a contained failure reported in diagnostics. */
  private async sweepContained(
    record: BuildRecord,
    report: TickReport,
    launched: Set<string>,
    paused: boolean,
    now: number,
    carried?: SweepCarry,
  ): Promise<'done' | 'waiting' | 'failed'> {
    try {
      return await this.sweepBuild(record, report, launched, paused, now, carried)
    } catch (error) {
      return this.containBuildFailure(record.slug, report, error, 'lease sweep')
    }
  }

  /** The per-build containment the lease sweep and the deferred stage share:
   * an authority lapse or a repository-wide forge cooldown escapes; a budget
   * deferral is noted for the next invocation; a forge or mixed-version
   * deferral waits; anything else is reported as this build's failure. */
  private async containBuildFailure(
    slug: string,
    report: TickReport,
    error: unknown,
    what: string,
  ): Promise<'waiting' | 'failed'> {
    rethrowAuthorityLapse(error)
    if (isRecoveryDeferred(error)) {
      await this.noteDeferral(slug, recoveryStepOf(error) ?? 'resume', errorText(error))
      return 'waiting'
    }
    if (error instanceof ForgeRequestDeferred) {
      this.discoveryOutstanding.add(slug)
      return 'waiting'
    }
    if (error instanceof MixedVersionDeferral) return 'waiting'
    if (error instanceof ForgeCooldown) throw error
    const message = error instanceof Error || isForgeFailure(error) ? error.message : String(error)
    this.discoveryOutstanding.add(slug)
    report.janitorFailed += 1
    report.janitorDiagnostics.push(`build ${slug}: ${what} failed — ${message}`)
    return 'failed'
  }

  /**
   * Stage −1 — deferred deadline-gated work. Builds the previous invocation
   * recorded in `dispatcher.work-deferred` (a provision, a launch the work
   * deadline cut, or a stopped-sandbox recovery the budget deferred) are
   * served first, before settlement and the janitor spend the window, by the
   * path that finishes their start (`serviceCarriedStart`): a cut launch's
   * exact-holder lease first, dispatch completion for a build still queued,
   * the ordinary `sweepBuild` pass otherwise. The hint is never authority:
   * each pass re-derives every decision from fresh build state, and a stale
   * entry does nothing and is retired.
   *
   * In a bounded pass the stage serves, in order (#1491): journaled starts
   * answering an urgent or manual request; carried builds; continuations
   * (`serviceContinuations`); the other journaled starts; carried parked
   * admissions; carried preparations. Every non-exempt admission or claim in
   * the stage thus follows the continuations the store shows. The first
   * three are stopped only by the work deadline and the floor, never by the
   * stage's share.
   *
   * Per-tick cost: zero reads when nothing is carried and no build is a
   * continuation candidate (the hint comes from the repository facts the
   * tick already reduced; candidates from named wake/due/carry discovery).
   * Otherwise the record listing and digests from this tick's epoch cache,
   * with no fleet-wide compatibility pass, plus one reduced `buildFacts`
   * read per carried build visited and per candidate classified — a read
   * the recovery stage or the lease sweep would otherwise make later, and
   * which both now skip. A cut holder still holding its lease adds at most
   * one provider fence, one exact-holder release and one record read. At
   * most `MAX_DEFERRED_WORK` entries. Writes: at most one hint append when
   * the list changes.
   */
  /** Unbounded-pass servicing of carried builds and preparations from an
   * earlier bounded pass. */
  private async serviceDeferredWork(
    report: TickReport,
    launched: Set<string>,
    paused: boolean,
    opts: TickOpts,
  ): Promise<void> {
    for (const [slug, entry] of [...this.carriedStoreSettlement]) {
      if (this.outOfBudget(opts)) break
      entry.visited = true
      const found = await this.buildEntry(slug)
      if (found === undefined || found.digest.terminal !== undefined) {
        this.carriedStoreSettlement.delete(slug)
        continue
      }
      if (entry.instance !== undefined && found.record.lease?.holder === entry.instance) {
        const outcome = await this.settleCutHolder(slug, entry.instance, 'launch')
        if (outcome === 'released') {
          this.carriedStoreSettlement.delete(slug)
          if (!this.carriedOutstanding.has(slug))
            this.carriedOutstanding.set(slug, { step: 'launch', visited: false })
        }
      } else {
        this.carriedStoreSettlement.delete(slug)
        if (!this.carriedOutstanding.has(slug))
          this.carriedOutstanding.set(slug, { step: 'launch', visited: false })
      }
    }
    if (this.carriedOutstanding.size > 0)
      await this.serviceDeferredBuilds(report, launched, paused, () => !this.outOfBudget(opts))
    await this.resumeCarriedPreparations(
      [...this.carriedPreparationsOutstanding.keys()],
      report,
      launched,
      paused,
      () => !this.outOfBudget(opts),
    )
  }

  /** In a bounded pass, the carried preparations that answer a pending start
   * request, in start read order, each marked `early` when its request is
   * urgent or manual. In memory. */
  private startAnsweringPreparations(): { attempt: string; early: boolean }[] {
    if (this.passPlan === undefined) return []
    const facts = this.store.repositoryFacts()
    const order = startReadOrder(Object.values(facts.ticketStarts.pending), this.carriedStarts).map(
      ({ seq }) => seq,
    )
    const answering: { attempt: string; index: number; early: boolean }[] = []
    for (const attempt of this.carriedPreparationsOutstanding.keys()) {
      const held = facts.preparation[attempt]
      const request = held === undefined ? undefined : this.pendingStartFor(held)
      if (request !== undefined)
        answering.push({
          attempt,
          index: order.indexOf(request.seq),
          early: EARLY_START_TIERS.includes(startTierOf(request)),
        })
    }
    return answering
      .sort((a, b) => a.index - b.index)
      .map(({ attempt, early }) => ({ attempt, early }))
  }

  /** Resume carried ticket preparations (#1431) while `gate` allows. */
  private async resumeCarriedPreparations(
    attempts: readonly string[],
    report: TickReport,
    launched: Set<string>,
    paused: boolean,
    gate: () => boolean,
  ): Promise<void> {
    for (const attempt of attempts) {
      const entry = this.carriedPreparationsOutstanding.get(attempt)
      // Resumed earlier this pass, or retired.
      if (entry === undefined || this.tickResumedAttempts.has(attempt)) continue
      if (!gate()) break
      const held = this.store.repositoryFacts().preparation[attempt]
      if (held === undefined) {
        this.carriedPreparationsOutstanding.delete(attempt)
        continue
      }
      entry.visited = true
      this.tickResumedAttempts.add(attempt)
      let outcome: 'done' | 'waiting' | 'failed'
      try {
        outcome = await this.resumeCarriedPreparation(held, report, launched, this.tickPaused)
      } catch (error) {
        rethrowAuthorityLapse(error)
        report.janitorFailed += 1
        report.janitorDiagnostics.push(String(error))
        outcome = 'failed'
      }
      const interrupted = this.budgetSpent(this.tickOpts)
      if (outcome !== 'waiting' && !interrupted && !this.tickPreparationCarries.has(attempt)) {
        this.carriedPreparationsOutstanding.delete(attempt)
        this.pass.finish()
      }
      await this.pollMidPassWakes()
    }
    void paused
  }

  /**
   * Decide the parked admissions the previous bounded pass deferred and did
   * not retry (#1435), first and without deferring again, against the latest
   * durable claim demand, start requests and higher-level waiters. Occupancy
   * is rebuilt from that pass's witness, never by measuring the fleet: one
   * changed-builds feed call since the witness position (no event rows),
   * then one record, digest and facts read for each witness holder, waiter
   * and time-dependent node, each build changed since, and each carried
   * waiter. Every other
   * open build is unchanged since the measurement and its slot state takes
   * no clock (`nodeSlotTimeDependent`), so it still holds and requests
   * nothing. An admitted waiter launches through the ordinary sweep pass and
   * the lease sweep skips it. Without a usable witness (none recorded, or
   * the feed reports a reset or rejects) nothing is read here: each carried
   * waiter keeps only its closed boundary, and the sweep decides it on its
   * ordinary visit.
   */
  private async serviceCarriedAdmissions(
    report: TickReport,
    launched: Set<string>,
    paused: boolean,
    opts: TickOpts,
  ): Promise<void> {
    const witness = this.carriedWitness
    const pending = [...this.carriedParked].filter(([, entry]) => !entry.decided)
    if (witness === undefined || pending.length === 0) return
    let changed: ChangedBuilds
    try {
      changed = await this.store.listBuildsChangedSince(this.deps.repo, witness.position)
    } catch (error) {
      rethrowAuthorityLapse(error)
      return
    }
    if (compareChangePositions(changed.position, witness.position) < 0) return
    const read = new Set([
      ...witness.holders,
      ...witness.waiters.map((waiter) => waiter.slug),
      ...witness.volatile,
      ...changed.builds.map((build) => build.slug),
      ...pending.map(([slug]) => slug),
    ])
    const measured: CapacityBuild[] = []
    const facts = new Map<string, CurrentBuildFacts>()
    for (const slug of read) {
      const entry = await this.buildEntry(slug)
      if (entry === undefined || entry.digest.terminal !== undefined) continue
      const current = await this.store.buildFacts(slug)
      facts.set(slug, current)
      measured.push(await this.capacityBuildOf(entry.record, entry.digest, current, launched))
    }
    const order = pending.map(([slug]) => slug)
    const waiting: CapacityBuild[] = []
    for (const slug of order) {
      const build = measured.find((candidate) => candidate.record.slug === slug)
      // Terminal or gone: retired.
      if (build === undefined || build.state.kind === 'node') this.carriedParked.delete(slug)
      else waiting.push(build)
    }
    waiting.sort(
      (a, b) =>
        priorityRank(buildPriority(a.state)) - priorityRank(buildPriority(b.state)) ||
        order.indexOf(a.record.slug) - order.indexOf(b.record.slug),
    )
    for (const build of waiting) {
      const slug = build.record.slug
      const entry = this.carriedParked.get(slug)
      if (entry === undefined || entry.decided) continue
      if (!this.passItem(opts)) break
      entry.decided = true
      if (launched.has(slug)) {
        this.pass.finish()
        continue
      }
      this.tickPrioritized.add(slug)
      await this.sweepContained(
        build.record,
        report,
        launched,
        this.tickPaused,
        this.deps.clock().getTime(),
        { facts: facts.get(slug)!, measured },
      )
      if (!this.budgetSpent(this.tickOpts)) this.pass.finish()
      await this.pollMidPassWakes()
    }
    void paused
  }

  /** Unbounded servicing of carried builds. */
  private async serviceDeferredBuilds(
    report: TickReport,
    launched: Set<string>,
    paused: boolean,
    gate: () => boolean,
  ): Promise<void> {
    for (const slug of [...this.carriedOutstanding.keys()]) {
      if (!gate()) break
      const entry = this.carriedOutstanding.get(slug)!
      if (entry.visited) continue
      const found = await this.buildEntry(slug)
      if (found === undefined || found.digest.terminal !== undefined) {
        this.retireCarried(slug)
        continue
      }
      entry.visited = true
      this.tickPrioritized.add(slug)
      if (launched.has(slug)) {
        this.retireCarried(slug)
        continue
      }
      const outcome = await this.serviceCarriedStart(found.record, entry, report, launched, paused)
      const interrupted = this.budgetSpent(this.tickOpts)
      if (outcome !== 'waiting' && !interrupted && !this.tickDeferrals.has(slug))
        this.retireCarried(slug)
    }
  }

  /**
   * One carried entry's early-stage pass, by the path that finishes its
   * start. A cut launch's exact holder is settled first (fenced when its
   * entry still owes the fence, then released), never from attach history.
   * A build still `queued` completes its dispatch through the same
   * fact-driven helper as `recoverDispatches`, so a first provision the
   * budget deferred after a claim is provisioned here rather than retired
   * by a sweep that never completes a dispatch. Anything else gets the
   * ordinary sweep pass, without the first-claim grace: a carried entry
   * names a start this dispatcher deferred or cut, with no runner pending.
   */
  private async serviceCarriedStart(
    record: BuildRecord,
    entry: { step: DeferredWorkStep; instance?: string },
    report: TickReport,
    launched: Set<string>,
    paused: boolean,
  ): Promise<'done' | 'waiting' | 'failed'> {
    const slug = record.slug
    // A provision already in flight in this process owns the start.
    if (this.continuations.has(slug)) return 'waiting'
    try {
      let facts: CurrentBuildFacts | undefined
      if (entry.instance !== undefined && record.lease?.holder === entry.instance) {
        facts = await this.store.buildFacts(slug)
        const owed = entry.step === 'fence' ? 'fence' : 'launch'
        if ((await this.settleCutHolder(slug, entry.instance, owed, facts)) !== 'released')
          return 'waiting'
        delete entry.instance
        // The release appended nothing: only the record's lease changed.
        record = (await this.store.getBuild(slug)) ?? record
      } else if (entry.instance !== undefined) {
        // Someone else's lease is the exclusivity gate; the ordinary pass
        // decides. The cut holder no longer holds anything to settle.
        delete entry.instance
      }
      facts ??= await this.store.buildFacts(slug)
      const state = facts.state
      // A carried launch is re-classified (#1491): a pass may carry a
      // continuation it never classified, and one that holds no slot must
      // never be admitted here, ahead of the waiters it would pass.
      if (
        entry.step === 'launch' &&
        this.passPlan !== undefined &&
        state.status !== 'queued' &&
        !mixedVersionDeferred(state)
      ) {
        const relaunch = this.carriedLaunchNeed(record, facts)
        if (relaunch === 'retire') {
          // Not a continuation: the ordinary stages decide it this pass.
          this.tickPrioritized.delete(slug)
          return 'done'
        }
        if (relaunch !== undefined)
          return await this.serveContinuation(record, facts, relaunch, report, launched, paused)
      }
      // A mixed-version deferral keeps the entry waiting, as the sweep does.
      if (state.status !== 'queued' || mixedVersionDeferred(state))
        return await this.sweepContained(
          record,
          report,
          launched,
          paused,
          this.deps.clock().getTime(),
          { facts },
        )
      return await this.completeQueuedDispatch(record, state, report, launched, paused)
    } catch (error) {
      return this.containBuildFailure(slug, report, error, 'deferred start')
    }
  }

  /** What a carried `launch` entry of a build that is not queued needs
   * (#1491): `retire` for one that holds no slot and owes nothing to a
   * pending pause or abort, a node's verification or propose need to serve
   * as a continuation, or undefined for the ordinary sweep pass. */
  private carriedLaunchNeed(
    record: BuildRecord,
    facts: CurrentBuildFacts,
  ): NodeSlotNeed | 'retire' | undefined {
    const { state } = facts
    if (state.pendingCommands.some(({ command }) => command === 'pause' || command === 'abort'))
      return undefined
    if (state.kind !== 'node')
      return leafHoldsSlot({ state, restackDue: landingRestackDue(state, facts.log) })
        ? undefined
        : 'retire'
    const now = this.deps.clock()
    const build: CapacityBuild = {
      record,
      state,
      workspace: facts.workspace !== null,
      restackDue: landingRestackDue(state, facts.log),
    }
    const need = this.nodeContinuation(build, now)
    if (need !== undefined) return need.request === 'reconcile' ? undefined : need
    return nodeHoldsSlot(build, now) || legacyNodeRunner(build, now) ? undefined : 'retire'
  }

  /** A queued build's dispatch completion, through the same fact-driven
   * helper as `recoverDispatches`. */
  private async completeQueuedDispatch(
    record: BuildRecord,
    state: BuildState,
    report: TickReport,
    launched: Set<string>,
    paused: boolean,
  ): Promise<'done' | 'waiting' | 'failed'> {
    if (
      record.ticket === undefined ||
      state.discardRequest !== undefined ||
      dispatcherAcknowledgesAbort(state) ||
      heldByRepositoryPause(state, paused)
    )
      return 'done'
    const outcome = await this.attemptDispatchCompletion(record, launched, report)
    switch (outcome) {
      case 'completed':
        report.recovered += 1
        return 'done'
      case 'deferred':
        // A budget wait re-noted it; a kicked, in-flight or foreign-live
        // provision is owned elsewhere.
        return 'done'
      case 'parked':
        // Missing accounts hold the start; anything else is a durable park.
        return this.accountsAvailable() ? 'done' : 'waiting'
      case 'failed':
        launched.add(record.slug)
        this.discoveryOutstanding.add(record.slug)
        return 'failed'
    }
  }

  /** A claimed build whose first dispatch the work deadline cut after
   * `build.created` admitted it (the preparation resolution or the dispatch
   * completion): it keeps its slot, and the next invocation runs its
   * provision first. Rethrows `error`. */
  private async carryCutFirstDispatch(slug: string, error: unknown): Promise<never> {
    if (this.budgetSpent(this.tickOpts))
      await this.noteDeferral(
        slug,
        'provision',
        'the work deadline cut the first dispatch after its claim',
      ).catch(() => {})
    throw error
  }

  /** Run one write or provider call in the tick's scope: the work window, or
   * the bounded teardown scope once the work signal aborted. */
  private scoped<T>(run: () => Promise<T>): Promise<T> {
    if (this.tickOpts.workSignal?.aborted !== true) return run()
    const teardown = this.tickOpts.teardownWrite
    if (teardown === undefined)
      return Promise.reject(new Error('no teardown scope for work after the work deadline'))
    return teardown(run)
  }

  /**
   * Settle a launch the work deadline cut after it claimed the build's
   * execution lease (GitHub #1415). Runs in bounded teardown, before the
   * repository lease is released: a start never requested only releases the
   * exact holder; a requested start is fenced first, and released only once
   * the fence is confirmed. Whatever teardown cannot finish is carried with
   * the cut instance, and the next invocation finishes it first.
   */
  private async settleCutLaunch(cut: CutLaunch): Promise<void> {
    const outcome = await this.settleCutHolder(
      cut.slug,
      cut.instance,
      cut.startRequested ? 'fence' : 'launch',
    )
    if (outcome === 'released')
      await this.noteDeferral(
        cut.slug,
        'launch',
        `the work deadline cut the launch ${cut.startRequested ? 'after its provider start; the sandbox was fenced and' : 'before its provider start;'} its execution lease was released`,
      )
  }

  /**
   * Fence (when `owed` is `fence`) and release a cut launch's exact-holder
   * execution lease. A lease is released only for a start never requested
   * or after a confirmed or absent fence, so a released-but-running guest can
   * never re-claim it beside a replacement. A pending outcome is noted with
   * the instance and the step still owed. Every call goes through `scoped`.
   */
  private async settleCutHolder(
    slug: string,
    instance: string,
    owed: 'launch' | 'fence',
    known?: CurrentBuildFacts,
  ): Promise<'released' | 'fence-pending' | 'release-pending'> {
    const kept = (step: 'fence' | 'launch', detail: string) =>
      this.noteDeferral(
        slug,
        step,
        `${detail}; execution lease kept for the next invocation to ${step === 'fence' ? 'fence' : 'release'}`,
        instance,
      )
    if (owed === 'fence') {
      try {
        const facts = known ?? (await this.scoped(() => this.store.buildFacts(slug)))
        const open = openWorkspace(facts)
        const recovery = open === null ? undefined : this.workspaceOwner(open)?.recovery
        // No open workspace, or a local provider: nothing remote can run.
        if (open !== null && recovery !== undefined) {
          if (recovery.fence === undefined) {
            if (!(await this.scoped(() => this.reapStaleWorkspace(slug, facts, 'replacement')))) {
              await kept('fence', 'the sandbox could not be reaped')
              return 'fence-pending'
            }
          } else {
            const teardown = this.tickOpts.workSignal?.aborted === true
            const fenced = await this.scoped(() =>
              recovery.fence!(
                {
                  provider: open.provider,
                  ref: open.ref,
                  path: open.path ?? open.ref,
                  ...(open.localPath !== undefined ? { localPath: open.localPath } : {}),
                  branch: open.branch,
                },
                teardown ? { teardown } : undefined,
              ),
            )
            if (fenced.outcome === 'unknown') {
              await this.scoped(() =>
                this.recordInfrastructureFailure(slug, facts, {
                  provider: open.provider,
                  workspaceRef: open.ref,
                  operation: 'reconcile',
                  error: stepAttributed('fence', new Error(fenced.error)),
                  cleanupPending: true,
                }),
              ).catch((error: unknown) => rethrowAuthorityLapse(error))
              await kept('fence', `the sandbox stop is unconfirmed — ${fenced.error}`)
              return 'fence-pending'
            }
          }
        }
      } catch (error) {
        rethrowAuthorityLapse(error)
        await kept('fence', errorText(error))
        return 'fence-pending'
      }
    }
    try {
      await this.scoped(() => this.store.releaseLease(slug, instance))
    } catch (error) {
      rethrowAuthorityLapse(error)
      await kept('launch', `the execution lease release failed — ${errorText(error)}`)
      return 'release-pending'
    }
    return 'released'
  }

  /** Bounded teardown (#1415): wait for runner starts the work deadline cut
   * mid-flight to settle (fence, lease release, carry), then name each
   * deferral this tick has not yet reported, as the tick report would. The
   * carries reach the pass state teardown writes next (`persistPassState`).
   * No reads; never rejects. */
  async settleCutStarts(): Promise<string[]> {
    while (this.startsInFlight.size > 0) await Promise.allSettled([...this.startsInFlight])
    // An abandoned pass carries the parked admissions it deferred (#1435).
    if (this.tickOpts.deadlineAt !== undefined && this.inFlightReport !== undefined) {
      this.finalizeContinuationCarries()
      this.finalizeParkedCarries()
      this.finalizePlaceCarries()
    }
    const lines: string[] = []
    for (const [slug, deferral] of this.tickDeferrals) {
      if (this.reportedDeferrals.has(slug)) continue
      this.reportedDeferrals.add(slug)
      lines.push(deferralLine(slug, deferral))
    }
    lines.push(...this.unreportedPreparationCarries())
    lines.push(...this.unreportedParkedCarries())
    return lines
  }

  /** This tick's carried parked admissions not yet named in a report or
   * teardown line, each marked reported. */
  private unreportedParkedCarries(): string[] {
    const lines: string[] = []
    for (const [slug, level] of this.tickParkedCarries) {
      const key = `parked:${slug}`
      if (this.reportedDeferrals.has(key)) continue
      this.reportedDeferrals.add(key)
      lines.push(parkedCarryLine(slug, level))
    }
    return lines
  }

  /** Carry every parked admission this bounded pass deferred and did not
   * retry to the next pass (#1435): named on the stage record and the tick
   * report, and written with the hint. Once per pass. */
  private finalizeParkedCarries(): void {
    if (this.tickOpts.deadlineAt === undefined || this.parkedCarriesFinalized) return
    this.parkedCarriesFinalized = true
    let count = 0
    for (const [slug, level] of this.pendingParkedRetries) {
      this.tickParkedCarries.set(slug, level)
      this.pass.carriedAdmission(slug, level)
      count++
    }
    if (count > 0) this.pass.carryOn('intake', count)
    this.pendingParkedRetries.clear()
  }

  /** The hint's `parked` entry this tick would write: carried admissions
   * this pass has not decided, in carried order, then this pass's carries,
   * capped. A dropped slug is still a waiter, which a later pass defers and
   * carries again. The witness is this pass's measurement when it carried
   * anything new (it describes the fleet, so it serves every slug), else the
   * carried one. An unbounded tick keeps the entry as read. */
  private nextParked(): ParkedCarry | undefined {
    if (this.tickOpts.deadlineAt === undefined) return this.recordedParked
    const slugs = new Set<string>()
    for (const [slug, entry] of this.carriedParked) if (!entry.decided) slugs.add(slug)
    for (const slug of this.tickParkedCarries.keys()) slugs.add(slug)
    if (slugs.size === 0) return undefined
    const witness = this.tickParkedCarries.size > 0 ? this.tickWitness : this.carriedWitness
    return {
      slugs: [...slugs].slice(0, MAX_CARRIED_ADMISSIONS),
      ...(witness !== undefined ? { witness } : {}),
    }
  }

  /** The hint's `starts` entry this tick would write (#1460): the pending
   * start requests this bounded pass did not evaluate, in read order, capped
   * at eight, leaving out any whose ticket has an interrupted preparation
   * (its resume answers it). Until the pass decides its carry, and in a pass
   * that is paused or whose claim gate is closed, the recorded entry is kept.
   * An unbounded tick keeps the entry as read. */
  private nextStartCarry(): number[] | undefined {
    if (this.passPlan === undefined || !this.startCarryFinal) return this.recordedStarts
    if (this.tickPaused || !this.claimGateOpen()) return this.recordedStarts
    const facts = this.store.repositoryFacts()
    const excluded = new Set<string>()
    for (const attempt of Object.values(facts.preparation))
      if (this.interruptedByDeadline(attempt)) excluded.add(ticketStartKey(attempt.ticket))
    const carry = startReadOrder(Object.values(facts.ticketStarts.pending), this.carriedStarts)
      .filter(
        (request) =>
          !this.startsEvaluated.has(request.seq) && !excluded.has(ticketStartKey(request.ticket)),
      )
      .slice(0, MAX_CARRIED_STARTS)
    return carry.length > 0 ? carry.map(({ seq }) => seq) : undefined
  }

  /** The report line naming the start requests this pass carried. */
  private startCarryLine(): string | undefined {
    if (this.passPlan === undefined || !this.startCarryFinal) return undefined
    const carry = this.nextStartCarry()
    if (carry === undefined || carry.length === 0) return undefined
    const pending = Object.values(this.store.repositoryFacts().ticketStarts.pending)
    const ids = carry.flatMap((seq) => {
      const request = pending.find((entry) => entry.seq === seq)
      return request === undefined ? [] : [request.ticket.id]
    })
    return `start requests carried to the next pass: ${ids.join(', ')}`
  }

  /** This tick's carried preparations not yet named in a report or teardown
   * line, each marked reported. */
  private unreportedPreparationCarries(): string[] {
    const lines: string[] = []
    for (const [attempt, { ticket, detail }] of this.tickPreparationCarries) {
      const key = `prep:${attempt}`
      if (this.reportedDeferrals.has(key)) continue
      this.reportedDeferrals.add(key)
      lines.push(preparationCarryLine(ticket, detail))
    }
    return lines
  }

  /** Record that this tick carried `attempt`'s ticket preparation to the
   * next invocation (#1431); the pass state carries it. The first reason
   * noted wins. */
  private async notePreparationCarry(
    attempt: string,
    ticket: TicketRef,
    detail?: string,
  ): Promise<void> {
    if (!this.tickPreparationCarries.has(attempt))
      this.tickPreparationCarries.set(attempt, {
        ticket,
        ...(detail !== undefined ? { detail } : {}),
      })
  }

  /** The hint's preparation entries this tick would write, ordered as
   * `nextDeferralList` orders builds and capped from the tail. A dropped
   * entry is still resumed: its attempt carries the work-deadline stamp
   * preparation recovery resumes from. */
  private nextPreparationCarryList(): CarriedPreparation[] {
    const list: CarriedPreparation[] = []
    const seen = new Set<string>()
    const push = (attempt: string, ticket: TicketRef) => {
      if (seen.has(attempt)) return
      seen.add(attempt)
      list.push({ ticket, attempt })
    }
    for (const [attempt, entry] of this.carriedPreparationsOutstanding)
      if (!entry.visited) push(attempt, entry.ticket)
    for (const [attempt, entry] of this.carriedPreparationsOutstanding)
      if (entry.visited) push(attempt, entry.ticket)
    for (const [attempt, { ticket }] of this.tickPreparationCarries) push(attempt, ticket)
    return list.slice(0, MAX_CARRIED_PREPARATIONS)
  }

  /** A carried hint entry whose own pass showed it no longer needs priority.
   * Never writes: the next hint write simply omits it. */
  private retireCarried(slug: string): void {
    this.carriedOutstanding.delete(slug)
  }

  /** Record that this tick deferred `slug`'s deadline-gated `step` for
   * budget; the pass state carries it. `instance` names a cut execution
   * whose lease the next invocation settles first. */
  private async noteDeferral(
    slug: string,
    step: DeferredWorkStep,
    detail?: string,
    instance?: string,
  ): Promise<void> {
    // Route release-only cut-launch leases to Place 1 (`store-settlement`) and
    // provider-settlement deferrals to Place 3 (`settlement`); all other
    // build carries belong to Place 2 (`continuations`).
    if (step === 'launch' && instance !== undefined) {
      this.tickStoreSettlementCarries.set(slug, { slug, instance })
    } else if (
      this.activePlace === 'settlement' &&
      (step === 'resume' || step === 'fence' || step === 'preserve' || step === 'cleanup')
    ) {
      this.tickSettlementDeferred.set(`execution\u0000${slug}`, {
        kind: 'execution',
        id: slug,
        step,
      })
    }
    // The first step noted wins, except that a kept cut-execution lease
    // always reaches the hint: the next invocation must settle it first.
    if (!this.tickDeferrals.has(slug) || instance !== undefined)
      this.tickDeferrals.set(slug, {
        step,
        ...(detail !== undefined ? { detail } : {}),
        ...(instance !== undefined ? { instance } : {}),
      })
  }

  /** Place 1 (`store-settlement`) pending release-only cut-launch leases. */
  private nextStoreSettlementList(): StoreSettlementPending[] {
    const list: StoreSettlementPending[] = []
    const seen = new Set<string>()
    const push = (slug: string, instance?: string) => {
      if (seen.has(slug)) return
      seen.add(slug)
      list.push({ slug, ...(instance !== undefined ? { instance } : {}) })
    }
    for (const [slug, entry] of this.carriedStoreSettlement)
      if (!entry.visited) push(slug, entry.instance)
    for (const [slug, entry] of this.carriedStoreSettlement)
      if (entry.visited && this.tickStoreSettlementCarries.has(slug))
        push(slug, this.tickStoreSettlementCarries.get(slug)!.instance)
    for (const [slug, entry] of this.tickStoreSettlementCarries) push(slug, entry.instance)
    return list.slice(0, MAX_DEFERRED_WORK)
  }

  /** Place 2 (`continuations`) pending builds: unvisited carried entries first,
   * then visited carried entries still outstanding, then new deferrals
   * (excluding items routed to Place 1 `storeSettlement` or Place 3 `settlement`). */
  private nextContinuationCarryList(): ContinuationPending[] {
    const list: ContinuationPending[] = []
    const seen = new Set<string>()
    const settlementIds = new Set(
      [...this.tickSettlementDeferred.values()]
        .filter((item) => item.kind === 'execution')
        .map((item) => item.id),
    )
    const push = (slug: string, entry: { step: DeferredWorkStep; instance?: string }) => {
      if (seen.has(slug)) return
      if (entry.step === 'launch' && entry.instance !== undefined) return
      if (settlementIds.has(slug) && !this.carriedOutstanding.has(slug)) return
      seen.add(slug)
      list.push({
        slug,
        step: entry.step,
        ...(entry.instance !== undefined ? { instance: entry.instance } : {}),
      })
    }
    for (const [slug, entry] of this.carriedOutstanding) if (!entry.visited) push(slug, entry)
    for (const [slug, entry] of this.carriedOutstanding)
      if (entry.visited) push(slug, this.tickDeferrals.get(slug) ?? entry)
    for (const [slug, deferral] of this.tickDeferrals) push(slug, deferral)
    return list.slice(0, MAX_DEFERRED_WORK)
  }

  persistPassState(): Promise<void> {
    this.passStateWritten ??= this.writePassState()
    return this.passStateWritten
  }

  private async writePassState(): Promise<void> {
    if (!this.passStateLoaded) return
    if (this.identityBuffered.size > 0 || this.identityReleased.size > 0)
      await this.writeHint(() => this.flushIdentities())
    this.finalizeContinuationCarries()
    this.finalizeParkedCarries()
    this.finalizePlaceCarries()
    const storeSettlement = this.nextStoreSettlementList()
    const continuations = this.nextContinuationCarryList()
    const settlement =
      this.tickOpts.deadlineAt === undefined
        ? this.passStateBase.placePending?.settlement
        : this.settlementRan
          ? this.settlementPendingOut
          : this.carriedSettlement.length > 0
            ? this.carriedSettlement
            : undefined
    const waits =
      this.tickOpts.deadlineAt === undefined
        ? this.passStateBase.placePending?.waits
        : this.waitsRan
          ? this.waitsPendingOut
          : this.carriedWaits.length > 0
            ? this.carriedWaits
            : undefined
    const waitsCheckedAt =
      this.tickOpts.deadlineAt === undefined
        ? this.passStateBase.waitsCheckedAt
        : this.waitsRan
          ? this.nextWaitsCheckedAt
          : this.passStateBase.waitsCheckedAt
    const tickets = this.nextPreparationCarryList()
    const parked = this.nextParked()
    const starts = this.nextStartCarry()
    const placePending: PlacePending = {
      ...(storeSettlement.length > 0 ? { storeSettlement } : {}),
      ...(continuations.length > 0 ? { continuations } : {}),
      ...(settlement !== undefined && settlement.length > 0 ? { settlement } : {}),
      ...(waits !== undefined && waits.length > 0 ? { waits } : {}),
      ...(this.midPassWokenPending.size > 0 ? { woken: [...this.midPassWokenPending] } : {}),
    }
    const next = nextPassState({
      previous: this.passStateBase,
      ...(this.janitorPlan !== undefined ? { plan: this.janitorPlan } : {}),
      janitorStarted: this.janitorStageStarted,
      finished: this.janitorFinished,
      started: this.janitorStarted,
      now: (this.tickNow ?? this.deps.clock()).getTime(),
      safetyIntervalMs: this.tickSafetyIntervalMs,
      visitCursors: this.janitorVisitCursors,
      observed: new Set((this.janitorEntries ?? []).map(({ record }) => record.slug)),
      forgeWaiting: new Set(
        (this.janitorEntries ?? [])
          .filter(({ digest }) => waitsOnForge(digest))
          .map(({ record }) => record.slug),
      ),
      ...(Object.keys(placePending).length > 0 ? { placePending } : {}),
      ...(waitsCheckedAt !== undefined ? { waitsCheckedAt } : {}),
      ...(tickets.length > 0 ? { tickets } : {}),
      ...(parked !== undefined ? { parked } : {}),
      ...(starts !== undefined ? { starts } : {}),
      ...(this.identityKey() !== undefined ? { identity: this.identityKey()! } : {}),
    })
    const outstanding = [
      ...new Set([...next.pending, ...this.discoveryUnreached, ...this.discoveryOutstanding]),
    ]
    if (outstanding.length > MAX_PASS_STATE_PENDING) next.sweep = {}
    next.pending = outstanding.slice(0, MAX_PASS_STATE_PENDING)
    if (passStateEqual(next, this.recordedPassState)) return
    const outcome = await this.writeHint(async () => {
      if (!this.store.journalRecorded()) await this.store.ensureRepo(this.deps.repo)
      await this.store.appendRepo(this.deps.repo, {
        actor: DISPATCHER,
        type: 'dispatcher.pass-state',
        payload: next,
      })
    })
    if (outcome === true) {
      this.recordedPassState = next
      this.recordedDeferrals = continuations.map(({ slug, step, instance }) => ({
        slug,
        step: step ?? 'launch',
        ...(instance !== undefined ? { instance } : {}),
      }))
      this.recordedPreparationCarries = tickets
      this.recordedParked = parked
      this.recordedStarts = starts
    } else if (outcome !== false) this.passStateWriteFailure = outcome
  }

  /** The daily webhook ping (SPEC §8.10). Once a day has passed since the
   * latest `dispatcher.webhook-ping-reserved` (read from the reduced facts
   * this pass already loaded, so an idle pass costs nothing), append a new
   * reservation under repository authority; only after it is durable list
   * the hooks and ping the active one under `webhookOrigin`. Every outcome
   * after a reservation is the day's attempt; a skipped or failed
   * reservation makes no forge call and leaves the ping to a later pass. */
  private async pingWebhookIfDue(report: TickReport, opts: TickOpts): Promise<void> {
    const origin = this.deps.webhookOrigin
    const forge = this.deps.forge
    if (origin === undefined || !forge.inspectWebhooks || !forge.pingWebhook) return
    const now = (this.tickNow ?? this.deps.clock()).getTime()
    if (!webhookPingDue(this.store.repositoryFacts().webhookPingReservedAt, now)) return
    // Never through the late teardown path: nothing may follow a teardown write.
    if (this.outOfBudget(opts) || this.tickOpts.workSignal?.aborted === true) return
    const reserved = await this.writeHint(async () => {
      if (!this.store.journalRecorded()) await this.store.ensureRepo(this.deps.repo)
      await this.store.appendRepo(this.deps.repo, {
        actor: DISPATCHER,
        type: 'dispatcher.webhook-ping-reserved',
        payload: { forge: forge.name },
      })
    })
    if (reserved !== true) {
      if (reserved !== false)
        report.deferredDiagnostics.push(`webhook ping reservation failed: ${reserved}`)
      return
    }
    try {
      const inspection = await forge.inspectWebhooks()
      if (inspection.access === 'denied') return
      const hook = findHostedWebhook(inspection.webhooks, origin)
      if (hook === undefined || !hook.active) return
      await forge.pingWebhook(hook.id)
    } catch (error) {
      rethrowAuthorityLapse(error)
      // Best effort: the reservation stands; the next attempt is a day later.
    }
  }

  /** The pass-state write failure this pass, named once: on the tick report,
   * or by bounded teardown. */
  passStateFailure(): string | undefined {
    const failure = this.passStateWriteFailure
    this.passStateWriteFailure = undefined
    return failure
  }

  /** The write discipline every scheduling hint shares: nothing once
   * authority is lost; past the work deadline, abandoned work writes only
   * through the bounded, authorized teardown scope. Best effort: true when
   * written, false when skipped, the failure text otherwise. An authority
   * lapse escapes. */
  private async writeHint(append: () => Promise<unknown>): Promise<boolean | string> {
    if (this.deps.holdsRepoAuthority?.() === false) return false
    const late = this.tickOpts.workSignal?.aborted === true
    const teardown = this.tickOpts.teardownWrite
    if (late && teardown === undefined) return false
    try {
      await (late ? teardown!(append) : append())
      return true
    } catch (error) {
      rethrowAuthorityLapse(error)
      return errorText(error)
    }
  }

  /** This tick's janitor visits per operation (#1481). */
  private get janitorClock(): () => number {
    return this.deps.opts?.janitorClock ?? Date.now
  }
  private janitorPass = new JanitorPassMeter(() => this.janitorClock())
  /** Visits waiting for a deposit; kept across ticks so an unbounded loop
   * writes at most one deposit a minute. */
  private readonly janitorBuffer = new JanitorVisitBuffer()
  private janitorDepositedAt: number | undefined
  /** Whether this tick's visits already joined the buffer. */
  private janitorVisitsBuffered = false
  /** This pass's one deposit attempt, shared by every later caller. */
  private janitorDeposit: Promise<void> | undefined
  private janitorVisitWriteFailure: string | undefined

  /** Deposit the janitor visits this pass finished (#1481): one
   * retention-managed repository artifact, never an event, so no journal
   * reader sees a new row. A bounded pass deposits whenever it visited; an
   * unbounded loop at most once per {@link JANITOR_VISITS_DEPOSIT_INTERVAL_MS}.
   * Best effort, through the scheduling-hint write discipline. Public for
   * bounded teardown, like `persistPassState`.
   *
   * A pass makes at most one attempt: the tick's own call and bounded
   * teardown, which may run while that write is still in flight or after it
   * failed ambiguously, share it, so one pass never writes twice. Samples a
   * failed or skipped attempt kept stay buffered for the next pass. */
  persistJanitorVisits(): Promise<void> {
    this.janitorDeposit ??= this.depositJanitorVisits()
    return this.janitorDeposit
  }

  private async depositJanitorVisits(): Promise<void> {
    if (!this.janitorVisitsBuffered) {
      this.janitorVisitsBuffered = true
      this.janitorBuffer.push(this.janitorPass.samples())
    }
    const bounded = this.tickOpts.deadlineAt !== undefined
    const now = this.janitorClock()
    if (
      !bounded &&
      this.janitorDepositedAt !== undefined &&
      now - this.janitorDepositedAt < JANITOR_VISITS_DEPOSIT_INTERVAL_MS
    )
      return
    // A repository with no record yet has nowhere to keep them; the samples
    // stay buffered. Known from this tick's journal refresh, never a read.
    if (!this.store.journalRecorded()) return
    const pending = this.janitorBuffer.take()
    if (pending === undefined) return
    const content: JanitorVisitsArtifact = {
      at: new Date(now).toISOString(),
      bounded,
      visits: pending.visits,
    }
    const outcome = await this.writeHint(() =>
      this.store.putRepoArtifact(this.deps.repo, {
        kind: JANITOR_VISITS_ARTIFACT,
        content: JSON.stringify(content),
        metadata: { builds: pending.builds },
      }),
    )
    if (outcome === true) {
      this.janitorBuffer.clear()
      this.janitorDepositedAt = now
    } else if (outcome !== false) this.janitorVisitWriteFailure = outcome
  }

  /** Count and name this tick's deferrals on its report. Runs in `tick()`,
   * so every early return of `runTick` is covered. */
  private finishDeferrals(report: TickReport): void {
    this.deferralsFinished = true
    for (const [slug, deferral] of this.tickDeferrals) {
      // A carried continuation is counted on its stage record (#1491).
      if (deferral.step !== 'provision' && !this.tickContinuationCarries.has(slug))
        report.recoveryDeferred += 1
      // Bounded teardown may already have named it.
      if (this.reportedDeferrals.has(slug)) continue
      this.reportedDeferrals.add(slug)
      report.deferredDiagnostics.push(deferralLine(slug, deferral))
    }
    if (this.tickPreparationCarries.size > 0)
      report.preparationsCarried = this.tickPreparationCarries.size
    report.deferredDiagnostics.push(...this.unreportedPreparationCarries())
    report.deferredDiagnostics.push(...this.unreportedParkedCarries())
    const startCarry = this.startCarryLine()
    if (startCarry !== undefined) report.deferredDiagnostics.push(startCarry)
    const failure = this.passStateFailure()
    if (failure !== undefined)
      report.deferredDiagnostics.push(
        `pass state not recorded for the next invocation — ${failure}`,
      )
  }

  /**
   * Decide a parked attempt's sampled measurement (SPEC §13.1.1): a
   * command's medians or a judge panel's win rate. The attempt's runner
   * holds only its own build, so it records the samples and the dispatcher
   * records `attempt.measured` against the node's ε and starting spread as
   * they stand now, or a `policy/measurement-failed`
   * escalation when the node's ruler or harness pin moved past the request.
   *
   * Cost: the sampled-but-undecided check reads the reduced state the sweep
   * already holds, so a tick with nothing sampled reads nothing more. One
   * record lookup and one reduced read of the node per sampled request, once:
   * either append makes the request no longer pending. A lost race is
   * decided again next tick.
   */
  private async recordSampledMeasurement(slug: string, state: BuildState): Promise<void> {
    const sampled = sampledMeasurement(state)
    const request = state.attemptMeasurement?.request
    if (sampled === undefined || request === undefined) return
    const { seq: _seq, ...requested } = request
    // A missing node is refused once rather than failing every tick.
    const decided =
      (await this.store.getBuild(request.node)) === null
        ? { refusal: `node ${request.node} does not exist` }
        : decideSampledMeasurement(
            (await readBuildFacts(this.store, request.node)).value.state,
            requested,
            sampled,
          )
    if ('measured' in decided)
      await this.store.appendIfCurrent(slug, state.lastSeq, {
        actor: DISPATCHER,
        type: 'attempt.measured',
        payload: decided.measured,
      })
    else
      await this.store.appendIfCurrent(slug, state.lastSeq, {
        actor: DISPATCHER,
        type: 'escalation.raised',
        payload: {
          id: this.deps.ids('esc'),
          phase: 'measurement',
          source: 'policy',
          policyCause: 'measurement-failed',
          question:
            `Measurement request ${request.id} was sampled but cannot be decided: ${decided.refusal}. ` +
            'No result was recorded; the attempt needs a fresh measurement request under the current ruler.',
        },
      })
  }

  /** One build's lease-sweep pass; `sweepContained` contains its failures.
   * Resolves `waiting` when a mixed-version deferral holds the build, and
   * `done` otherwise. */
  private async sweepBuild(
    record: BuildRecord,
    report: TickReport,
    launched: Set<string>,
    paused: boolean,
    now: number,
    carried?: SweepCarry,
  ): Promise<'done' | 'waiting'> {
    return (await this.sweepBuildPass(record, report, launched, paused, now, carried)) ?? 'done'
  }

  /** Settle, in place and without a runner, every session an ended execution
   * left open (SPEC §15.6-C), on running, held and terminal builds alike: an
   * unfinished occurrence with a native handle of a live build is suspended as
   * resumable, every other session is ended `reclaimed`. A terminal build
   * needs no `decision`. Each write is conditional on the cursor, so a runner that
   * attached meanwhile wins; the next visit decides again. Returns whether
   * anything was written. */
  private async settleEndedExecutionSessions(
    slug: string,
    facts: CurrentBuildFacts,
    decision: ReturnType<typeof decideNextFromFacts> | undefined,
    opts?: { settlePublication?: boolean },
  ): Promise<boolean> {
    const { state } = facts
    if (facts.open !== null) return false
    // A hold (pause, escalation) keeps the engine waiting, so its decision
    // cannot say whether an occurrence is finished. Its durable terminal can:
    // an unfinished one keeps its native continuation through suspension.
    const unfinished = new Set<string>()
    for (const session of settlementTerminalChecks(state, decision)) {
      const postStep = session.phase === 'finalize' && session.role !== 'finalize'
      const finished = postStep
        ? facts.log.finalizeStepsDone.has(session.role)
        : (
            await readTerminalGuardBoundary(
              this.store,
              slug,
              session.phase,
              session.round ?? 1,
              session.session,
            )
          ).value.diagnostic !== undefined
      if (!finished) unfinished.add(session.session)
    }
    const { suspend, end } = endedExecutionSessionSettlement(state, decision, unfinished)
    if (suspend.length === 0 && end.length === 0) return false
    const ended = state.executions.at(-1)
    const outcome = facts.lastExecution
    if (ended === undefined || outcome === 'open' || outcome === 'none') return false
    const execution = { instance: ended.instance, outcome }
    const now = this.deps.clock().getTime()
    let cursor = state.lastSeq
    let wrote = false
    for (const session of end) {
      const appended = await this.store.appendIfCurrent(slug, cursor, {
        actor: KERNEL,
        type: 'session.ended',
        payload: {
          session: session.session,
          outcome: 'reclaimed',
          reclaimedBy: {
            instance: this.deps.ids('session-settlement'),
            resumedFromSeq: state.lastSeq,
          },
        },
      })
      if (appended === null) return wrote
      cursor = appended.seq
      wrote = true
    }
    for (const session of suspend) {
      const { session: id, phase, round, role, runner, model } = session
      const appended = await this.store.appendWithArtifactsIfCurrent(
        slug,
        cursor,
        [
          {
            kind: 'transcript',
            content: JSON.stringify({ session: id, interrupted: true, execution }),
            metadata: {
              session: id,
              phase,
              round,
              role,
              runner,
              ...(model !== undefined ? { model } : {}),
              interrupted: true,
            },
          },
        ],
        (deposited) => ({
          actor: KERNEL,
          type: 'session.suspended',
          payload: {
            session: id,
            phase,
            ...(round !== undefined ? { round } : {}),
            handle: session.nativeHandle,
            cause: 'shutdown',
            activeMs: Math.max(0, now - Date.parse(session.startedAt)),
            transcript: { kind: deposited[0]!.kind, rev: deposited[0]!.revision },
            execution,
          },
        }),
      )
      if (appended === null) return wrote
      cursor = appended.event.seq
      wrote = true
    }
    // Settling the last open session can complete a summary boundary the
    // ended guest never requested. The host's publication settlement repairs
    // that, as it does before any launch; it is best effort here.
    if (wrote && opts?.settlePublication !== false)
      try {
        await this.settlePublication?.(slug)
      } catch (error) {
        rethrowAuthorityLapse(error)
      }
    return wrote
  }

  /** `carried` is a deferred-work entry's pass: its facts are already read,
   * and the first-claim grace does not apply. A carried parked admission
   * (#1435) also brings the occupancy it rebuilt (`measured`). A
   * continuation's pass (#1491) keeps the grace (`keepGrace`): nothing this
   * dispatcher deferred names it. */
  private async sweepBuildPass(
    record: BuildRecord,
    report: TickReport,
    launched: Set<string>,
    paused: boolean,
    now: number,
    carried?: SweepCarry,
  ): Promise<'waiting' | undefined> {
    if (record.lease) {
      if (new Date(record.lease.expiresAt).getTime() > now) return // healthy
    }
    const facts = carried?.facts ?? (await this.store.buildFacts(record.slug))
    let state = facts.state
    if (mixedVersionDeferred(state)) {
      return (await deferMixedVersion(this.store, record.slug)) ? 'waiting' : undefined
    }
    // The janitor owns this abort: a sweep must never reap, provision or
    // launch a runner only to acknowledge it.
    if (dispatcherAcknowledgesAbort(state)) return
    if (
      (state.status === 'queued' && state.discardRequest !== undefined) ||
      heldByRepositoryPause(state, paused)
    ) {
      return
    }
    if (
      state.status === 'queued' &&
      !state.pendingCommands.some((command) => command.command === 'abort') &&
      !(await this.dispatchBudget(record.slug))
    )
      return
    const pendingRewrite = facts.publication.latestUncompletedRequest()?.payload
    const retryIntent =
      pendingRewrite?.operation === 'reconcile' && pendingRewrite.rewrite
        ? { operation: 'reconcile' as const, id: pendingRewrite.rewrite.id }
        : facts.log.restack.intent
          ? { operation: 'restack' as const, id: facts.log.restack.intent.id }
          : undefined
    // Publication waits must not prevent a replacement runner from
    // acknowledging controls, including abort on an exhausted episode.
    if (retryIntent && state.pendingCommands.length === 0) {
      try {
        await publicationRetryGate(
          {
            store: this.store,
            slug: record.slug,
            clock: this.deps.clock,
            actor: DISPATCHER,
          },
          retryIntent.operation,
          retryIntent.id,
        )
      } catch (error) {
        if (error instanceof ForgeRequestDeferred) {
          this.discoveryOutstanding.add(record.slug)
          return
        }
        throw error
      }
    }
    const decision = await this.decideBuild(record.slug, state, facts.log, report, true)
    if (decision === undefined) return
    if (state.status === 'done' || state.status === 'aborted') return
    if (decision.kind === 'wait' && decision.reason === 'awaiting-pr' && state.kind !== 'node') {
      this.parkedSettled.add(record.slug)
      // The engine reached the end of the pipeline: record it once per
      // settlement key so capacity stops counting the parked build. A lost
      // race is decided again next tick.
      // A sampled measurement is decided first: the attempt's landing waits
      // on it, while settlement only frees capacity and follows next tick.
      if (sampledMeasurement(state) !== undefined)
        await this.recordSampledMeasurement(record.slug, state)
      else if (settlementDue(state))
        await this.store.appendIfCurrent(record.slug, state.lastSeq, {
          actor: DISPATCHER,
          type: 'pipeline.settled',
          payload: { cycle: settlementKey(state) },
        })
    }
    const orphanEligible = (state: BuildState) =>
      !paused &&
      state.status === 'running' &&
      (state.kind !== 'node' || (integrationCurrent(state) && !nodeLanded(state))) &&
      state.sessions.open.some((session) => session.suspensionCause === undefined)
    const provedEnded =
      facts.open === null &&
      (facts.lastExecution === 'completed' || facts.lastExecution === 'relaunch')
    const cleanup = state.verifyStage.cleanupExecutionSeq
    const conflictDue = nodeConflictRunnerDue(state, decision)
    if (
      (carried === undefined || carried.keepGrace === true) &&
      !record.lease &&
      now - new Date(record.updatedAt).getTime() < this.leaseTtlMs &&
      facts.lastExecution !== 'relaunch' &&
      !(cleanup !== undefined && state.verifyStage.executionSeq <= cleanup) &&
      !(provedEnded && (decision.kind !== 'wait' || orphanEligible(state))) &&
      // A held conflict start no path has begun leaves no start evidence: a
      // fresh admission bumps `updatedAt`, and the grace must not hold it.
      !(conflictDue && this.unstartedConflictStart(record, facts))
    ) {
      // Keep the grace obligation after janitor advances the wake watermark.
      this.discoveryOutstanding.add(record.slug)
      return
    }

    if (
      state.kind === 'node' &&
      !conflictDue &&
      (!integrationCurrent(state) || facts.workspace === null) &&
      decision.kind !== 'wait' &&
      // An ended or crashed node measurement re-attaches to its workspace.
      !(
        (decision.kind === 'measure-baseline' || decision.kind === 'measure-progress') &&
        facts.workspace !== null
      )
    )
      // The cascade owns node runner admission and the in-visit start; the
      // sweep restarts a conflict runner only for a node holding its slot.
      return
    // Raw history, read at most once and only by a branch that acts on it.
    let loaded: CurrentBuildFacts | undefined
    const history = async (): Promise<CurrentBuildFacts> => {
      loaded ??= (await readBuildFacts(this.store, record.slug)).value
      return loaded
    }
    // Liveness gate (durable supervision): a recorded execution the provider
    // observes as RUNNING is left completely alone — no settle, no reap, no
    // replacement, no re-attach. This is the change that stops a supervisor
    // restart from replacing a healthy environment generation. A provider-
    // proved end settles first (completion facts, lease release, publication)
    // and then falls through to the normal decision; a provider-proved loss
    // falls through to the existing stale path below.
    // An ended execution's open sessions are settled in place, without a
    // runner. Orphan relaunch remains for sessions no recorded execution
    // opened, and for a settlement that lost a race.
    if (
      facts.open === null &&
      !launched.has(record.slug) &&
      state.sessions.open.length > 0 &&
      (await this.settleEndedExecutionSessions(record.slug, facts, decision))
    )
      state = (await this.store.buildFacts(record.slug)).state
    let orphanRecoveryDue = orphanEligible(state) && facts.open === null
    const foreignExecution = facts.open
    // A provider- or log-proved end in the same generation re-attaches in
    // place: the guest finished its work, the workspace is still the
    // build's, and replacing the environment would discard a healthy
    // generation. Only an unproven stale lease or a proved loss reaps.
    // A start that later found the open workspace missing is a proved loss
    // too: the recorded end no longer vouches for an environment that is
    // gone, and re-attaching would fail against the same ref forever.
    const failure = state.infrastructureFailure
    const workspaceMissing =
      failure?.cause === 'missing' &&
      failure.operation === 'start' &&
      failure.workspaceRef === facts.workspace?.ref
    let endedInPlace =
      (facts.lastExecution === 'completed' || facts.lastExecution === 'relaunch') &&
      !workspaceMissing
    if (
      foreignExecution !== null &&
      foreignExecution.commandId !== undefined &&
      !launched.has(record.slug)
    ) {
      const owner = this.executionOwner(foreignExecution.provider)
      const execution = owner?.buildExecution
      if (execution?.observe !== undefined) {
        const settlement = await settleOpenExecution(
          {
            store: this.store,
            execution,
            ...(this.settlePublication !== undefined
              ? { settlePublication: this.settlePublication }
              : {}),
            onDeferred: (slug, step, detail) => this.noteDeferral(slug, step, detail),
          },
          record.slug,
          foreignExecution,
        )
        if (settlement === 'running') return
        // Unknown liveness is never proof that an open execution is dead.
        // Settlement may itself raise provider attention. Revalidate cleanup
        // eligibility from the advanced canonical state before admission.
        let settled = await this.store.buildFacts(record.slug)
        if (
          settled.state.sessions.open.length > 0 &&
          (await this.settleEndedExecutionSessions(record.slug, settled, decision))
        )
          settled = await this.store.buildFacts(record.slug)
        orphanRecoveryDue = orphanEligible(settled.state)
        if (settlement === 'settled') {
          report.settled += 1
          endedInPlace = true
        }
      }
    }
    const publicationRecoveryDue =
      state.status !== 'paused' &&
      state.status !== 'blocked' &&
      (facts.publication.pending() || facts.publication.abandonedPending())
    const open = facts.workspace
    // A flagged `cleanup-required` workspace never re-attaches in place: it
    // is reaped and replaced by the next generation.
    if (endedInPlace && open !== null && cleanupRequiredWorkspace(await history()))
      endedInPlace = false
    const runs = decision.kind !== 'wait' || publicationRecoveryDue || orphanRecoveryDue
    // A finished leaf with work to run waits for a slot before anything is
    // reaped, provisioned or launched for it.
    if (
      runs &&
      state.kind !== 'node' &&
      (await this.leafAdmission(record.slug, carried?.measured)) !== 'admit'
    )
      return
    // A node relaunches only for work it holds a slot for: a retained
    // workspace confers none. Abort and pause acknowledgements are ungated.
    if (runs && state.kind === 'node' && !this.nodeRelaunchAdmitted(record, facts)) return
    // A finished parked leaf keeps its workspace until merge or close; a
    // stale environment is reaped only for an admitted replacement.
    // A leaf waiting on tickets, or on the dispatcher's check of its wait,
    // keeps its workspace, branch and phase work the same way.
    if (
      !runs &&
      state.kind !== 'node' &&
      ((decision.kind === 'wait' && decision.reason === 'awaiting-pr') ||
        epilogueLeaf(state) ||
        waitParked(state) ||
        pendingWaitRequest(state) !== undefined)
    )
      return
    // A provider- or log-proved END in the same generation re-attaches in
    // place: the guest finished its work, the workspace is still the
    // build's, and replacing the environment would discard a healthy
    // generation. Only an unproven stale lease or a proved loss reaps.
    if (open !== null && this.workspaceOwner(open)?.recovery !== undefined && !endedInPlace) {
      const parked = decision.kind === 'wait' && !publicationRecoveryDue && !orphanRecoveryDue
      const reason =
        state.status === 'paused'
          ? ('pause' as const)
          : state.status === 'blocked'
            ? ('blocked' as const)
            : ('replacement' as const)
      const reaped = await this.reapStaleWorkspace(record.slug, await history(), reason)
      if (!reaped) {
        this.discoveryOutstanding.add(record.slug)
        return
      }
      if (!parked) {
        // Recovery-capable provider: reap inline (bounded), then kick the
        // same background continuation — it provisions and launches without
        // blocking this tick. Local providers never enter this branch.
        const kicked = await this.ensureProvisionContinuation(record, await history(), 'launch')
        if (kicked === 'kicked') {
          report.provisioning += 1
          report.swept += 1
        } else if (kicked === 'budget-wait') report.provisioningDeferred += 1
        return
      }
    }
    // Reachable via the reap block above: when the wait decision is parked
    // (no publication recovery due) the `if (!parked)` arm continues, but the
    // parked arm falls through here after a successful reap. Without this
    // guard the tick would reach the unconditional `launch` below and start a
    // fresh runner for a paused or blocked build whose workspace was just
    // reaped. Every other path that reaches this line with a wait decision
    // already continued earlier.
    if (decision.kind === 'wait' && !publicationRecoveryDue && !orphanRecoveryDue) return
    // A held conflicted node with no workspace: the start its conflict visit
    // could not finish (#1471). The slot gate above already returned for a
    // node that does not hold its slot.
    if (conflictDue && facts.workspace === null) {
      if (!record.branch) return
      try {
        const started = await this.startNodeConflictRunner(
          record,
          await history(),
          report,
          launched,
          {
            repo: this.deps.checkout ?? this.deps.repo,
            baseBranch: state.baseBranch ?? record.branch,
            branch: record.branch,
          },
          { admitted: true },
        )
        if (started === 'kicked' || started === 'scheduled') report.swept += 1
      } catch (error) {
        rethrowAuthorityLapse(error)
        if (await this.holdForMissingAccounts(error)) return
        const message =
          error instanceof Error || isForgeFailure(error) ? error.message : String(error)
        if (!(await this.raiseNodeRefusal(record.slug, message))) throw error
      }
      return
    }
    if (
      facts.workspace === null &&
      this.deps.workspaces.recovery !== undefined &&
      (await history()).workspaceGenerations > 0
    ) {
      const kicked = await this.ensureProvisionContinuation(record, await history(), 'launch')
      if (kicked === 'kicked') {
        report.provisioning += 1
        report.swept += 1
        return
      }
      if (kicked === 'budget-wait') report.provisioningDeferred += 1
      // In-flight or foreign-live: whoever owns the marker completes the
      // boundaries and the launch; this tick performs neither. A budget wait
      // leaves both to a later invocation.
      return
    }
    try {
      const result = await this.launch(record.slug, launched, report)
      if (result === 'scheduled') report.swept += 1
    } catch (error) {
      rethrowAuthorityLapse(error)
      // Launchers normally record provider failures themselves. Preserve
      // durable attention if orphan cleanup fails before that boundary,
      // without counting an already-recorded failure twice.
      if (orphanRecoveryDue && open !== null) {
        const current = (await readBuildFacts(this.store, record.slug)).value
        if (current.infrastructureCount === facts.infrastructureCount)
          await this.recordInfrastructureFailure(record.slug, current, {
            provider: open.provider,
            workspaceRef: open.ref,
            operation: 'start',
            error,
            cleanupPending: false,
          })
      }
      throw error
    }
  }

  /** Retry a fixed batch under the same repository ownership as intake.
   * No provider calls for parked deadlines; no history or orphan scans. */
  private async recoverTicketPreparations(
    report: TickReport,
    launched: Set<string>,
    paused: boolean,
    opts: TickOpts,
  ): Promise<void> {
    const attempts = Object.values(this.store.repositoryFacts().preparation)
    // Read the clock only when an attempt needs scheduling.
    const now = attempts.length ? this.deps.clock().getTime() : 0
    const pending = attempts
      .filter(
        (attempt) =>
          // The early stage resumed it this tick.
          !this.tickResumedAttempts.has(attempt.attempt) &&
          // A deadline stamp not yet passed belongs to an invocation still
          // running (or a skewed clock): a later pass decides it.
          !(this.interruptedByDeadline(attempt) && Date.parse(attempt.workDeadlineAt!) > now) &&
          (!attempt.retryAt || Date.parse(attempt.retryAt) <= now),
      )
      .sort(
        (a, b) =>
          Date.parse(a.retryAt ?? '1970-01-01T00:00:00.000Z') -
            Date.parse(b.retryAt ?? '1970-01-01T00:00:00.000Z') ||
          a.attempt.localeCompare(b.attempt),
      )
      .slice(0, 8)
    const failures: unknown[] = []
    for (const attempt of pending) {
      if (!this.passItem(opts)) break
      try {
        if (this.interruptedByDeadline(attempt))
          await this.resumeCarriedPreparation(attempt, report, launched, this.tickPaused)
        else await this.recoverTicketPreparation(attempt)
      } catch (error) {
        rethrowAuthorityLapse(error)
        failures.push(error)
      }
      if (!this.budgetSpent(this.tickOpts)) this.pass.finish()
      await this.pollMidPassWakes()
    }
    void paused
    for (const error of failures) {
      report.janitorFailed += 1
      report.janitorDiagnostics.push(String(error))
    }
  }

  private async preparationResolved(
    attempt: TicketPreparation,
    outcome: 'lost-claim' | 'handed-back' | 'bounced' | 'owned' | 'abandoned',
    reason?: string,
  ): Promise<void> {
    await this.store.appendRepo(this.deps.repo, {
      actor: DISPATCHER,
      type: 'ticket-preparation.resolved',
      payload: {
        attempt: attempt.attempt,
        ticket: attempt.ticket,
        outcome,
        ...(reason ? { reason: reason.slice(0, 4000) } : {}),
        ...(outcome === 'abandoned' ? { claimed: attempt.claimed } : {}),
      },
    })
  }

  /** Durably abandon an attempt, then queue its one operator diagnostic for
   * this tick. No line exists unless the resolution was appended. */
  private async abandonPreparation(attempt: TicketPreparation, reason: string): Promise<void> {
    const recorded = reason.slice(0, 4000)
    await this.preparationResolved(attempt, 'abandoned', recorded)
    this.tickAbandonments.push(abandonedPreparationDiagnostic(attempt, recorded))
  }

  /** Whether the build at `slug` was created for this attempt's ticket. */
  private async preparationOwns(attempt: TicketPreparation, record: BuildRecord): Promise<boolean> {
    const created = (await this.store.buildFacts(record.slug)).created
    return (
      record.repo === this.deps.repo &&
      record.ticket?.source === attempt.ticket.source &&
      record.ticket?.id === attempt.ticket.id &&
      created?.payload.repo === this.deps.repo &&
      created.payload.ticket?.source === attempt.ticket.source &&
      created.payload.ticket?.id === attempt.ticket.id
    )
  }

  /** The builds that can answer an attempt's creation: at most two point
   * reads at its proposed slug and the slug its own key derives. */
  private async creationCandidates(
    attempt: TicketPreparation,
    slug: string,
  ): Promise<BuildRecord[]> {
    const candidates = attempt.creationKey
      ? [slug, creationBuildSlug(this.deps.repo, slug, attempt.creationKey)]
      : [slug]
    const found: BuildRecord[] = []
    for (const candidate of candidates) {
      const record = await this.store.getBuild(candidate)
      if (record) found.push(record)
    }
    return found
  }

  /** A create the work deadline cut after it may have committed: the one
   * build this attempt owns, read back under the teardown scope, or
   * undefined when that cannot be confirmed (preparation recovery then
   * decides, as for any rejected create). */
  private async cutCreation(
    attempt: TicketPreparation,
    slug: string,
  ): Promise<BuildRecord | undefined> {
    try {
      return await this.scoped(async () => {
        const found = await this.creationCandidates(attempt, slug)
        if (found.length !== 1) return undefined
        return (await this.preparationOwns(attempt, found[0]!)) ? found[0] : undefined
      })
    } catch (error) {
      rethrowAuthorityLapse(error)
      return undefined
    }
  }

  /** Whether an attempt's selected creation committed: the one build it
   * owns, `absent` when no build answers it (or it selected no slug), or
   * `abandoned` once an ambiguous, conflicting or unprovable outcome was
   * durably abandoned. */
  private async creationReadback(
    attempt: TicketPreparation,
  ): Promise<{ owned: BuildRecord } | 'absent' | 'abandoned'> {
    // A rejected create can have committed. Unavailable or conflicting readback
    // is never absence and must not authorize a ticket transition. A keyed
    // attempt's build is at its proposed slug (exact-slug store) or the slug
    // its own key derives (allocating store): at most two point reads, and
    // never another attempt's build.
    if (!attempt.slug) return 'absent'
    const found = await this.creationCandidates(attempt, attempt.slug)
    if (found.length > 1) {
      await this.abandonPreparation(
        attempt,
        `Ambiguous creation identity: builds at ${found.map((record) => record.slug).join(' and ')} both answer this attempt; ticket unchanged. Inspect ownership before manually retrying. Original failure: ${attempt.error ?? 'unknown'}`,
      )
      return 'abandoned'
    }
    const [record] = found
    if (record) {
      if (!(await this.preparationOwns(attempt, record))) {
        await this.abandonPreparation(
          attempt,
          `Conflicting build ownership at ${record.slug}; ticket unchanged. Inspect ownership before manually retrying. Original failure: ${attempt.error ?? 'unknown'}`,
        )
        return 'abandoned'
      }
      return { owned: record }
    }
    // Absence is evidence only where the creation slug is known: an
    // allocating store may have committed an unkeyed create under a slug
    // no point read can find, and enumerating builds is never a fallback.
    if (!attempt.creationKey && (await this.store.buildCreationIdentity?.()) !== undefined) {
      await this.abandonPreparation(
        attempt,
        `Creation outcome unknown: the build store allocates canonical slugs and this attempt recorded no creation key, so a build created under an unrecorded slug cannot be ruled out; ticket unchanged. Inspect the repository's builds for ticket ${attempt.ticket.id} before manually retrying. Original failure: ${attempt.error ?? 'unknown'}`,
      )
      return 'abandoned'
    }
    return 'absent'
  }

  /** `dispatchCapacity` with every outstanding admitted preparation holding
   * its slot (#1431). A carried attempt was admitted when its `intended` was
   * written and finishes without re-measuring capacity, so until it resolves
   * no later admission (intake, start requests, parked or node slot
   * admission) may spend its slot, however many passes its resume takes.
   * In memory over the tick's repository facts: no read. */
  private measureCapacity(
    ...args: Parameters<typeof dispatchCapacity>
  ): ReturnType<typeof dispatchCapacity> {
    const capacity = dispatchCapacity(...args)
    const reserved = this.reservedPreparations()
    return reserved === 0 ? capacity : { ...capacity, occupied: capacity.occupied + reserved }
  }

  /** Unresolved ticket preparations a bounded pass admitted and its work
   * deadline interrupted (or deferred), each holding one slot until it
   * resolves. A node ticket's attempt reserves too, at most until its next
   * resume: the attempt does not record the ticket's kind. */
  private reservedPreparations(): number {
    let reserved = 0
    for (const attempt of Object.values(this.store.repositoryFacts().preparation))
      if (this.interruptedByDeadline(attempt)) reserved++
    return reserved
  }

  /** Whether the work deadline of the invocation that wrote this attempt
   * interrupted it (#1431): stamped by a bounded pass, that deadline passed,
   * and no failure or bounce was recorded. Such an attempt resumes; it is
   * never handed back. */
  private interruptedByDeadline(attempt: TicketPreparation): boolean {
    return (
      attempt.workDeadlineAt !== undefined &&
      attempt.stage === undefined &&
      attempt.handback === undefined
    )
  }

  /**
   * Continue one carried ticket preparation (#1431) from its last durable
   * boundary: the claim, the claim confirmation, or the creation readback.
   * Admission was decided when its `intended` was written, so nothing here
   * re-measures capacity. Never hands a ticket back for the interruption;
   * a resumed preparation that fails for real takes the ordinary failure
   * path, and one the deadline cuts again is carried again under the same
   * attempt. Reads: one `tickets.get`, plus the existing creation readback
   * when a slug was selected and a target node's facts for a node child.
   */
  private async resumeCarriedPreparation(
    held: TicketPreparation,
    report: TickReport,
    launched: Set<string>,
    paused: boolean,
  ): Promise<'done' | 'waiting' | 'failed'> {
    // Nothing claims while the repository is paused; the entry waits.
    if (paused) return 'waiting'
    const attempt: TicketPreparation = structuredClone(held)
    // A selected bounce is a real outcome: finish it.
    if (attempt.handback !== undefined) {
      await this.recoverTicketPreparation(attempt)
      return 'done'
    }
    const readback = await this.creationReadback(attempt)
    if (readback === 'abandoned') return 'done'
    if (readback !== 'absent') {
      await this.preparationResolved(attempt, 'owned')
      await this.settleResumedStart(attempt, { outcome: 'started', slug: readback.owned.slug })
      return this.serviceCarriedStart(
        readback.owned,
        { step: 'provision' },
        report,
        launched,
        paused,
      )
    }
    const ref = resolveTicketRef(
      this.store.repositoryFacts().ticketMigrations,
      attempt.ticket,
      this.deps.tickets.name,
      attempt.slug ?? attempt.attempt,
    )
    const ticket = await this.deps.tickets.get(ref.id)
    if (!ticket) {
      await this.abandonPreparation(attempt, 'Ticket no longer exists; ticket unchanged.')
      return 'done'
    }
    if (ticket.state === undefined) {
      await this.abandonPreparation(
        attempt,
        'Ticket state is unavailable; ticket unchanged. Inspect the provider record before manually retrying.',
      )
      return 'done'
    }
    const is = (state: string) => ticket.state!.toLowerCase() === state.toLowerCase()
    if (!attempt.claimed) {
      if (is(attempt.readyState)) {
        // Still Ready: no claim applied. A ticket that no longer qualifies
        // is released with no tracker write, and intake re-evaluates it. A
        // start request is honored whatever intake says (#1460).
        if (!this.tickAcceptsNewWork && this.pendingStartFor(attempt) === undefined) {
          await this.preparationResolved(
            attempt,
            'lost-claim',
            'intake turned off before its carried claim',
          )
          return 'done'
        }
        if (ticket.blockersResolved === false) {
          await this.preparationResolved(
            attempt,
            'lost-claim',
            'unresolved blockers before its carried claim',
          )
          return 'done'
        }
      } else if (attempt.claimDeferred) {
        // No claim call was ever made: the ticket is not ours.
        await this.preparationResolved(
          attempt,
          'lost-claim',
          `ticket left ${attempt.readyState} (${ticket.state}) before its carried claim`,
        )
        return 'done'
      } else if (is(attempt.claimedState)) {
        // The claim applied but its confirmation was cut.
        await this.store.appendRepo(this.deps.repo, {
          actor: DISPATCHER,
          type: 'ticket-preparation.claimed',
          payload: { attempt: attempt.attempt, ticket: attempt.ticket },
        })
        attempt.claimed = true
      } else {
        await this.abandonPreparation(
          attempt,
          `Claim outcome uncertain: the claim request did not confirm and the provider may have applied it; ticket observed in state ${ticket.state}; ticket unchanged. Inspect ownership before manually retrying. Original failure: ${attempt.error ?? 'unknown'}`,
        )
        return 'done'
      }
    } else if (!is(attempt.claimedState)) {
      await this.abandonPreparation(
        attempt,
        `Confirmed claim but ticket externally changed to state ${ticket.state}; ticket unchanged. Inspect ownership before manually retrying. Original failure: ${attempt.error ?? 'unknown'}`,
      )
      return 'done'
    }
    const target = await this.resolveNodeTarget(ticket, {
      listed: new Set(),
      foreign: new Map(),
      generation: ++this.foreignScanGeneration,
    })
    if (typeof target === 'string') {
      if (!attempt.claimed) {
        await this.preparationResolved(attempt, 'lost-claim', target)
        return 'done'
      }
      return this.failPreparation(attempt, 'target', new Error(target))
    }
    if (!attempt.claimed && attempt.claimDeferred) {
      // The claim-started boundary: from here on the claim may have applied,
      // so recovery confirms it from the ticket's state rather than
      // releasing the ticket. Nothing has reached the tracker yet.
      try {
        await this.appendIntended(attempt)
      } catch (error) {
        rethrowAuthorityLapse(error)
        if (!this.budgetSpent(this.tickOpts)) throw error
        await this.notePreparationCarry(
          attempt.attempt,
          attempt.ticket,
          'the work deadline cut its preparation (claim)',
        ).catch(() => {})
        this.pass.carryTicket(attempt.ticket.id)
        this.pass.carry(1)
        return 'waiting'
      }
    }
    // The level admission decided (a start request's own level included),
    // recorded with the attempt. An attempt without one is re-derived as
    // intake derives an ordinary claim's: an optimization attempt's node
    // priority, else the ticket's.
    const level =
      attempt.level ??
      (await this.attemptClaimTiers([ticket])).get(ticket.ref.id) ??
      (this.deps.tickets.priority ? ticketPriority(ticket) : 'normal')
    let decided: TargetedOutcome | undefined
    const outcome = await this.prepareTicket({
      ticket,
      attempt,
      target,
      level,
      report,
      launched,
      settle: (reported) => {
        decided = reported
      },
      resume: true,
    })
    // A journaled start admission's request settles with its preparation's
    // decision (#1460); a released attempt leaves it pending for admission.
    if (decided !== undefined) await this.settleResumedStart(attempt, decided)
    return outcome === 'started' || outcome === 'left' || outcome === 'blocked' ? 'done' : 'waiting'
  }

  /** The pending start request naming an attempt's ticket, if any. In memory. */
  private pendingStartFor(attempt: TicketPreparation): PendingTicketStart | undefined {
    return this.store.repositoryFacts().ticketStarts.pending[ticketStartKey(attempt.ticket)]
  }

  /** Settle the pending start request a resumed preparation answers (#1460):
   * the build it created is that request's claim, as the lookup's own rule
   * reads it. Nothing when no request names the ticket. */
  private async settleResumedStart(
    attempt: TicketPreparation,
    decided: TargetedOutcome,
  ): Promise<void> {
    const request = this.pendingStartFor(attempt)
    if (request === undefined) return
    const { outcome, ...extra } = decided
    await this.settleStartRequest(request, outcome, extra)
  }

  private async recoverTicketPreparation(attempt: TicketPreparation): Promise<void> {
    try {
      const readback = await this.creationReadback(attempt)
      if (readback === 'abandoned') return
      if (readback !== 'absent') return await this.preparationResolved(attempt, 'owned')
      // A committed `ticket.handed-back` whose acknowledgement or resolution
      // was lost means the hand-back already happened, and a watcher may have
      // moved the ticket since. Resolve without touching the ticket.
      const handback = attempt.handback ?? attempt.readyState
      await this.store.refreshJournal()
      if (this.store.repositoryFacts().preparation[attempt.attempt]?.reported)
        return await this.preparationResolved(
          attempt,
          handback === attempt.readyState ? 'handed-back' : 'bounced',
        )
      const ref = resolveTicketRef(
        this.store.repositoryFacts().ticketMigrations,
        attempt.ticket,
        this.deps.tickets.name,
        attempt.slug ?? attempt.attempt,
      )
      const ticket = await this.deps.tickets.get(ref.id)
      if (!ticket)
        return await this.abandonPreparation(attempt, 'Ticket no longer exists; ticket unchanged.')
      if (ticket.state === undefined)
        return await this.abandonPreparation(
          attempt,
          'Ticket state is unavailable; ticket unchanged. Inspect the provider record before manually retrying.',
        )
      const state = (value: string) => value.toLowerCase()
      // Only a confirmed claim left Ready; an unconfirmed one that stayed
      // Ready was never handed back and gets no report.
      const reportHandback = async (): Promise<void> => {
        if (!attempt.claimed) return
        const ready = handback === attempt.readyState
        await this.reportPreparationHandback(attempt, {
          ticket: ref,
          attempt: attempt.attempt,
          cause: ready ? 'preparation-failed' : 'spec-bounce',
          state: handback,
          role: ready ? 'ready' : 'triage',
          ...(attempt.missing && attempt.missing.length > 0 ? { missing: attempt.missing } : {}),
        })
      }
      if (state(ticket.state) === state(handback)) {
        await reportHandback()
        await this.preparationResolved(
          attempt,
          handback === attempt.readyState ? 'handed-back' : 'bounced',
        )
        return
      }
      if (!attempt.claimed)
        return await this.abandonPreparation(
          attempt,
          `Claim outcome uncertain: the claim request did not confirm and the provider may have applied it; ticket observed in state ${ticket.state}; ticket unchanged. Inspect ownership before manually retrying. Original failure: ${attempt.error ?? 'unknown'}`,
        )
      if (state(ticket.state) !== state(attempt.claimedState))
        return await this.abandonPreparation(
          attempt,
          `Confirmed claim but ticket externally changed to state ${ticket.state}; ticket unchanged. Inspect ownership before manually retrying. Original failure: ${attempt.error ?? 'unknown'}`,
        )
      await this.deps.tickets.transition(ref.id, handback)
      this.ticketsMoved()
      await reportHandback()
      await this.preparationResolved(
        attempt,
        handback === attempt.readyState ? 'handed-back' : 'bounced',
      )
    } catch (error) {
      rethrowAuthorityLapse(error)
      const message = error instanceof Error ? error.message : String(error)
      try {
        await this.store.appendRepo(this.deps.repo, {
          actor: DISPATCHER,
          type: 'ticket-preparation.recovery-failed',
          payload: {
            attempt: attempt.attempt,
            ticket: attempt.ticket,
            claimed: attempt.claimed,
            handback: attempt.handback ?? attempt.readyState,
            ...(attempt.error ? { preparationError: attempt.error } : {}),
            error: message.slice(0, 4000) || 'unknown recovery failure',
            retryAt: new Date(this.deps.clock().getTime() + 30_000).toISOString(),
          },
        })
      } catch (diagnosticError) {
        throw new AggregateError(
          [error, diagnosticError],
          `ticket preparation recovery failed: ${message}; diagnostic append failed: ${String(diagnosticError)}`,
        )
      }
      throw new Error(
        `ticket preparation recovery failed: ${message}; original preparation failure: ${attempt.error ?? 'unfinished durable preparation'}`,
        { cause: error },
      )
    }
  }

  // ── e. Dispatch (SPEC §12, §6.3) ───────────────────────────────────────────

  private async dispatch(
    report: TickReport,
    launched: Set<string>,
    autoMergeUser: string | undefined,
    paused: boolean,
    opts: TickOpts = {},
    autoMergeSeedFact: AutoMergeDefaultFact | undefined = undefined,
    /** Operator start requests: admit exactly these tickets through every
     * gate below, without the ready listing or the scan checkpoint, and record
     * each ticket's outcome. The standing report fields are not published. */
    targeted?: TargetedDispatch,
  ): Promise<void> {
    const ordinaryIntake = targeted === undefined
    if (!this.claimGateOpen()) return
    const store = this.store
    const { tickets, config } = this.deps
    // A parked admission deferred this tick waits on higher-level claims:
    // list now, once per deferral key; an unchanged key waits for a scan that
    // is due on its own.
    let force = false
    let deferralBuilds: CapacityBuild[] | undefined
    if (!targeted && this.deferredAdmissions.size > 0) {
      deferralBuilds = await this.capacityBuilds(launched)
      const key = this.deferralKey(
        this.measureCapacity(deferralBuilds, config.capacity, this.deps.clock()).occupied,
      )
      if (key !== this.lastForcedDeferralKey) {
        force = true
        this.forcedDeferralKey = key
      }
    }
    const checkpoint = targeted ? undefined : await this.scanCheckpoint('admission', { force })
    if (checkpoint !== undefined && !checkpoint.due) return
    const settle = (ticket: Ticket, outcome: TargetedOutcome) =>
      targeted?.outcomes.set(ticket.ref.id, outcome)
    // Clear only standing measurement fields; action counters belong to this tick.
    if (!targeted) {
      report.queued = report.invalidTickets = report.dependencyBlocked = report.creationWithheld = 0
      report.ticketDiagnostics = []
      report.dependencyDiagnostics = []
      report.creationDiagnostics = []
    }
    // Capacity counts builds running work. An unfinished build holds its slot
    // even while blocked or paused; a finished build parked for its merge
    // decision holds none. Capacity is per repo (§16.1) — another repo's
    // builds never consume this repo's slots.
    // The checkpoint writes nothing, so a deferral capacity read is current.
    // Open-PR builds a measurement omitted as idle still count toward
    // backpressure; the merged list is new, so a measurement is never mutated.
    const capacityBuilds = await this.withOpenPrBuilds(
      targeted?.measured ?? deferralBuilds ?? (await this.capacityBuilds(launched)),
      launched,
      targeted !== undefined,
    )
    // A node awaiting verification, or a parked build that must run again,
    // reserves its slot ahead of claims of its own or a lower level until it
    // is admitted; this only ever lowers the claim budgets. A claim waits
    // only for parked work at its level or above (SPEC §12 "Slot admission
    // order"). Open-PR backpressure gates new high, normal and low claims
    // only: admission, the janitor, reconciles, landings and urgent claims
    // are untouched, and capacity accounting is unchanged. Engagement is a durable repository
    // fact recorded only on transitions, so hysteresis survives restarts.
    const engagement = this.store.repositoryFacts().openPrBackpressure
    const engaged = engagement !== undefined
    const backpressure = openPrBackpressure(
      capacityBuilds,
      openPrBackpressurePolicy(config.policy),
      engaged,
    )
    // Pending start requests reserve ahead of the ordinary claims they outrank.
    // Sampled with the requests themselves, so a start pass inside intake can
    // tell a reserved request from one filed since.
    const pendingStarts = this.store.repositoryFacts().ticketStarts.pending
    const startDemand = this.startClaims()
    const projection = this.measureCapacity(capacityBuilds, config.capacity, this.deps.clock(), {
      openPrs: { policy: config.policy, engaged },
      startRequests: startDemand,
    })
    const transition = backpressureTransition(
      backpressure,
      engaged,
      backpressure?.openPrs ?? openPrCount(capacityBuilds, engagement?.excludeHeld ?? false),
    )
    if (!targeted && transition && this.deps.holdsRepoAuthority?.() !== false) {
      await store.ensureRepo(this.deps.repo)
      await store.appendRepo(this.deps.repo, { actor: DISPATCHER, ...transition })
    }
    const nonUrgentPaused = backpressure?.active === true
    const adjust = { settled: this.parkedSettled, denied: this.slotWaiters }
    // Each level's claim budget; a claim spends every level's slot, and ready
    // tickets are visited highest level first.
    const budgets = Object.fromEntries(
      TICKET_PRIORITIES.map((level) => [level, intakeCapacity(projection, adjust, level)]),
    ) as Record<BuildPriority, number>
    const waiting = { urgent: 0, high: 0, normal: 0 }
    // A ready ticket with a pending non-manual start request is left to the
    // start pass of its tier, which claims requests oldest first ahead of
    // that level's ready tickets. In memory over the tick's repository facts.
    // The requests the budgets reserved for (`startClaims`): in a bounded
    // pass, those it can still honor, sampled with the demand.
    const bounded = this.passPlan !== undefined
    const reservedStarts = new Set(
      bounded
        ? this.honorableStarts().map(({ seq }) => seq)
        : Object.keys(startDemand).length > 0
          ? Object.values(pendingStarts).map(({ seq }) => seq)
          : [],
    )
    // A bounded pass leaves every start-requested ticket to admission, which
    // reads it in order under the journal budget (#1460); an unbounded pass's
    // start barrier keeps intake off unread manual requests.
    const requested = (ticket: Ticket): boolean => {
      const request = pendingStarts[ticketStartKey(ticket.ref)]
      return request !== undefined && (bounded || startTierOf(request) !== 'manual')
    }
    // Each ready ticket's claim tier: an optimization attempt claims at its
    // node's current build priority, any other ticket at its own priority
    // when the source stores one. Filled once the claimable set is known.
    let attemptTiers = new Map<string, BuildPriority>()
    const tierOf = (ticket: Ticket): BuildPriority =>
      attemptTiers.get(ticket.ref.id) ?? (tickets.priority ? ticketPriority(ticket) : 'normal')
    // A saturated claim counts as demand reserving ahead of lower-level
    // parked work: always at urgent; at high or normal only while work of a
    // lower level waits (a parked waiter or a start request), so the extra
    // preflight runs only where it can matter; never at low.
    const lowerWaiting = (level: BuildPriority): boolean => {
      const rank = priorityRank(level)
      const below = (entry: { priority?: BuildPriority }) =>
        priorityRank(entry.priority ?? 'normal') > rank
      return (
        (projection.waitingNodes ?? []).some(below) ||
        (projection.waitingBuilds ?? []).some(below) ||
        [...this.slotWaiters.values()].some((priority) => below({ priority })) ||
        START_TIERS.slice(START_TIERS.indexOf(level) + 1).some(
          (tier) => (projection.startRequests?.[tier] ?? 0) > 0,
        )
      )
    }
    const countsDemand = (level: BuildPriority): level is keyof typeof waiting =>
      level === 'urgent' || (level !== 'low' && lowerWaiting(level))
    const demandClaim = (ticket: Ticket) =>
      !targeted && ticket.kind !== 'node' && countsDemand(tierOf(ticket))
    // A targeted ticket's tier is its request's, never its ticket's priority.
    const startTier = (ticket: Ticket): StartTier => {
      const request = targeted?.requests.get(ticket.ref.id)
      return request === undefined ? 'manual' : startTierOf(request)
    }

    // The ready scan runs even at full capacity: `queued` is the operator's
    // standing queue-depth report and must stay honest exactly when the
    // dispatcher is saturated. Sources that keep a claimed ticket in the
    // ready state are deduped against the active builds embodying them.
    const journalBeforeReady = this.store.repositoryFacts().harvest
    const listing = targeted
      ? { tickets: targeted.tickets, diagnostics: [] as string[] }
      : await this.listReady()
    // Each listed ticket is looked up on its own (#1520); targeted admission
    // reuses the lookups that admitted its requests (see honorStartRequests).
    const activeTicketIds =
      targeted?.activeIds ?? (await this.activeTicketIdentities(listing.tickets))
    if (!(activeTicketIds instanceof Set)) {
      // No claim and no completed scan: the standing report stays as recorded.
      this.restoreScan(report)
      report.ticketDiagnostics.push(activeTicketIds.undecided)
      return
    }
    // A provider listing can race reservation and blocker filing. Preserve
    // the before/after union, refreshing once only when admission is possible.
    if (listing.tickets.length > 0) await this.store.refreshJournal()
    const journalAfterReady = this.store.repositoryFacts()
    if (!targeted && journalAfterReady.health?.cause === 'ready-scan-failed') {
      await this.sourceCondition(undefined, 'ready-scan')
    }
    const creationHolds = new Map(
      harvestCreationsFromStates(journalBeforeReady, journalAfterReady.harvest).map((creation) => [
        creation.creationKey.toLowerCase(),
        creation,
      ]),
    )
    const attemptHolds = await this.optimizationCreationHolds()
    const eligible = listing.tickets.filter(
      (ticket) =>
        !activeTicketIds.has(`${ticket.ref.source}:${ticket.ref.id}`) &&
        !this.preparing(ticket.ref.source, ticket.ref.id),
    )
    // By level, urgent first, each level in source order (stable). Every gate
    // below is unchanged; a source without the priority capability is all
    // normal.
    // A ticket whose labels select two profiles is never claimed (SPEC §9).
    const conflicts = this.profileConflicts(eligible)
    // Conflicts and their diagnostics are produced in the same order.
    for (const [index, ticket] of [...conflicts.tickets].entries())
      settle(ticket, { outcome: 'invalid', detail: conflicts.diagnostics[index]! })
    const claimable = eligible.filter((ticket) => !conflicts.tickets.has(ticket))
    if (!targeted) attemptTiers = await this.attemptClaimTiers(claimable)
    // A targeted pass keeps its tier-then-request order.
    const toStarts = targeted ? [] : claimable.filter(requested)
    const ready = targeted
      ? claimable
      : byPriorityBy(
          claimable.filter((ticket) => !requested(ticket)),
          tierOf,
        )
    report.invalidTickets += listing.diagnostics.length + conflicts.diagnostics.length
    report.ticketDiagnostics.push(...listing.diagnostics, ...conflicts.diagnostics)
    if (!targeted && nonUrgentPaused)
      report.ticketDiagnostics.push(backpressureExplanation(backpressure))
    report.queued = ready.length + toStarts.length
    const withheld = new Set<string>()
    for (const ticket of ready) {
      if (ticket.creationKey === undefined) continue
      const key = ticket.creationKey.toLowerCase()
      const attempt = attemptHolds.failure ?? attemptHolds.holds.get(key)
      if (attempt !== undefined) {
        withheld.add(ticket.ref.id)
        report.creationWithheld += 1
        report.creationDiagnostics.push(
          typeof attempt === 'string'
            ? `ticket ${ticket.ref.id}: creation withheld — ${attempt}`
            : `ticket ${ticket.ref.id}: creation withheld — optimization node ${attempt.node}, ` +
                `proposal request ${attempt.request} has not recorded its attempts`,
        )
        continue
      }
      const creation = creationHolds.get(key)
      if (creation === undefined) continue
      withheld.add(ticket.ref.id)
      report.creationWithheld += 1
      report.creationDiagnostics.push(
        `ticket ${ticket.ref.id}: creation withheld — Harvest run ${creation.run}, ` +
          `proposal ${creation.proposalKey}, reservation repo seq ${creation.reservationSeq} ` +
          'has not reached a safe post-create listing boundary',
      )
    }
    // This stage creates a build and launches it in one step, so it is also a
    // way to attach a runner to a queued build. A pause-all turns intake off,
    // so in practice this stage does not run while paused; it becomes reachable
    // only if an operator toggles intake back on without resuming, or if the
    // intake write failed after the pause write landed. The ready scan above
    // still runs either way, so the standing queue-depth report stays honest —
    // this only declines to claim a ticket into a build that would immediately
    // sit held.
    // Saturated, a demand-counting ticket still runs the preflight: it claims
    // its level's budget, or counts as demand waiting for a slot.
    const demandReady = ready.some((ticket) => demandClaim(ticket) && !withheld.has(ticket.ref.id))
    const noBudget = targeted
      ? ready.every((ticket) => targeted.budgets[startTier(ticket)] <= 0)
      : !demandReady &&
        ready.every((ticket) => withheld.has(ticket.ref.id) || budgets[tierOf(ticket)] <= 0)
    if (
      paused ||
      (!targeted &&
        nonUrgentPaused &&
        !ready.some((ticket) => tierOf(ticket) === 'urgent' && !withheld.has(ticket.ref.id))) ||
      (noBudget &&
        !ready.some(
          (ticket) =>
            (targeted || !nonUrgentPaused || tierOf(ticket) === 'urgent') &&
            (ticket.kind === 'node' ||
              (ticket.target !== undefined && (ticket.blockedBy?.length ?? 0) > 0)),
        ))
    ) {
      if (checkpoint === undefined) return
      await this.sourceCondition(undefined, 'ready-scan')
      // A bounded intake stops claiming before the work deadline so its due
      // scan completes (#1460): the scan is gated on the work deadline.
      if (!this.outOfBudget(this.passPlan !== undefined ? this.tickOpts : opts)) {
        await this.completeScan(checkpoint, report)
        // No ticket can claim or count as demand: this scan decided claims
        // at every level.
        if (!paused) this.claimsEvaluated = true
      }
      return
    }
    // One dependency-node cache per scan: blockers are commonly shared across
    // the ready set. Never reuse ticket or dependency objects between scans.
    const rejectedState = this.rejectedState()
    const nodes = new Map<string, DependencyNode>(
      listing.tickets.map((ticket) => [
        ticket.ref.id,
        markRejected(
          {
            id: ticket.ref.id,
            exists: true,
            resolved: ticket.resolved,
            ...(ticket.state !== undefined ? { state: ticket.state } : {}),
            blockedBy: [...(ticket.blockedBy ?? [])],
          },
          rejectedState,
        ),
      ]),
    )

    // Finish read-only evaluation before any intake claim: a later source
    // failure must leave the entire ready set unclaimed. Publish dependency
    // diagnostics only after the complete preflight succeeds.
    let scanSuccessful = true
    // Identity: a deferred or settled node still means nodes exist.
    const hasNodes =
      (await this.store.getRepoReadiness(this.deps.repo)).everNode ||
      ready.some((ticket) => ticket.kind === 'node')
    let presence: PresenceInputs | undefined
    const migrations = this.store.repositoryFacts().ticketMigrations
    const normalizeTicket = historicalTicketIdentity(migrations, this.deps.tickets.name)
    // A blocker's build can satisfy a dependency, so a deferred one is
    // absent, as the filtered listing left it.
    const dependencyListing = (entries: { record: BuildRecord; digest: BuildDigest }[]) =>
      this.compatibleBlockers(entries, ready, normalizeTicket)
    const related = this.claimRelatedEntries()
    let treeEntries: { record: BuildRecord; digest: BuildDigest }[] = []
    const builtTickets = hasNodes ? new Set<string>() : undefined
    const loadRelated = async (ids: Iterable<string>, refresh = false) => {
      const listed = await related(ids, refresh)
      const tree = this.boundedListings
        ? await dependencyListing(listed)
        : { entries: listed, decidable: () => true }
      treeEntries = tree.entries
      builtTickets?.clear()
      for (const { record, digest } of treeEntries)
        if (record.ticket && tree.decidable(record.slug, digest))
          builtTickets?.add(normalizeTicket(record.ticket, record.slug))
      if (presence) presence.entries = treeEntries
    }
    if (hasNodes)
      await loadRelated(
        ready.flatMap((ticket) => [
          ...(ticket.blockedBy ?? []),
          ...(ticket.target ? [ticket.target] : []),
        ]),
      )
    const needsPresence = (candidate: Ticket) =>
      (candidate.blockedBy ?? []).some((id) => {
        const build = blockerBuild(treeEntries, candidate.ref.source, id, normalizeTicket)
        return (
          id !== candidate.ref.id &&
          build !== undefined &&
          typeof build !== 'string' &&
          build.digest.terminal !== 'aborted' &&
          (build.digest.kind !== 'node' || build.digest.mergedSha !== undefined)
        )
      })
    const destinationHeads = new Map<string, PresenceObservation>()
    const demands: {
      slug: string
      request: EventPayload<'node.restack-requested'>
    }[] = []
    const verdicts = new Map<string, DependencyVerdict>()
    const failed = new Set<string>()
    const targetBlocked = new Set<string>()
    const preflightTargets = new Map<string, string>()
    const generation = ++this.foreignScanGeneration
    for (const [id, entry] of this.foreignBranchCache)
      if (entry.scan < generation - 1) this.foreignBranchCache.delete(id)
    const targetScan: TargetScan = {
      listed: new Set(listing.tickets.map((ticket) => ticket.ref.id)),
      foreign: new Map(),
      generation,
    }
    for (const ticket of ready) {
      if (this.outOfBudget(opts)) return
      if (withheld.has(ticket.ref.id)) continue
      let target: Awaited<ReturnType<Dispatcher['resolveNodeTarget']>>
      try {
        target = await this.resolveNodeTarget(ticket, targetScan)
      } catch (error) {
        if (error instanceof TicketSourceRateLimitError) {
          await this.sourceFailure(error, 'dependency-check')
        }
        throw error
      }
      if (typeof target === 'string') {
        targetBlocked.add(ticket.ref.id)
        report.dependencyBlocked += 1
        report.dependencyDiagnostics.push(`ticket ${ticket.ref.id}: ${target}`)
        settle(ticket, { outcome: 'blocked', detail: target })
        continue
      }
      preflightTargets.set(ticket.ref.id, JSON.stringify(target))
      if (this.outOfBudget(opts)) return
      // The listing fact cannot see role names, so a configured rejected role
      // takes the batched dependency read instead of trusting it.
      if (
        (!hasNodes && rejectedState === undefined && ticket.blockersResolved === true) ||
        (ticket.blockedBy ?? []).length === 0
      )
        continue
      let verdict: DependencyVerdict
      try {
        if (
          !(await this.loadDependencyGraph(
            ticket,
            nodes,
            opts,
            builtTickets,
            hasNodes ? loadRelated : undefined,
          ))
        )
          return
        if (hasNodes) {
          if (!presence && needsPresence(ticket)) {
            await this.recoverNodeContributions()
            await loadRelated([], true)
            const entries = treeEntries
            const destinations: string[] = []
            for (const candidate of ready) {
              if (
                !needsPresence(candidate) ||
                withheld.has(candidate.ref.id) ||
                candidate.target === undefined
              )
                continue
              const node = blockerBuild(
                entries,
                candidate.ref.source,
                candidate.target,
                normalizeTicket,
              )
              // A destination's state is read and decided from.
              if (
                node &&
                typeof node !== 'string' &&
                node.digest.kind === 'node' &&
                !(this.boundedListings && (await this.checkCompatibility(node)))
              )
                destinations.push(node.record.slug)
            }
            presence = {
              entries,
              ...(await presenceAncestry(this.store, destinations)),
              landings: [],
              landingSource: storeLandingSource(this.store, this.deps.repo),
            }
          }
          const inputs = presence ?? {
            entries: treeEntries,
            states: new Map(),
            aliases: new Map(),
            landings: [],
          }
          verdict = await this.presenceVerdict(
            ticket,
            target,
            nodes,
            inputs,
            demands,
            destinationHeads,
          )
        } else verdict = analyzeDependencies(ticket.ref.id, ticket.blockedBy ?? [], nodes)
      } catch (error) {
        if (error instanceof TicketSourceRateLimitError) {
          await this.sourceFailure(error, 'dependency-check')
          throw error
        }
        scanSuccessful = false
        failed.add(ticket.ref.id)
        report.dependencyCheckFailed += 1
        report.dependencyDiagnostics.push(
          `ticket ${ticket.ref.id}: dependency check failed — ${error instanceof Error || isForgeFailure(error) ? error.message : String(error)}`,
        )
        continue
      }
      verdicts.set(ticket.ref.id, verdict)
    }
    await this.recordDestinationPresence(destinationHeads)
    if (this.outOfBudget(opts)) return
    if (failed.size === 0) {
      await this.sourceCondition(undefined, 'dependency-check')
      for (const { slug, request } of demands) {
        if (this.outOfBudget(opts)) return
        const current = (await this.store.buildFacts(slug)).state
        const pending = Object.values(current.nodeRestack?.requests ?? {})
        if (
          current.baseBranch !== request.branch ||
          pending.some(
            (old) =>
              old.reason === 'presence' &&
              old.branch === request.branch &&
              old.dependent?.source === request.dependent?.source &&
              old.dependent?.id === request.dependent?.id &&
              (request.identities ?? []).every((id) => old.identities?.includes(id)),
          )
        )
          continue
        await this.store.appendIfCurrent(slug, current.lastSeq, {
          actor: DISPATCHER,
          type: 'node.restack-requested',
          payload: request,
        })
      }
    }
    for (const [id, verdict] of verdicts) {
      if (verdict.unresolved.length > 0) {
        report.dependencyBlocked += 1
        report.dependencyDiagnostics.push(...verdict.diagnostics)
        targeted?.outcomes.set(id, {
          outcome: 'blocked',
          detail:
            verdict.diagnostics.join('; ') ||
            `unresolved blockers: ${verdict.unresolved.join(', ')}`,
        })
      }
    }
    let claimLoopCompleted = true
    for (const ticket of ready) {
      if (
        ordinaryIntake
          ? !this.placeGate(opts) ||
            !this.claimsCanRun({ acceptNewWork: this.tickAcceptsNewWork }, this.tickPaused)
          : this.outOfBudget(opts)
      ) {
        claimLoopCompleted = false
        break
      }
      targeted?.reached?.add(ticket.ref.id)
      const level = tierOf(ticket)
      // Before this level's first ready ticket, its own and every higher late
      // start tier claims its pending requests (SPEC §12 "Slot admission
      // order"). A request it settles without starting frees its reservation.
      const startTiers = targeted
        ? []
        : LATE_START_TIERS.filter(
            (tier) =>
              !this.lateStartTiersHonored.has(tier) &&
              priorityRank(tier as BuildPriority) <= priorityRank(level),
          )
      if (startTiers.length > 0) {
        const pass = await this.honorStartRequests(
          report,
          launched,
          autoMergeUser,
          this.passPlan !== undefined ? this.tickPaused : paused,
          opts,
          startTiers,
        )
        const listed = new Set(toStarts.map(({ ref }) => `${ref.source}:${ref.id}`))
        for (const decision of pass.settled) {
          if (decision.started && listed.has(decision.ticket)) report.queued -= 1
          // A reserved request frees its reservation, which a start then
          // occupies; one the budgets never reserved occupies a slot of every
          // level when it starts.
          const reserved = reservedStarts.has(decision.seq)
          for (const entry of TICKET_PRIORITIES) {
            const covered = priorityRank(entry) >= priorityRank(decision.tier as BuildPriority)
            if (reserved && covered && !decision.started) budgets[entry] += 1
            if (!reserved && decision.started) budgets[entry] -= 1
          }
        }
        // A journaled admission holds its slot until its resume settles the
        // request next pass: like a start, it occupies the reservation it
        // had, or a slot of every level when it had none.
        for (const decision of pass.journaled)
          if (!reservedStarts.has(decision.seq))
            for (const entry of TICKET_PRIORITIES) budgets[entry] -= 1
        if (
          this.outOfBudget(opts) ||
          (ordinaryIntake &&
            !this.claimsCanRun({ acceptNewWork: this.tickAcceptsNewWork }, this.tickPaused))
        ) {
          claimLoopCompleted = false
          break
        }
      }
      if (!targeted && nonUrgentPaused && tierOf(ticket) !== 'urgent') continue
      // Start requests this tick cannot read stay ahead of ready tickets at
      // their tier and below until a later scan. A node ticket's claim takes
      // no slot.
      if (!targeted && ticket.kind !== 'node' && this.admissionBarred('claim', level)) continue
      const demand = demandClaim(ticket)
      const budget = targeted ? targeted.budgets[startTier(ticket)] : budgets[level]
      if (ticket.kind !== 'node' && budget <= 0 && !demand) continue
      if (withheld.has(ticket.ref.id)) continue
      if (failed.has(ticket.ref.id) || targetBlocked.has(ticket.ref.id)) continue
      if ((verdicts.get(ticket.ref.id)?.unresolved.length ?? 0) > 0) continue
      // A ticket that passed every gate but capacity is demand that
      // lower-level parked work yields to until the next admission scan.
      if (ticket.kind !== 'node' && budget <= 0) {
        if (countsDemand(level)) waiting[level] += 1
        continue
      }

      const target = await this.resolveNodeTarget(ticket, targetScan)
      if (typeof target === 'string') {
        report.dependencyBlocked += 1
        report.dependencyDiagnostics.push(`ticket ${ticket.ref.id}: ${target}`)
        settle(ticket, { outcome: 'blocked', detail: target })
        continue
      }
      if (hasNodes && preflightTargets.get(ticket.ref.id) !== JSON.stringify(target)) {
        report.dependencyBlocked += 1
        report.dependencyDiagnostics.push(
          `ticket ${ticket.ref.id}: target changed after dependency preflight`,
        )
        continue
      }
      if (hasNodes) {
        const branch = target?.branch ?? config.baseBranch
        const destination = target?.target.build ?? `root:${branch}`
        const observed = destinationHeads.get(destination)
        if (
          observed &&
          (!this.deps.forge.remoteBranchSha ||
            (await this.deps.forge.remoteBranchSha(branch)) !== observed.head)
        ) {
          report.dependencyBlocked += 1
          report.dependencyDiagnostics.push(
            `ticket ${ticket.ref.id}: destination ${destination} (${branch}) moved after dependency preflight; waiting for fresh presence evidence`,
          )
          continue
        }
      }
      const attempt: TicketPreparation = {
        attempt: this.deps.ids('prep'),
        ticket: ticket.ref,
        readyState: config.tickets.readyState,
        claimedState: ticketLifecycle(config.tickets).doing,
        claimed: false,
      }
      await store.ensureRepo(this.deps.repo)
      // A lapsed run leaves the ticket Ready for whoever holds the repository.
      if (this.deps.holdsRepoAuthority?.() === false) {
        claimLoopCompleted = false
        break
      }
      // Cancellation and a priority change are checked again before claiming.
      if (targeted && !(await this.startStillPending(targeted, ticket))) continue
      // A bounded pass does not start a preparation it cannot finish before
      // its work deadline (#1431), or, for admission's start claims, before
      // intake's reserve (#1460). The admission is journaled and the next
      // invocation prepares it first; a start request's admission likewise,
      // its request settling when the resumed preparation decides. Time only
      // shrinks: intake stops claiming; each further start claim is one
      // append, never a preparation.
      if (this.preparationWontFit(opts, targeted)) {
        claimLoopCompleted = false
        attempt.level = this.claimedLevel(ticket, startTier(ticket), tierOf)
        if (targeted) {
          if (await this.deferPreparation(attempt)) {
            if (ticket.kind !== 'node') {
              targeted.budgets[startTier(ticket)] -= 1
              targeted.journaled?.add(ticket.ref.id)
            }
            this.startJournalCostMs =
              (this.startJournalCostMs ?? 0) +
              (targeted.lookupMs?.get(ticket.ref.id) ?? 0) +
              this.preparationEstimateMs
            continue
          }
          targeted.reached?.delete(ticket.ref.id)
          break
        }
        if (await this.deferPreparation(attempt)) {
          report.queued -= 1
          if (ticket.kind !== 'node') for (const entry of TICKET_PRIORITIES) budgets[entry] -= 1
        }
        break
      }
      if (ordinaryIntake) this.pass.start()
      const outcome = await this.prepareTicket({
        ticket,
        attempt,
        target,
        level: this.claimedLevel(ticket, startTier(ticket), tierOf),
        report,
        launched,
        settle: (outcome) => settle(ticket, outcome),
        ...(autoMergeUser !== undefined ? { autoMergeUser } : {}),
        ...(autoMergeSeedFact !== undefined ? { autoMergeSeedFact } : {}),
      })
      if (ordinaryIntake && outcome !== 'carried' && outcome !== 'stop') {
        if (!this.budgetSpent(this.tickOpts)) this.pass.finish()
        await this.pollMidPassWakes()
      }
      if (outcome === 'blocked') continue
      if (outcome === 'stop') {
        targeted?.reached?.delete(ticket.ref.id)
        claimLoopCompleted = false
        break
      }
      report.queued -= 1
      if (outcome === 'left') continue
      // A carried admission holds its slot until the next invocation
      // prepares it.
      if (ticket.kind !== 'node' && targeted) targeted.budgets[startTier(ticket)] -= 1
      else if (ticket.kind !== 'node') for (const entry of TICKET_PRIORITIES) budgets[entry] -= 1
      if (outcome === 'carried') {
        claimLoopCompleted = false
        break
      }
    }
    if (
      checkpoint !== undefined &&
      scanSuccessful &&
      !this.outOfBudget(this.passPlan !== undefined ? this.tickOpts : opts)
    ) {
      await this.completeScan(checkpoint, report, waiting)
      // The only other place this tick authorizes deferred admissions.
      if (claimLoopCompleted) this.claimsEvaluated = true
    }
  }

  /**
   * One ticket preparation (SPEC §6.3), from the `intended` append through
   * the first dispatch: claim → `.claimed` → asset pin → spec → naming →
   * `.creation-selected` → `createBuild` → `.resolved owned` → first
   * dispatch. With `resume`, a carried attempt (#1431) continues from its
   * claim when unclaimed, or from its asset pin when claimed, appending no
   * `intended`. Tracked as a start in flight, so bounded teardown awaits a
   * preparation the work deadline cut. A preparation the deadline cuts
   * before `build.created` is carried to the next invocation: nothing is
   * marked failed, nothing is handed back and the tracker is not touched.
   * Every other failure keeps its failure record and recovery.
   */
  private prepareTicket(input: PreparationInput): Promise<PreparationOutcome> {
    return this.trackStart(this.runPreparation(input))
  }

  private async runPreparation(input: PreparationInput): Promise<PreparationOutcome> {
    const { ticket, attempt, target, level, report, launched, settle, resume } = input
    const { autoMergeUser, autoMergeSeedFact } = input
    const store = this.store
    const { tickets } = this.deps
    if (!resume) {
      attempt.level = level
      try {
        await this.appendIntended(attempt)
      } catch (error) {
        rethrowAuthorityLapse(error)
        // Nothing durable began: the next scan admits the ticket again.
        if (this.budgetSpent(this.tickOpts)) return 'stop'
        throw error
      }
    }
    let stage = attempt.claimed ? 'assets' : 'claim'
    let established = false
    let record: BuildRecord
    let body = ticket.body
    let authoredSession: string | undefined
    let createdSeed: Parameters<Dispatcher['buildCreatedPayload']>[2]
    try {
      if (!attempt.claimed) {
        let claimed: boolean
        try {
          claimed = await tickets.claim(ticket.ref.id, { blockedBy: ticket.blockedBy ?? [] })
        } catch (error) {
          if (!(error instanceof TicketClaimBlockedError)) throw error
          // A blocker recorded after the dependency check (GitHub's summary
          // lags its edges): still ready, so the next scan sees the blocker.
          const detail = `ticket ${ticket.ref.id}: blockers ${error.blockers.join(', ')} were recorded after the dependency check; waiting for the next scan`
          await this.preparationResolved(attempt, 'lost-claim', error.message)
          report.dependencyBlocked += 1
          report.dependencyDiagnostics.push(detail)
          settle({ outcome: 'blocked', detail })
          return 'blocked'
        }
        if (!claimed) {
          await this.preparationResolved(attempt, 'lost-claim')
          settle({
            outcome: 'claim-refused',
            detail: `the ${tickets.name} ticket source refused the claim of ${ticket.ref.id}`,
          })
          report.claimRaces += 1
          return 'left'
        }
        attempt.claimed = true
        stage = 'claim-confirmation'
        await store.appendRepo(this.deps.repo, {
          actor: DISPATCHER,
          type: 'ticket-preparation.claimed',
          payload: { attempt: attempt.attempt, ticket: attempt.ticket },
        })
      }
      stage = 'assets'
      // Freeze the ticket's assets at the claim (SPEC §6.3): sampled before the
      // spec-authoring interval so edits made during it are never pinned.
      const assets = await preparePinnedAssets(tickets, store, this.deps.repo, ticket.ref.id)

      // Quality gate (§6.3): import a conforming ticket body as the spec;
      // author one for thin-but-groomed tickets; otherwise bounce.
      stage = 'spec'
      // An objective refusal bounces before any authoring: an authored spec
      // could strip the block and open a plain node instead (SPEC §13.1).
      const refusals = objectiveRefusals(body, {
        kind: ticket.kind ?? 'work',
        rejectedState: this.rejectedState(),
      })
      let conformance =
        refusals.length > 0 ? { conforms: false, missing: refusals } : specConformance(body)
      if (
        !conformance.conforms &&
        refusals.length === 0 &&
        objectiveBlocks(body).length === 0 &&
        this.deps.authorSpec
      ) {
        const authored = await this.deps.authorSpec(ticket)
        // An authored spec never gains the marker the ticket did not carry.
        if (authored !== null && objectiveBlocks(authored).length === 0) {
          conformance = specConformance(authored)
          if (conformance.conforms) {
            body = authored
            authoredSession = this.deps.ids('s')
          }
        }
      }
      if (!conformance.conforms) {
        attempt.handback = this.triageState()
        const missing = conformance.missing.length > 0 ? conformance.missing : undefined
        if (missing) attempt.missing = missing
        await store.appendRepo(this.deps.repo, {
          actor: DISPATCHER,
          type: 'ticket-preparation.handback-selected',
          payload: {
            attempt: attempt.attempt,
            ticket: attempt.ticket,
            state: attempt.handback,
            ...(missing ? { missing } : {}),
          },
        })
        stage = 'bounce'
        await this.bounce(ticket, conformance.missing, refusals.length > 0)
        stage = 'handback-report'
        await this.reportPreparationHandback(attempt, {
          ticket: ticket.ref,
          attempt: attempt.attempt,
          cause: 'spec-bounce',
          state: attempt.handback,
          role: 'triage',
          ...(missing ? { missing } : {}),
        })
        await this.preparationResolved(attempt, 'bounced')
        settle({
          outcome: 'invalid',
          detail: `bounced to ${attempt.handback}${
            conformance.missing.length > 0 ? `; missing: ${conformance.missing.join('; ')}` : ''
          }`,
        })
        report.bounced += 1
        return 'left'
      }

      stage = 'naming'
      const baseSlug = await this.chooseSlugBase(ticket.title, body)
      const prefix = ticket.kind === 'node' ? 'ab-node' : 'ab'
      const slug = await this.uniqueSlug(baseSlug, prefix)
      const branch = `${prefix}/${slug}`
      const repoOrigin = await this.resolveRepoOriginOnce()
      // Recorded only on the store's attestation, so recovery never treats
      // an unkeyed creation's absence at the derived slug as evidence.
      const creationKey =
        (await store.buildCreationIdentity?.()) === 'keyed' ? attempt.attempt : undefined
      createdSeed = {
        ...(ticket.kind === 'node' ? { kind: ticket.kind } : {}),
        ...(target !== undefined ? { target: target.target, baseBranch: target.branch } : {}),
        ...(autoMergeUser !== undefined ? { autoMergeUser } : {}),
        // Claim-time provenance: the newest durable default fact that agrees
        // with the launch sample, recorded on `build.created` so the fan-out's
        // seq comparison sees the claim as already answering that fact — and
        // so a newer opposite fact (an interleaved toggle) stays strictly
        // ahead of it and reconciles this build on the next tick (f_b851c0e8).
        ...(autoMergeSeedFact !== undefined ? { autoMergeDefaultSeq: autoMergeSeedFact.seq } : {}),
        assets,
        // Frozen from the same claimed ticket sample as the body (SPEC
        // "Forge issue links"); later ticket edits never reach this build.
        ...(ticket.issueLinks !== undefined ? { issueLinks: ticket.issueLinks } : {}),
        // Fixed at claim from the same sample: relabelling never changes it.
        ...this.selectedProfile(ticket),
        // `manual` is admission-only: a build started by any other request
        // takes the request's level, every other build its ticket's.
        ...createdPriorityFields(level),
      }
      // `build.created` rides with the record so the pinned assets and the
      // record exist together or not at all.
      stage = 'creation-identity'
      attempt.slug = slug
      if (creationKey !== undefined) attempt.creationKey = creationKey
      await store.appendRepo(this.deps.repo, {
        actor: DISPATCHER,
        type: 'ticket-preparation.creation-selected',
        payload: {
          attempt: attempt.attempt,
          ticket: attempt.ticket,
          slug,
          ...(creationKey !== undefined ? { creationKey } : {}),
        },
      })
      stage = 'create-build'
      // Tracked from the creation on: `build.created` admits the build, so
      // a work deadline that cuts anything after it must carry the start.
      record = await this.trackStart(
        (async () => {
          const created = await store
            .createBuild({
              slug,
              repo: this.deps.repo,
              ticket: ticket.ref,
              branch,
              ...(repoOrigin !== undefined ? { repoOrigin } : {}),
              ...(creationKey !== undefined ? { creationKey } : {}),
              created: {
                actor: DISPATCHER,
                type: 'build.created',
                payload: this.buildCreatedPayload(ticket.ref, this.deps.repo, createdSeed),
              },
            })
            .catch(async (error: unknown) => {
              // The deadline may have cut only the acknowledgement: a
              // committed `build.created` admitted the build, so resolve
              // the preparation and carry its first provision.
              if (!this.budgetSpent(this.tickOpts)) throw error
              const owned = await this.cutCreation(attempt, slug)
              if (owned === undefined) throw error
              established = true
              await this.scoped(() => this.preparationResolved(attempt, 'owned')).catch(
                (resolution: unknown) => rethrowAuthorityLapse(resolution),
              )
              return this.carryCutFirstDispatch(owned.slug, error)
            })
          established = true
          await this.preparationResolved(attempt, 'owned').catch((error: unknown) =>
            this.carryCutFirstDispatch(created.slug, error),
          )
          return created
        })(),
      )
      // A dispatcher-created hosted build records the canonical ref: its
      // identity is known without a `get` (#1520), appended at tick end.
      if (this.identityKey() !== undefined) {
        this.identityOverlay.set(record.slug, { recorded: ticket.ref.id, canonical: ticket.ref.id })
        this.identityBuffered.add(record.slug)
      }
      settle({ outcome: 'started', slug: record.slug })
    } catch (error) {
      // A lapse is not a preparation failure: the successor recovers the
      // intended attempt through `recoverTicketPreparations`.
      rethrowAuthorityLapse(error)
      // Settlement and completion errors after successful creation cannot
      // release the claim. A later tick settles the retained creation identity.
      if (established) throw error
      // The work deadline cut the preparation before `build.created`: carry
      // the attempt, which resumes first next invocation from its durable
      // boundaries. Its `workDeadlineAt` stamp is the backstop when this
      // hint write is lost.
      if (this.budgetSpent(this.tickOpts)) {
        await this.notePreparationCarry(
          attempt.attempt,
          ticket.ref,
          `the work deadline cut its preparation (${stage})`,
        ).catch(() => {})
        this.pass.carryTicket(ticket.ref.id)
        this.pass.carry(1)
        return 'carried'
      }
      return this.failPreparation(attempt, stage, error)
    }
    const outcome = await this.trackStart(
      this.attemptDispatchCompletion(record, launched, report, {
        ticket,
        body,
        ...(authoredSession !== undefined ? { authoredSession } : {}),
        ...createdSeed,
      }).catch((error: unknown) => this.carryCutFirstDispatch(record.slug, error)),
    )
    // Accepted dispatches: durable boundaries recorded. A deferred outcome
    // means the remote provisioning continuation owns the rest.
    if (outcome === 'completed' || outcome === 'deferred') report.dispatched += 1
    return 'started'
  }

  /** A real preparation failure (SPEC §6.3): record it, then recover the
   * attempt at once, handing a confirmed claim back. Always throws. */
  private async failPreparation(
    attempt: TicketPreparation,
    stage: string,
    error: unknown,
  ): Promise<never> {
    const errors: unknown[] = [error]
    attempt.error =
      (error instanceof Error ? error.message : String(error)).slice(0, 4000) ||
      'unknown preparation failure'
    attempt.stage = stage
    try {
      await this.store.appendRepo(this.deps.repo, {
        actor: DISPATCHER,
        type: 'ticket-preparation.failed',
        payload: {
          attempt: attempt.attempt,
          ticket: attempt.ticket,
          stage,
          claimed: attempt.claimed,
          handback: attempt.handback ?? attempt.readyState,
          error: attempt.error,
        },
      })
    } catch (diagnosticError) {
      errors.push(diagnosticError)
    }
    try {
      await this.recoverTicketPreparation(attempt)
    } catch (recoveryError) {
      errors.push(recoveryError)
    }
    throw new AggregateError(
      errors,
      `ticket preparation failed (${stage}): ${errors.map(String).join('; ')}`,
    )
  }

  /** Append an attempt's `intended`, stamped with the work deadline in a
   * bounded pass, with the admitted level (`attempt.level`). `claimDeferred`
   * journals an admission made without a claim call. */
  private async appendIntended(attempt: TicketPreparation, claimDeferred = false): Promise<void> {
    const deadline = this.tickOpts.deadlineAt
    const workDeadlineAt = deadline !== undefined ? new Date(deadline).toISOString() : undefined
    await this.store.appendRepo(this.deps.repo, {
      actor: DISPATCHER,
      type: 'ticket-preparation.intended',
      payload: {
        attempt: attempt.attempt,
        ticket: attempt.ticket,
        readyState: attempt.readyState,
        claimedState: attempt.claimedState,
        ...(workDeadlineAt !== undefined ? { workDeadlineAt } : {}),
        ...(claimDeferred ? { claimDeferred: true as const } : {}),
        // Admission's level travels with the stamp, so a carried attempt
        // resumes at the level it was admitted at.
        ...(workDeadlineAt !== undefined && attempt.level !== undefined
          ? { level: attempt.level }
          : {}),
      },
    })
    if (workDeadlineAt !== undefined) attempt.workDeadlineAt = workDeadlineAt
    if (claimDeferred) attempt.claimDeferred = true
    else delete attempt.claimDeferred
  }

  /** Whether a bounded pass has too little time left to start a ticket
   * preparation: before the claim's own deadline (a start claim's
   * preparation deadline, else the claim options' deadline, else the work
   * deadline). Pure clock arithmetic; never in an unbounded pass. */
  private preparationWontFit(opts: TickOpts, targeted?: TargetedDispatch): boolean {
    if (this.tickOpts.deadlineAt === undefined) return false
    const deadline = targeted?.preparationDeadlineAt ?? opts.deadlineAt ?? this.tickOpts.deadlineAt
    return deadline - this.deps.clock().getTime() < this.preparationEstimateMs
  }

  /** Journal intake's admission of a ticket it has no time to prepare: one
   * `intended` with `claimDeferred` and no tracker call (#1431). The
   * unresolved attempt withholds the ticket from later scans, and the next
   * invocation claims and prepares it first. True when the admission was
   * journaled. */
  private deferPreparation(attempt: TicketPreparation): Promise<boolean> {
    return this.trackStart(
      (async () => {
        const remaining = Math.max(0, (this.tickOpts.deadlineAt ?? 0) - this.deps.clock().getTime())
        try {
          await this.appendIntended(attempt, true)
        } catch (error) {
          rethrowAuthorityLapse(error)
          if (this.budgetSpent(this.tickOpts)) return false
          throw error
        }
        await this.notePreparationCarry(
          attempt.attempt,
          attempt.ticket,
          `${remaining} ms remain but a ticket preparation needs about ${this.preparationEstimateMs} ms`,
        )
        this.pass.carryTicket(attempt.ticket.id)
        this.pass.carry(1)
        return true
      })(),
    )
  }

  /** Builds whose ticket resolves to `target` under the repository's
   * ticket migrations, newest first. A pure filter of `all`, which
   * `targetEntries` narrows through the ticket index. */
  private targetBuilds(
    target: string,
    source: string,
    all: readonly { record: BuildRecord; digest: BuildDigest }[],
  ): { record: BuildRecord; digest: BuildDigest }[] {
    const migrations = this.store.repositoryFacts().ticketMigrations
    return all
      .filter(({ record }) => {
        if (!record.ticket) return false
        try {
          return resolveTicketRef(migrations, record.ticket, source, record.slug).id === target
        } catch {
          return false
        }
      })
      .sort(
        (a, b) =>
          b.record.createdAt.localeCompare(a.record.createdAt) ||
          b.record.slug.localeCompare(a.record.slug),
      )
  }

  /** The ticket identity the attempt claim gate and claim tier match
   * attempts under: the configured source after recorded migrations. */
  private attemptIdentity(): (ref: TicketRef) => string {
    const migrations = this.store.repositoryFacts().ticketMigrations
    return (ref) => {
      try {
        const resolved = resolveTicketRef(migrations, ref, this.deps.tickets.name)
        return `${resolved.source}\u0000${resolved.id}`
      } catch {
        return `${ref.source}\u0000${ref.id}`
      }
    }
  }

  /**
   * The claim tier of each ready optimization attempt: its node's current
   * build priority (`ab priority <node>`), decided at claim, whatever the
   * ticket says or whether its source stores priority. Nothing is reserved;
   * other tickets keep their own tier. Costs one served node state per open,
   * unstopped optimization node a ready ticket targets, and none otherwise.
   */
  private async attemptClaimTiers(tickets: readonly Ticket[]): Promise<Map<string, BuildPriority>> {
    const tiers = new Map<string, BuildPriority>()
    const candidates = tickets.filter(
      (ticket) => ticket.target !== undefined && ticket.kind !== 'node',
    )
    if (candidates.length === 0) return tiers
    // One indexed lookup per distinct target, never a repository listing (#1512).
    const targets = new Map<string, ReturnType<Dispatcher['targetEntries']>>()
    const nodes = new Map<string, BuildState>()
    const key = this.attemptIdentity()
    for (const ticket of candidates) {
      const at = `${ticket.ref.source}\u0000${ticket.target!}`
      let entries = targets.get(at)
      if (entries === undefined) {
        entries = this.targetEntries(ticket.target!, ticket.ref.source)
        targets.set(at, entries)
      }
      const [latest, tied] = await entries
      if (latest === undefined || tied?.record.createdAt === latest.record.createdAt) continue
      const { record, digest } = latest
      if (digest.terminal !== undefined || !digest.nodeOpened) continue
      let signal: ReturnType<typeof digestOptimization>
      try {
        signal = digestOptimization(digest)
      } catch (error) {
        // An older store's digest: the ticket keeps its own tier.
        if (error instanceof BuildDigestCapabilityError) continue
        throw error
      }
      if (!signal || signal.stopped) continue
      // A deferred target node lends no tier; its ticket waits on the target.
      if (this.boundedListings && (await this.checkCompatibility(latest))) continue
      let state = nodes.get(record.slug)
      if (state === undefined) {
        state = (await this.store.buildFacts(record.slug)).state
        nodes.set(record.slug, state)
      }
      if (state.optimization === undefined || state.optimization.stopped !== undefined) continue
      if (optimizationAttempt(state.optimization, ticket.ref, key) !== undefined)
        tiers.set(ticket.ref.id, buildPriority(state))
    }
    return tiers
  }

  /**
   * Walk unresolved branches in provider order. Listing facts and dependency
   * reads share a tick-local cache; traversal visits are local to this root.
   */
  private async resolveNodeTarget(
    ticket: Ticket,
    scan: TargetScan,
  ): Promise<
    | {
        target: NonNullable<EventPayload<'build.created'>['target']>
        branch: string
      }
    | string
    | undefined
  > {
    const forge = this.deps.forge
    if (
      ticket.kind === 'node' &&
      (!forge.createNodeBranch || !forge.compareBranches || !forge.remoteBranchSha)
    )
      return `integration requires forge ${forge.name} capabilities createNodeBranch, compareBranches and remoteBranchSha; upgrade the plugin`
    if (ticket.target === undefined) return undefined
    const migrations = this.store.repositoryFacts().ticketMigrations
    const entries = await this.targetEntries(ticket.target, ticket.ref.source)
    const latest = entries[0]
    if (latest && entries[1]?.record.createdAt === latest.record.createdAt)
      return `target node ${ticket.target} has ambiguous build generations at ${latest.record.createdAt}`
    if (!latest) return this.foreignTargetDiagnostic(ticket.target, ticket.ref.source, scan)
    const { record, digest } = latest
    if (digest.kind !== 'node') return `target ${ticket.target} is not a node`
    if (digest.terminal || digest.prClosed || digest.merged)
      return `target node ${ticket.target} is ${digest.terminal === 'aborted' ? 'aborted' : digest.merged ? 'landed' : 'closed'}`
    // The target's state decides the claim: a node this runtime cannot
    // decide withholds the ticket (#1409).
    if (this.boundedListings && (await this.checkCompatibility(latest)))
      return `target node ${ticket.target} is deferred: ${compatibilityDiagnostic(digest.compatibility!) ?? 'kernel decisions deferred'}`
    const state = (await this.store.buildFacts(record.slug)).state
    if (
      state.status === 'done' ||
      state.status === 'aborted' ||
      state.prState === 'merged' ||
      state.prState === 'closed'
    )
      return `target node ${ticket.target} is ${state.prState === 'merged' ? 'landed' : 'closed'}`
    if (state.pendingCommands.some((c) => c.command === 'abort'))
      return `target node ${ticket.target} is closing`
    if (state.optimization?.stopped !== undefined) {
      const key = this.attemptIdentity()
      const wanted = key(ticket.ref)
      if (
        optimizationAttempt(state.optimization, ticket.ref, key) !== undefined ||
        state.optimization.stoppedTickets?.some((ref) => key(ref) === wanted)
      )
        return `target optimization node ${ticket.target} has stopped; attempt ${ticket.ref.id} is cancelled`
    }
    if (state.integration?.intent && !state.integration.landing)
      return `target node ${ticket.target} is merging`
    if (!digest.nodeOpened || !record.branch) return `target node ${ticket.target} is not yet open`
    return {
      target: {
        ticket: resolveTicketRef(migrations, record.ticket!, this.deps.tickets.name, record.slug),
        build: record.slug,
      },
      branch: record.branch,
    }
  }

  private async openNode(record: BuildRecord, state: BuildState): Promise<void> {
    if (!record.branch || !state.baseBranch)
      throw new Error('integration lacks frozen branch facts')
    const forge = this.deps.forge
    if (!forge.createNodeBranch || !forge.remoteBranchSha)
      throw new Error('forge lacks node branch capabilities')
    let intent = state.nodeOpening
    if (!intent) {
      intent = {
        branch: record.branch,
        parent: state.baseBranch,
        sha: await forge.remoteBranchSha(state.baseBranch),
      }
      const written = await this.store.appendIfCurrent(record.slug, state.lastSeq, {
        actor: DISPATCHER,
        type: 'node.opening',
        payload: intent,
      })
      if (!written) return
    }
    const sha = await forge.createNodeBranch(intent.branch, intent.sha)
    await this.store.refreshBuild(record.slug)
    let latest = (await this.store.buildFacts(record.slug)).state
    if (latest.status !== 'queued' || latest.pendingCommands.length > 0 || latest.nodeOpened) return
    // An optimization node's objective is accepted before it opens, so an
    // opened node without its accepted objective never exists (SPEC §13.1).
    if (latest.optimization === undefined) {
      const objective = await this.specObjective(record.slug, latest.specRev)
      if (objective !== undefined) {
        const accepted = await this.store.appendIfCurrent(record.slug, latest.lastSeq, {
          actor: DISPATCHER,
          type: 'optimization.objective-accepted',
          payload: { objective, revision: 1, harnessPin: sha, specRev: latest.specRev ?? 0 },
        })
        if (!accepted) return
        await this.store.refreshBuild(record.slug)
        latest = (await this.store.buildFacts(record.slug)).state
      }
    }
    await this.store.appendIfCurrent(record.slug, latest.lastSeq, {
      actor: DISPATCHER,
      type: 'node.opened',
      payload: { sha },
    })
  }

  /** Re-accept an optimization node's objective after a spec revision
   * (SPEC §13.1). The harness is pinned again at the node head only when the
   * revision starts a new ruler. Returns whether a fact was written. */
  private async acceptRevisedObjective(
    record: BuildRecord,
    state: BuildState,
    report: TickReport,
  ): Promise<boolean> {
    const optimization = state.optimization!
    let objective: Objective | undefined
    try {
      objective = await this.specObjective(record.slug, state.specRev)
    } catch (error) {
      report.janitorDiagnostics.push(
        `${record.slug}: ${error instanceof Error ? error.message : String(error)}`,
      )
      return false
    }
    if (objective === undefined) {
      report.janitorDiagnostics.push(
        `${record.slug}: spec revision ${state.specRev} removed the autobuild-objective block`,
      )
      return false
    }
    const forge = this.deps.forge
    const harnessPin =
      objectiveRulerChanged(optimization.accepted.objective, objective) && record.branch
        ? await forge.remoteBranchSha?.(record.branch)
        : optimization.accepted.harnessPin
    if (harnessPin === undefined) return false
    const written = await this.store.appendIfCurrent(record.slug, state.lastSeq, {
      actor: DISPATCHER,
      type: 'optimization.objective-accepted',
      payload: {
        objective,
        revision: optimization.revision + 1,
        harnessPin,
        specRev: state.specRev ?? 0,
      },
    })
    return written !== null
  }

  /** The objective a recorded spec revision declares: undefined for a plain
   * node or no recorded spec, a thrown refusal for a spec that cannot open as
   * either kind. One artifact read. */
  private async specObjective(
    slug: string,
    rev: number | undefined,
  ): Promise<Objective | undefined> {
    if (rev === undefined) return undefined
    const artifact = await this.store.getArtifact(slug, 'spec', rev)
    if (artifact === null) throw new Error(`spec revision ${rev} is unreadable`)
    const parsed = parseObjective(new TextDecoder().decode(artifact.content))
    if ('refusal' in parsed)
      throw new Error(`spec revision ${rev} cannot open as an optimization node: ${parsed.refusal}`)
    return 'objective' in parsed ? parsed.objective : undefined
  }

  private kernelForge(): Forge {
    const forge = this.deps.forge
    if (!forge.kernelRewrite) return forge
    return new Proxy(forge, {
      get(target, key) {
        if (key === 'rewrite') return target.kernelRewrite
        const value = Reflect.get(target, key, target)
        return typeof value === 'function' ? value.bind(target) : value
      },
    })
  }

  private async kernelRepository(root: string): Promise<string> {
    const checkout = this.deps.checkout ?? this.deps.repo
    if (!this.deps.repoOrigin) return checkout
    if (this.kernelGitUnavailable) throw this.kernelGitUnavailable
    // Origin-mode CLI wiring supplies a scratch checkout path too. Only an
    // actual Git repository can provide the kernel's local object database.
    if (this.deps.checkout) {
      const probe = await this.kernelGit(() =>
        this.deps.exec(['git', 'rev-parse', '--git-dir'], { cwd: checkout }),
      )
      if (probe.exitCode === 0) {
        await this.kernelGitRecovered()
        return checkout
      }
    }
    const path = join(root, 'repository.git')
    const clone = await this.kernelGit(() =>
      (this.deps.forge.kernelExec ?? this.deps.exec)(
        ['git', 'clone', '--bare', this.deps.repoOrigin!, path],
        { cwd: root },
      ),
    )
    if (clone.exitCode !== 0) throw new Error(clone.stderr)
    await this.kernelGitRecovered()
    return path
  }

  /** Run one kernel Git command, turning "Git cannot execute" into the
   * repository-level condition: one durable `dispatcher.kernel-git-unavailable`
   * per outage (read from the already-advanced repository projection, so a
   * fresh process does not repeat it) and a deferral for the node work. */
  private async kernelGit(run: () => Promise<ExecResult>): Promise<ExecResult> {
    let detail: string | undefined
    let result: ExecResult | undefined
    try {
      result = await run()
      detail = kernelGitUnavailableDetail({ result })
    } catch (error) {
      detail = kernelGitUnavailableDetail({ error })
      if (detail === undefined) throw error
    }
    if (detail === undefined) return result!
    this.kernelGitUnavailable = new KernelGitUnavailable('git', detail)
    if (this.store.repositoryFacts().kernelGit === undefined) {
      await this.store.ensureRepo(this.deps.repo)
      await this.store.appendRepo(this.deps.repo, {
        actor: DISPATCHER,
        type: 'dispatcher.kernel-git-unavailable',
        payload: { executable: 'git', detail },
      })
    }
    throw this.kernelGitUnavailable
  }

  private async kernelGitRecovered(): Promise<void> {
    if (this.store.repositoryFacts().kernelGit === undefined) return
    await this.store.appendRepo(this.deps.repo, {
      actor: DISPATCHER,
      type: 'dispatcher.kernel-git-recovered',
      payload: { executable: 'git' },
    })
  }

  private async withKernelRepository<T>(run: (path: string) => Promise<T>): Promise<T> {
    const root = await mkdtemp(join(tmpdir(), 'autobuild-node-transport-'))
    try {
      return await run(await this.kernelRepository(root))
    } finally {
      await rm(root, { recursive: true, force: true })
    }
  }

  /** Before a node replay, suspend the native landing of each open-PR leaf
   * child currently targeting the node. Reads facts only for the node's
   * nonterminal leaf children, found through the children index (#1512). */
  private async suspendChildLandings(
    node: string,
    operation: string,
    forge: Forge,
    checkout: string,
  ): Promise<void> {
    for (const child of await this.relatedEntries({ childrenOf: node })) {
      if (child.digest.terminal || child.digest.kind === 'node') continue
      const childState = (await this.store.buildFacts(child.record.slug)).state
      if (this.boundedListings && (await this.checkCompatibility(child, childState))) continue
      if (childState.target?.build !== node || !childState.pr || childState.prState !== 'open')
        continue
      await suspendNativeLanding(
        { store: this.store, forge, slug: child.record.slug, workspacePath: checkout },
        `node:${node}:${operation}`,
      )
    }
  }

  private async cascadeNode(
    record: BuildRecord,
    state: BuildState,
    report: TickReport,
    launched: Set<string>,
    opts: TickOpts,
  ): Promise<void> {
    if (await deferMixedVersion(this.store, record.slug)) return
    if (state.nodeRestack?.parentRequest && !state.nodeRestack.active) return
    if (
      state.nodeRestack?.parentChange &&
      state.nodeRestack.parentReplay === state.nodeRestack.parentChange.id
    )
      return
    const forge = this.kernelForge()
    const settled = (await readBuildFacts(this.store, record.slug)).value
    if (
      settled.publication.pending() ||
      (settled.open !== null &&
        (settled.open.commandId !== undefined || this.hasLiveExecutionLease(record)))
    )
      return
    if (
      state.pr &&
      (await forge.getPrState(this.deps.checkout ?? this.deps.repo, state.pr.number)).state !==
        'open'
    )
      return
    if (
      state.nodeRestack?.active?.operation === 'landing' ||
      (state.integration?.intent && !state.integration.landing)
    )
      return
    if (
      !record.branch ||
      !state.baseBranch ||
      !forge.rewrite ||
      (!forge.snapshotBase && !forge.kernelExec)
    )
      return
    // The forge API can prove an unchanged inventory without downloading Git
    // history. Active work and hand pushes still enter the transaction path.
    if (
      !state.nodeRestack?.active &&
      !state.nodeRestack?.parentChange &&
      state.sessions.open.length === 0 &&
      forge.remoteBranchSha
    ) {
      const [parent, head] = await Promise.all([
        forge.remoteBranchSha(state.baseBranch),
        forge.remoteBranchSha(record.branch),
      ])
      // The landing key is the one runNodeTransaction records: the store's
      // repository landing revision, one keyed read per tick.
      this.availabilityLandingKey ??= await landingRevisionKey(this.store, this.deps.repo)
      const evidence = await presenceAncestry(this.store, [record.slug])
      const fingerprint =
        parent && head
          ? restackAvailabilityFingerprint(
              state,
              record.branch,
              state.baseBranch,
              head,
              parent,
              evidence,
              this.availabilityLandingKey,
            )
          : ''
      const actionable = actionableRestackDemand(state, fingerprint)
      if (
        (parent === state.nodeRestack?.contributionBase || !actionable) &&
        state.nodeRestack?.distance?.parent === parent &&
        state.nodeRestack.distance.base === state.nodeRestack.contributionBase &&
        head === state.nodeRestack?.inventory?.head &&
        (!Object.keys(state.nodeRestack?.requests ?? {}).length || !actionable)
      )
        return
    }
    const holder = this.deps.ids('node-writer')
    const root = await mkdtemp(join(tmpdir(), 'autobuild-node-'))
    const workspacePath = join(root, 'replay')
    let checkout = this.deps.checkout ?? this.deps.repo
    let added = false
    let claimed = false
    try {
      // Repository download is read-only and may exceed the writer lease TTL.
      // Acquire writer authority only after it completes.
      checkout = await this.kernelRepository(root)
      claimed = await this.store.claimNodeWriter(record.slug, holder, 60_000)
      if (!claimed) return
      const latest = (await readBuildFacts(this.store, record.slug)).value
      if (latest.publication.pending()) return
      if (latest.open !== null) {
        const refreshed = await this.store.getBuild(record.slug)
        if (
          latest.open.commandId !== undefined ||
          (refreshed && this.hasLiveExecutionLease(refreshed))
        )
          return
        await this.store.append(record.slug, {
          actor: DISPATCHER,
          type: 'execution.ended',
          payload: {
            instance: latest.open.instance,
            workspaceRef: latest.open.workspaceRef,
            outcome: 'lost',
          },
        })
      }
      state = (await this.store.buildFacts(record.slug)).state
      // An ended execution may have died between an item's atomic receipt and
      // its phase/session acknowledgements. Reclaim only after supervision has
      // settled the complete execution, before any public stack rewrite.
      for (const session of state.sessions.open) {
        await this.store.append(record.slug, {
          actor: KERNEL,
          type: 'session.ended',
          payload: {
            session: session.session,
            outcome: 'reclaimed',
            reclaimedBy: { instance: holder, resumedFromSeq: state.lastSeq },
          },
        })
      }
      if (
        !state.nodeRestack?.conflict &&
        state.currentPhase?.phase === 'reconcile' &&
        state.nodeRestack?.active &&
        state.nodeRestack.items.length > 0
      ) {
        const notes = await this.store.getArtifact(record.slug, 'reconcile-notes')
        if (!notes) throw new Error('missing source build identity resolution notes')
        await this.store.append(record.slug, {
          actor: KERNEL,
          type: 'reconcile.completed',
          payload: {
            headSha: state.nodeRestack.items.at(-1)!.head,
            rewriteId: state.nodeRestack.active.id,
            artifact: { kind: notes.meta.kind, rev: notes.meta.revision },
          },
        })
      }
      const result = await this.deps.exec(
        ['git', 'worktree', 'add', '--detach', workspacePath, 'HEAD'],
        { cwd: checkout },
      )
      if (result.exitCode !== 0) throw new Error(result.stderr)
      added = true
      const beforeReplay = (operation: string) =>
        this.suspendChildLandings(record.slug, operation, forge, checkout)
      const outcome = await runNodeTransaction(
        {
          store: this.store,
          slug: record.slug,
          forge,
          exec: forge.kernelExec ?? this.deps.exec,
          workspacePath,
          holder,
          beforeReplay,
          canWrite: async () => {
            if (await deferMixedVersion(this.store, record.slug)) return false
            // A lapse is not lost writer authority: it must escape unrecorded.
            if (this.deps.holdsRepoAuthority?.() === false) throw new RepositoryAuthorityLapsed()
            if (this.outOfBudget(opts)) return false
            if (state.pr && (await forge.getPrState(checkout, state.pr.number)).state !== 'open')
              return false
            await this.store.refreshBuild(record.slug)
            const current = (await this.store.buildFacts(record.slug)).state
            return (
              current.status !== 'done' &&
              current.status !== 'aborted' &&
              current.status !== 'paused' &&
              (!janitorBlocked(current) || integrationFailed(current)) &&
              current.prState !== 'merged' &&
              current.prState !== 'closed' &&
              current.pendingCommands.length === 0 &&
              current.sessions.open.length === 0
            )
          },
        },
        {
          branch: record.branch,
          parentBranch: state.baseBranch!,
          id: this.deps.ids('node-restack').replaceAll('_', '-'),
        },
      )
      if (outcome === 'completed') {
        const completed = (await readBuildFacts(this.store, record.slug)).value
        if (openWorkspace(completed)) await this.releaseWorkspace(record.slug, completed)
      }
      if (outcome === 'conflict') {
        const facts = (await readBuildFacts(this.store, record.slug)).value
        await this.startNodeConflictRunner(record, facts, report, launched, {
          repo: checkout,
          baseBranch: state.baseBranch!,
          branch: record.branch!,
        })
      }
    } catch (error) {
      rethrowAuthorityLapse(error)
      if (await this.holdForMissingAccounts(error)) return
      const message =
        error instanceof Error || isForgeFailure(error) ? error.message : String(error)
      if (!(await this.raiseNodeRefusal(record.slug, message))) throw error
    } finally {
      if (added)
        await this.deps.exec(['git', 'worktree', 'remove', '--force', workspacePath], {
          cwd: checkout,
        })
      await rm(root, { recursive: true, force: true })
      if (claimed) await this.store.releaseNodeWriter(record.slug, holder)
    }
  }

  /** Copy a conflicted node restack's source context (the conflicting
   * change's build spec, plan and implement notes) into the node, once: an
   * artifact already copied costs one read and is skipped. A foreign change
   * has no source context. */
  private async copyNodeConflictContext(slug: string, state: BuildState): Promise<void> {
    const node = state.nodeRestack!
    const conflict = node.conflict!
    const change = node.active!.changes[conflict.index]!
    if (!change.build) return
    if (!(await this.store.getBuild(change.build)))
      throw new Error(`missing source build identity ${change.build}`)
    const source = (await readBuildFacts(this.store, change.build)).value.state
    if (
      source.specRev === undefined ||
      source.plan.artifactRev === undefined ||
      !source.plan.approved ||
      source.implement.artifactRev === undefined
    )
      throw new Error(`missing source build identity context for ${change.build}`)
    for (const [kind, revision] of [
      ['spec', source.specRev],
      ['plan', source.plan.artifactRev],
      ['implement-notes', source.implement.artifactRev],
    ] as const) {
      const contextKind = `node-source-${node.active!.id}-${conflict.index}-${kind}`
      if (await this.store.getArtifact(slug, contextKind)) continue
      const artifact = await this.store.getArtifact(change.build, kind, revision)
      if (!artifact)
        throw new Error(`missing source build identity context ${kind} for ${change.build}`)
      await this.store.putArtifact(slug, { kind: contextKind, content: artifact.content })
    }
  }

  /** Safety refusals of node restack work require human judgment: raise one
   * reconcile escalation unless one is already open, and return true.
   * Infrastructure failures (false) remain retryable dispatch failures and
   * retain their active reservation. */
  private async raiseNodeRefusal(slug: string, message: string): Promise<boolean> {
    if (
      !message.includes('node restack refused') &&
      !message.includes('contribution base') &&
      !message.includes('build identity')
    )
      return false
    await this.store.refreshBuild(slug)
    const current = (await this.store.buildFacts(slug)).state
    if (!escalationsBeyondJanitor(current).length)
      await this.store.append(slug, {
        actor: KERNEL,
        type: 'escalation.raised',
        payload: {
          id: this.deps.ids('esc'),
          phase: 'reconcile',
          source: 'agent',
          question: message,
        },
      })
    return true
  }

  /** Start a conflicted node restack's conflict runner (#1471): copy its
   * source context, admit the node unless the caller proved it holds its
   * slot, reap a flagged workspace, then provision and launch. The cascade
   * calls it in the visit whose replay conflicted; the lease sweep calls it
   * for a held conflicted node no runner serves, so a start that visit could
   * not finish is never stranded. A recovery-capable provider provisions and
   * launches in its background continuation, and a budget wait is carried
   * in the deferred-work hint. Returns what the start did, for the caller's
   * counters. */
  private async startNodeConflictRunner(
    record: BuildRecord,
    facts: CurrentBuildFacts,
    report: TickReport,
    launched: Set<string>,
    provision: { repo: string; baseBranch: string; branch: string },
    opts: { admitted?: boolean } = {},
  ): Promise<'kicked' | LaunchRunnerResult | undefined> {
    const node = facts.state.nodeRestack
    if (node?.conflict === undefined || node.active === undefined) return undefined
    await this.copyNodeConflictContext(record.slug, facts.state)
    if (!this.accountsAvailable()) return undefined
    if (!opts.admitted && (await this.nodeAdmission(record.slug)) !== 'admit') return undefined
    // `launch()` refuses a flagged workspace and leaves the reap to its
    // callers; this is the node's caller for conflict work.
    const current = await this.replaceFlaggedWorkspace(record, facts, launched)
    if (current === undefined) return undefined
    if (openWorkspace(current) === null && this.deps.workspaces.recovery) {
      const kicked = await this.ensureProvisionContinuation(record, current, 'launch')
      if (kicked === 'kicked') report.provisioning += 1
      else if (kicked === 'budget-wait') report.provisioningDeferred += 1
      // After a reap, this tick's sweep leaves the replacement alone.
      if (kicked === 'kicked' && current !== facts) launched.add(record.slug)
      return kicked === 'kicked' ? 'kicked' : undefined
    }
    if (openWorkspace(current) === null) {
      const handle = await this.provisionWorkspace(record.slug, provision)
      await this.store.append(record.slug, {
        actor: DISPATCHER,
        type: 'workspace.provisioned',
        payload: {
          provider: handle.provider,
          ref: handle.ref,
          path: handle.path,
          localPath: handle.localPath,
          remote: false,
          branch: handle.branch,
          base: handle.base,
          ...(handle.restorationSkipped?.length
            ? { restorationSkipped: handle.restorationSkipped }
            : {}),
        },
      })
    }
    return this.launch(record.slug, launched, report)
  }

  private async prepareIntegration(
    record: BuildRecord,
    state: BuildState,
    report: TickReport,
    launched: Set<string>,
    sampling: { refreshOnly?: boolean } = {},
  ): Promise<void> {
    // The janitor's own escalation never skips the preparation that would recover it.
    if (!integrationAdmissible(withoutJanitorEscalation(state))) return
    const forge = this.kernelForge()
    if (!record.branch || !state.baseBranch || !forge.compareBranches) return
    const comparison = await forge.compareBranches(state.baseBranch!, record.branch!)
    if (JSON.stringify(comparison) !== JSON.stringify(state.nodeComparison))
      await this.store.append(record.slug, {
        actor: DISPATCHER,
        type: 'node.compared',
        payload: comparison,
      })
    state = (await this.store.buildFacts(record.slug)).state
    const claims = await this.integrationClaimKey(record.slug, state)
    const unchangedFailure = integrationFailed(state)
    if (
      !unchangedFailure &&
      this.integrationPollDue(
        this.integrationPolls,
        record.slug,
        `${state.restartSince}:${comparison.headSha}:${comparison.parentSha}:${state.nodeRestack?.inventory?.head ?? ''}:${state.landing?.command?.seq ?? state.landing?.decision?.seq ?? ''}:${claims}`,
      )
    ) {
      await this.observeIntegration(record.slug)
      state = (await this.store.buildFacts(record.slug)).state
    }
    if (sampling.refreshOnly) return
    if (
      state.integration?.cycle &&
      !state.nodeRestack?.active &&
      !proposeRunDue(state.optimization) &&
      (!integrationCurrent(state) || integrationFailed(state))
    ) {
      const stale = (await readBuildFacts(this.store, record.slug)).value
      if (openWorkspace(stale)) await this.releaseWorkspace(record.slug, stale)
      state = (await this.store.buildFacts(record.slug)).state
    }
    if (
      unchangedFailure ||
      state.integration?.landing ||
      !integrationComplete(state) ||
      state.nodeRestack?.active ||
      state.integration?.intent ||
      state.nodeRestack?.contributionBase !== comparison.parentSha ||
      escalationsBeyondJanitor(state).length ||
      state.status === 'paused' ||
      state.status === 'done' ||
      state.status === 'aborted' ||
      state.pendingCommands.length ||
      state.prState === 'merged' ||
      state.prState === 'closed'
    )
      return
    const artifact = await this.store.getArtifact(record.slug, BUILD_EFFECTIVE_CONFIG_ARTIFACT)
    const config = await capturedBuildConfig(
      this.store,
      record.slug,
      state,
      artifact
        ? composeBuildConfig(parseEffectiveBuildConfig(artifact), this.deps.config)
        : this.deps.config,
    )
    if (
      !integrationCurrent(state) ||
      state.integration?.cycle?.config !== integrationConfig(config)
    ) {
      // An empty owned range (everything already upstream) has nothing to
      // verify: never prepare a new cycle for it.
      if (comparison.ahead === 0 || comparison.headSha === comparison.parentSha) return
      await this.observeIntegration(record.slug)
      state = (await this.store.buildFacts(record.slug)).state
      if (!integrationComplete(state)) return
      const holder = this.deps.ids('node-writer')
      if (!(await this.store.claimNodeWriter(record.slug, holder, 60_000))) return
      try {
        const current = (await this.store.buildFacts(record.slug)).state
        if (
          current.nodeRestack?.active ||
          current.nodeRestack?.parentRequest ||
          current.nodeRestack?.parentChange ||
          current.pendingCommands.length
        )
          return
        const exact = await forge.compareBranches(state.baseBranch!, record.branch!)
        if (exact.parentSha !== comparison.parentSha || exact.headSha !== comparison.headSha) return
        if (exact.ahead === 0 || exact.headSha === exact.parentSha || current.integration?.landing)
          return
        const cycle = {
          id: this.deps.ids('integration-cycle'),
          parent: exact.parentSha,
          head: exact.headSha,
        }
        let context: string | undefined
        let headPaths: HeadPathsArtifact | undefined
        let retained: RetentionOutcome | undefined
        await this.withKernelRepository(async (path) => {
          const head = await forge.rewrite!.snapshot({
            workspacePath: path,
            branch: record.branch!,
            destinationRef: `refs/autobuild/reconcile/${record.slug}/verify-head`,
          })
          if (head !== exact.headSha)
            throw new Error('node head moved while preparing verification')
          const exec = forge.kernelExec ?? this.deps.exec
          // Snapshot fetch brings the complete head ancestry, including merge sides.
          // A parent may have advanced independently and need its own fetch.
          const parent = await exec(['git', 'cat-file', '-e', `${exact.parentSha}^{commit}`], {
            cwd: path,
          })
          if (parent.exitCode !== 0) {
            const fetched = await exec(['git', 'fetch', '--no-tags', 'origin', exact.parentSha], {
              cwd: path,
            })
            if (fetched.exitCode !== 0)
              throw new Error(`cannot fetch node verification parent: ${fetched.stderr}`)
          }
          // Best effort, once the parent a store copy excludes is present: the
          // head stays reachable from the published node branch.
          retained = await retainCommit(
            {
              store: this.store,
              slug: record.slug,
              exec,
              workspacePath: path,
              archive: forge.rewrite!.archive,
              exclude: exact.parentSha,
              local: forge.name === 'local-git',
              branch: record.branch!,
              targetBranch: state.baseBranch!,
            },
            head,
          )
          // The cycle's candidate head is recorded once, with the cycle.
          if (!headPathsFor(current, exact.headSha).recorded)
            headPaths = await computeHeadPaths(exec, path, {
              source: 'integration',
              head: exact.headSha,
              destination: exact.parentSha,
            })
          if (
            config.verify.steps.some((step) => config.verify.stepConfigs[step]?.kind === 'agent')
          ) {
            context = await prepareNodeVerificationContext(
              this.store,
              record.repo,
              cycle,
              current,
              { exec, workspacePath: path },
            )
          }
        })
        if (!(await this.store.renewNodeWriter(record.slug, holder))) return
        let expectedSeq = current.lastSeq
        if (retained !== undefined && retained.in !== 'forge') {
          // Recorded under the writer lease, then the guards are re-read so the
          // compare-and-append below starts from the retention fact.
          await recordRetention(
            this.store,
            record.slug,
            {
              event: 'node.history-retained',
              operation: 'verify',
              id: cycle.id,
              base: exact.parentSha,
            },
            [retained],
          )
          const latest = (await this.store.buildFacts(record.slug)).state
          if (
            latest.nodeRestack?.active ||
            latest.nodeRestack?.parentRequest ||
            latest.nodeRestack?.parentChange ||
            latest.pendingCommands.length ||
            latest.integration?.landing
          )
            return
          expectedSeq = latest.lastSeq
        }
        if (headPaths !== undefined) {
          const { artifacts, makeEvent } = headPathsWrite(headPaths, 'integration', DISPATCHER)
          const recorded = await this.store.appendWithArtifactsIfCurrent(
            record.slug,
            expectedSeq,
            artifacts,
            makeEvent,
          )
          if (!recorded) return
          expectedSeq = recorded.event.seq
        }
        const prepared = await this.store.appendWithArtifactsIfCurrent(
          record.slug,
          expectedSeq,
          context === undefined ? [] : [{ kind: NODE_VERIFICATION_CONTEXT, content: context }],
          (deposited) => ({
            actor: DISPATCHER,
            type: 'integration.prepared',
            payload: {
              ...cycle,
              config: integrationConfig(config),
              ...(deposited[0]
                ? {
                    context: {
                      kind: NODE_VERIFICATION_CONTEXT,
                      rev: deposited[0].revision,
                    },
                  }
                : {}),
            },
          }),
        )
        if (!prepared) return
      } finally {
        await this.store.releaseNodeWriter(record.slug, holder)
      }
      state = (await this.store.buildFacts(record.slug)).state
    }
    if (integrationFailed(state) || integrationVerified(state, config)) {
      const facts = (await readBuildFacts(this.store, record.slug)).value
      // The proposer's workspace is released by its filing.
      if (openWorkspace(facts) && !proposeRunDue(state.optimization))
        await this.releaseWorkspace(record.slug, facts)
      return
    }
    if ((await this.nodeAdmission(record.slug)) !== 'admit') return
    await this.observeIntegration(record.slug)
    state = (await this.store.buildFacts(record.slug)).state
    if (!integrationCurrent(state)) return
    if (!this.accountsAvailable()) return
    const facts = (await readBuildFacts(this.store, record.slug)).value
    await this.provisionNodeAndLaunch(
      record,
      facts,
      report,
      launched,
      state.integration!.cycle!.head,
    )
  }

  /** Provision a node's workspace when it has none, then launch its runner. A
   * recovery-capable provider provisions and launches in its background
   * continuation instead. */
  private async provisionNodeAndLaunch(
    record: BuildRecord,
    read: CurrentBuildFacts,
    report: TickReport,
    launched: Set<string>,
    revision?: string,
  ): Promise<void> {
    const branch = record.branch
    if (!branch) return
    // Both verification and baseline measurement must recover flagged workspaces.
    const facts = await this.replaceFlaggedWorkspace(record, read, launched)
    if (facts === undefined) return
    if (openWorkspace(facts) === null && this.deps.workspaces.recovery) {
      const kicked = await this.ensureProvisionContinuation(record, facts, 'launch')
      if (kicked === 'kicked') report.provisioning++
      else if (kicked === 'budget-wait') report.provisioningDeferred++
      // After a reap, this tick's sweep leaves the replacement alone.
      if (kicked === 'kicked' && facts !== read) launched.add(record.slug)
      return
    }
    if (openWorkspace(facts) === null) {
      let handle: WorkspaceProvisionResult
      try {
        handle = await this.provisionWorkspace(record.slug, {
          repo: this.deps.checkout ?? this.deps.repo,
          baseBranch: branch,
          branch,
          ...(revision !== undefined ? { revision } : {}),
        })
      } catch (error) {
        if (await this.holdForMissingAccounts(error)) return
        throw error
      }
      await this.store.append(record.slug, {
        actor: DISPATCHER,
        type: 'workspace.provisioned',
        payload: {
          provider: handle.provider,
          ref: handle.ref,
          path: handle.path,
          localPath: handle.localPath,
          remote: false,
          branch: handle.branch,
          base: handle.base,
          ...(handle.restorationSkipped?.length
            ? { restorationSkipped: handle.restorationSkipped }
            : {}),
        },
      })
    }
    await this.launch(record.slug, launched, report)
  }

  private async pollEmptyNode(record: BuildRecord, state: BuildState): Promise<void> {
    const forge = this.deps.forge
    if (!forge.compareBranches || !record.branch || !state.baseBranch)
      throw new Error('integration lacks comparison capability or frozen branch facts')
    const observe = async () => {
      const comparison = await forge.compareBranches!(state.baseBranch!, record.branch!)
      if (
        comparison.parentSha !== state.nodeComparison?.parentSha ||
        comparison.headSha !== state.nodeComparison?.headSha ||
        comparison.ahead !== state.nodeComparison?.ahead
      ) {
        await this.store.append(record.slug, {
          actor: DISPATCHER,
          type: 'node.compared',
          payload: comparison,
        })
        state.nodeComparison = comparison
      }
      return comparison
    }
    const comparison = await observe()
    // Branch comparison is telemetry, never contribution provenance: a
    // rewritten parent can make inherited siblings appear "ahead". Only the
    // inventory of this exact source head proves that the node owns work.
    const inventory = state.nodeRestack?.inventory
    if (
      inventory?.head !== comparison.headSha ||
      !((inventory.contributions?.length ?? 0) + inventory.foreign.length)
    )
      return
    let pr: Awaited<ReturnType<typeof forge.openPr>>
    // A node's PR carries its set (its own links and its landed children's
    // union) from the start, refs-only into a parent; checkPr keeps it
    // current as later children land.
    const issueLinks = nodeIssueLinksForForge(state, forge)
    try {
      pr = await forge.openPr({
        workspacePath: this.deps.checkout ?? this.deps.repo,
        head: record.branch,
        base: state.baseBranch,
        title: `Integration: ${record.ticket?.id ?? record.slug}`,
        body: `Integration build ${record.slug}. Target: ${state.target?.ticket.id ?? state.baseBranch}. Human merge required.`,
        ...(issueLinks ? { issueLinks } : {}),
      })
    } catch (error) {
      if (
        error instanceof NoCommitsBetweenBranchesError &&
        (await observe()).headSha === comparison.parentSha
      )
        return
      throw error
    }
    await this.store.append(record.slug, {
      actor: DISPATCHER,
      type: 'pr.opened',
      payload: { pr },
    })
  }

  /** The contribution candidates among `node`'s children, in candidate
   * order (#1512): one children-index query plus one keyed `lookup` per
   * child, never a scan of the candidates. */
  private async nestedContributionChildren<E>(
    node: string,
    lookup: (slug: string) => { entry: E; order: number } | undefined,
  ): Promise<E[]> {
    const hits: { entry: E; order: number }[] = []
    for (const { slug } of await this.store.listRelatedBuilds(this.deps.repo, {
      childrenOf: node,
    })) {
      if (slug === node) continue
      const hit = lookup(slug)
      if (hit !== undefined) hits.push(hit)
    }
    return hits.sort((a, b) => a.order - b.order).map(({ entry }) => entry)
  }

  /** Recover manifests after merge-observation crashes as well as before
   * recording a new merge. Never synthesize an empty historical manifest.
   * Candidates are the landing index's merged nodes whose contribution is not
   * recorded at their merge, plus `merging`; landing evidence is read by key
   * from the same index, never by listing the repository. */
  private async recoverNodeContributions(merging?: { slug: string; sha: string }): Promise<void> {
    const store = this.store
    const { repo } = this.deps
    const landings = new Map<string, string>()
    for (const node of await store.listLandings(repo, { unrecordedNodes: true }))
      landings.set(node.slug, node.sha)
    if (merging !== undefined) landings.set(merging.slug, merging.sha)
    if (landings.size === 0) return
    const readFacts = (slug: string) =>
      this.startPass ? store.servedBuildFacts(slug) : store.buildFacts(slug)
    // Each node written to is checked for mixed-version deferral first, in a
    // bounded pass (#1409) or not.
    const read = new Map<string, CurrentBuildFacts>()
    const pending: string[] = []
    for (const [slug, landing] of landings) {
      const facts = await store.buildFacts(slug)
      read.set(slug, facts)
      if (facts.state.nodeRestack?.contribution?.landing === landing) continue
      if (
        mixedVersionDeferred(facts.state) &&
        (this.boundedListings
          ? await this.checkCompatibility({ record: { slug } }, facts.state)
          : await deferMixedVersion(store, slug, undefined, readFacts))
      )
        continue
      pending.push(slug)
    }
    if (pending.length === 0) return
    const inputs = await presenceAncestry(
      { buildFacts: async (slug) => read.get(slug) ?? (await store.buildFacts(slug)) },
      pending,
    )
    const source = storeLandingSource(store, repo)
    // Keyed once per call, preserving the landing index's pending order.
    const candidateOrder = new Map(pending.map((slug, order) => [slug, { entry: slug, order }]))
    try {
      await this.withKernelRepository(async (path) => {
        const forge = this.kernelForge()
        const git = {
          exec: forge.kernelExec ?? this.deps.exec,
          workspacePath: path,
        }
        const visiting = new Set<string>()
        const recover = async (slug: string): Promise<void> => {
          if (visiting.has(slug)) throw new Error('cyclic node contribution evidence')
          const landing = landings.get(slug)!
          const state = inputs.states.get(slug)!
          if (state.nodeRestack?.contribution?.landing === landing) return
          if (!state.pr || !forge.inspectLandingPr)
            throw new Error('cannot establish merged node source head')
          visiting.add(slug)
          const pr = await forge.inspectLandingPr(path, state.pr.number)
          const head = pr.headSha
          const base =
            state.nodeRestack?.contributionBoundaries?.[head] ??
            (state.nodeRestack?.inventory?.head === head
              ? state.nodeRestack.contributionBase
              : undefined) ??
            (state.nodeRestack?.contributionBase === state.nodeOpened?.sha
              ? state.nodeOpened?.sha
              : undefined)
          if (!head || !base) throw new Error('missing node contribution source range')
          // Fetch retained objects when the kernel repository has not seen
          // this source head (including remote guest publication).
          for (const sha of [head, base]) {
            const exists = await git.exec(['git', 'cat-file', '-e', `${sha}^{commit}`], {
              cwd: path,
            })
            if (exists.exitCode !== 0) {
              const fetched = await git.exec(
                ['git', 'fetch', '--no-tags', '--no-write-fetch-head', 'origin', sha],
                { cwd: path },
              )
              if (fetched.exitCode !== 0)
                throw new Error(`retained node source object ${sha} unavailable`)
            }
          }
          // Nested completed nodes must be expanded before their parent is
          // frozen; a squash can erase every original child SHA.
          for (const child of await this.nestedContributionChildren(slug, (s) =>
            candidateOrder.get(s),
          )) {
            const childState = inputs.states.get(child)
            if (childState?.target?.build === slug && childState.mergedSha) await recover(child)
          }
          const currentIdentities = await ownedContribution(git, base, head, source, inputs.aliases)
          const dropped = state.nodeRestack?.droppedIdentities ?? []
          const transported = (
            await source.lookup({
              slugs: dropped.flatMap((id) =>
                id.startsWith('build:') ? [id.slice('build:'.length)] : [],
              ),
              shas: dropped.flatMap((id) =>
                id.startsWith('foreign:') ? [id.slice('foreign:'.length)] : [],
              ),
            })
          ).flatMap((proof) => proof.contribution ?? [])
          const identities = normalizeIdentities([
            ...currentIdentities,
            ...(dropped as ChangeIdentity[]),
            ...transported,
          ])
          const payload = { landing, head, base, identities }
          await this.store.append(slug, {
            actor: DISPATCHER,
            type: 'node.contribution-recorded',
            payload,
          })
          state.nodeRestack ??= { items: [] }
          state.nodeRestack.contribution = payload
          // Not yet confirmed in the index when the node is still merging:
          // later recoveries in this call must see it anyway.
          source.add({ slug, sha: landing, contribution: identities })
          visiting.delete(slug)
        }
        for (const slug of pending) {
          try {
            await recover(slug)
          } catch {
            visiting.clear()
          }
        }
      })
    } catch {
      // Admission reports the missing confirmed contribution. Merge facts
      // and lifecycle cleanup must still progress when Git is unavailable.
    }
  }

  /** Answer `query` for one destination with bounded, query-scoped evidence.
   * A durable probe at the sampled head that covers the questions is reused
   * without Git; otherwise one fresh walk (or this process's in-memory witness
   * at the same head) is compacted. Full witnesses are never persisted. */
  private async sampleDestinationPresence(
    branch: string,
    destination: string,
    target: { target: { build: string } } | undefined,
    inputs: PresenceInputs,
    observations: Map<string, PresenceObservation>,
    query: readonly ChangeIdentity[],
  ): Promise<PresenceObservation> {
    const aliases = destinationAliases(inputs, target?.target.build)
    const entry = observations.get(destination)
    const asked = normalizeIdentities([...(entry?.asked ?? []), ...query])
    const cached = this.store.repositoryFacts().presence[destination]
    if (inputs.landingSource)
      inputs.landings = await probeLandings(
        inputs.landingSource,
        asked,
        [entry?.probe, cached?.probe as PresenceProbe | undefined].filter(
          (probe): probe is PresenceProbe => probe !== undefined,
        ),
        aliases,
      )
    if (entry && answers(entry.probe, query, inputs.landings, aliases)) {
      entry.asked = asked
      return entry
    }
    const forge = this.kernelForge()
    let head = entry?.head
    if (head === undefined) {
      if (!forge.remoteBranchSha) throw new Error('forge cannot read destination head')
      head = await forge.remoteBranchSha(branch)
    }
    let probe: PresenceProbe
    if (
      cached?.head === head &&
      cached.branch === branch &&
      cached.probe &&
      answers(cached.probe as PresenceProbe, asked, inputs.landings, aliases)
    )
      probe = cached.probe as PresenceProbe
    else {
      const memo = this.presenceWitnesses.get(destination)
      const witness =
        memo?.branch === branch && memo.head === head
          ? memo.witness
          : await this.sampleDestinationWitness(branch, head, target)
      this.presenceWitnesses.set(destination, { branch, head, witness })
      probe = compactProbe(witness, asked, inputs.landings, aliases)
    }
    if (inputs.landingSource)
      inputs.landings = await probeLandings(inputs.landingSource, asked, [probe], aliases)
    const identities = projectProbe(probe, inputs.landings, aliases)
    const observed = { branch, destination, head, identities, probe, asked }
    observations.set(destination, observed)
    return observed
  }

  /** Persist each destination's final in-tick probe once, after every ticket
   * has added its questions, and only when it differs from the durable one. */
  private async recordDestinationPresence(observations: Map<string, PresenceObservation>) {
    for (const { branch, destination, head, identities, probe } of observations.values()) {
      const evidence = probeEvidence(probe, identities)
      const cached = this.store.repositoryFacts().presence[destination]
      if (cached?.head === head && cached.branch === branch && cached.evidence === evidence)
        continue
      await this.store.ensureRepo(this.deps.repo)
      await this.store.appendRepo(this.deps.repo, {
        actor: DISPATCHER,
        type: 'change-presence.observed',
        payload: { branch, destination, head, evidence, identities, probe },
      })
    }
  }

  /** One snapshot of the destination at `head` and its full in-memory witness. */
  private async sampleDestinationWitness(
    branch: string,
    head: string,
    target: { target: { build: string } } | undefined,
  ): Promise<PresenceWitness> {
    const forge = this.kernelForge()
    if (!forge.snapshotBase && !forge.kernelExec && !forge.rewrite)
      throw new Error('forge cannot snapshot destination presence')
    return this.withKernelRepository(async (path) => {
      const destinationRef = `refs/autobuild/reconcile/${target?.target.build ?? 'presence'}/presence`
      let sampled: string
      if (forge.snapshotBase)
        sampled = await forge.snapshotBase({
          workspacePath: path,
          base: branch,
          destinationRef,
        })
      else if (target && forge.rewrite)
        sampled = await forge.rewrite.snapshot({
          workspacePath: path,
          branch,
          destinationRef,
        })
      else {
        const exec = forge.kernelExec ?? this.deps.exec
        const fetch = await exec(
          [
            'git',
            'fetch',
            '--no-tags',
            '--no-write-fetch-head',
            '--refmap=',
            'origin',
            `+refs/heads/${branch}:${destinationRef}`,
          ],
          { cwd: path },
        )
        if (fetch.exitCode !== 0) throw new Error(fetch.stderr)
        const resolved = await exec(
          ['git', 'rev-parse', '--verify', `${destinationRef}^{commit}`],
          { cwd: path },
        )
        if (resolved.exitCode !== 0) throw new Error(resolved.stderr)
        sampled = resolved.stdout.trim()
      }
      if (sampled !== head) throw new Error('destination moved while sampling presence')
      return presenceWitness(
        { exec: forge.kernelExec ?? this.deps.exec, workspacePath: path },
        head,
      )
    })
  }

  private async presenceVerdict(
    ticket: Ticket,
    target:
      | {
          target: NonNullable<EventPayload<'build.created'>['target']>
          branch: string
        }
      | undefined,
    nodes: Map<string, DependencyNode>,
    inputs: PresenceInputs,
    demands: {
      slug: string
      request: EventPayload<'node.restack-requested'>
    }[],
    observations: Map<string, PresenceObservation>,
  ): Promise<DependencyVerdict> {
    const branch = target?.branch ?? this.deps.config.baseBranch
    const destination = target?.target.build ?? `root:${branch}`
    const unresolved: string[] = []
    const diagnostics: string[] = []
    const required = new Map<string, ChangeIdentity[]>()
    const fallback: string[] = []
    for (const id of ticket.blockedBy ?? []) {
      const build = blockerBuild(
        inputs.entries,
        ticket.ref.source,
        id,
        historicalTicketIdentity(
          this.store.repositoryFacts().ticketMigrations,
          this.deps.tickets.name,
        ),
      )
      // A rejected blocker's diagnostic wins over any build it once had.
      if (
        id === ticket.ref.id ||
        !nodes.get(id)?.exists ||
        nodes.get(id)?.rejected ||
        build === undefined
      ) {
        fallback.push(id)
        continue
      }
      if (typeof build === 'string') {
        unresolved.push(id)
        diagnostics.push(`ticket ${ticket.ref.id}: ${build}`)
        continue
      }
      if (build.digest.terminal === 'aborted') {
        unresolved.push(id)
        diagnostics.push(
          `ticket ${ticket.ref.id}: blocker ${id} latest build ${build.record.slug} is aborted`,
        )
        continue
      }
      if (build.digest.kind !== 'node') required.set(id, [`build:${build.record.slug}`])
      else {
        const contribution = build.digest.nodeContribution
        if (
          !build.digest.prClosed &&
          contribution &&
          contribution.landing === build.digest.mergedSha
        )
          required.set(id, contribution.identities as ChangeIdentity[])
        else {
          unresolved.push(id)
          diagnostics.push(
            `ticket ${ticket.ref.id}: blocker ${id} has no confirmed completed contribution for destination ${destination} (${branch})`,
          )
        }
      }
    }
    const lifecycle = analyzeDependencies(ticket.ref.id, fallback, nodes)
    unresolved.push(...lifecycle.unresolved)
    diagnostics.push(...lifecycle.diagnostics)
    if ([...required.values()].every((ids) => ids.length === 0)) return { unresolved, diagnostics }
    try {
      const observed = await this.sampleDestinationPresence(
        branch,
        destination,
        target,
        inputs,
        observations,
        normalizeIdentities([...required.values()].flat()),
      )
      const missing = [
        ...new Set(
          [...required.values()].flatMap((ids) => missingChanges(ids, observed.identities)),
        ),
      ]
      if (target && missing.length) {
        const path: {
          slug?: string
          identities: string[]
          branch: string
          head: string
        }[] = [{ slug: target.target.build, ...observed }]
        const seen = new Set<string>()
        let slug: string | undefined = target.target.build
        while (slug) {
          if (seen.has(slug)) throw new Error('cyclic node ancestry')
          seen.add(slug)
          const record = await this.store.getBuild(slug)
          if (!record || record.repo !== this.deps.repo) throw new Error('missing node ancestry')
          const state: BuildState = (await this.store.buildFacts(slug)).state
          if (state.kind !== 'node' || !state.baseBranch || state.nodeRestack?.parentRequest)
            throw new Error('uncertain node ancestry')
          slug = state.target?.build
          const parent = await this.sampleDestinationPresence(
            state.baseBranch,
            slug ?? `root:${state.baseBranch}`,
            slug ? { target: { build: slug } } : undefined,
            inputs,
            observations,
            missing,
          )
          path.push({ ...(slug ? { slug } : {}), ...parent })
          if (missing.every((id) => path.some((entry) => entry.identities.includes(id)))) break
        }
        for (const requested of presenceRestackPath(path, missing)) {
          const index = path.findIndex((entry) => entry.slug === requested)
          const parent = path[index + 1]!
          const identities = missing.filter((id) =>
            path.slice(index + 1).some((entry) => entry.identities.includes(id)),
          )
          demands.push({
            slug: requested,
            request: {
              id: this.deps.ids('presence-restack'),
              reason: 'presence',
              branch: parent.branch,
              parent: parent.head,
              dependent: ticket.ref,
              identities,
            },
          })
        }
      }
      for (const [id, identities] of required) {
        const missing = missingChanges(identities, observed.identities)
        if (missing.length) {
          unresolved.push(id)
          diagnostics.push(
            `ticket ${ticket.ref.id}: blocker ${id} is not present in ${destination} (${branch}) at ${observed.head}; missing ${missing.join(', ')}`,
          )
        }
      }
    } catch (error) {
      for (const id of required.keys()) {
        unresolved.push(id)
        diagnostics.push(
          `ticket ${ticket.ref.id}: blocker ${id} presence unavailable in ${destination} (${branch}): ${error instanceof Error || isForgeFailure(error) ? error.message : String(error)}`,
        )
      }
    }
    return { unresolved, diagnostics }
  }

  private async loadDependencyGraph(
    ticket: Ticket,
    nodes: Map<string, DependencyNode>,
    opts: TickOpts = {},
    builtTickets?: ReadonlySet<string>,
    loadRelated?: (ids: Iterable<string>) => Promise<void>,
  ): Promise<boolean> {
    const visited = new Set<string>()
    let frontier = [...new Set(ticket.blockedBy ?? [])]
    while (frontier.length > 0) {
      if (this.outOfBudget(opts)) return false
      const uncached = frontier.filter((id) => !nodes.has(id))
      if (uncached.length > 0) {
        const states = await this.deps.tickets.dependencyStates(uncached)
        const rejectedState = this.rejectedState()
        for (const state of states) nodes.set(state.id, markRejected(state, rejectedState))
      }
      await loadRelated?.(frontier)
      const next: string[] = []
      for (const id of frontier) {
        visited.add(id)
        const node = nodes.get(id)
        if (
          node?.exists &&
          !node.resolved &&
          !builtTickets?.has(JSON.stringify([ticket.ref.source, id]))
        )
          next.push(...node.blockedBy)
      }
      frontier = [...new Set(next)].filter((id) => !visited.has(id))
    }
    return true
  }

  /** Bounce (§6.3): back to Triage with a comment citing the standard and
   * WHICH parts are missing — failure at the cheapest point, not a build
   * that thrashes and escalates. No build is created. */
  private async bounce(ticket: Ticket, missing: string[], refused = false): Promise<void> {
    const triageState = this.triageState()
    await this.deps.tickets.transition(ticket.ref.id, triageState)
    this.ticketsMoved()
    await this.deps.tickets.comment(
      ticket.ref.id,
      refused
        ? `Bounced back to ${triageState}: this ticket's spec cannot open as dispatched ` +
            `(.agents/skills/ab-guide/references/optimization-nodes.md).\n` +
            `Refused: it needs ${missing.join('; ')}.`
        : `Bounced back to ${triageState}: this ticket does not conform to ` +
            `the spec standard (.agents/skills/ab-guide/references/spec-standard.md) and cannot be dispatched.\n` +
            `Missing: ${missing.join('; ')}.`,
    )
  }

  /**
   * Ask for a spec-aware base behind a hard deadline. Every failure mode is
   * deliberately indistinguishable here: naming is optional judgment, while
   * successful dispatch is deterministic policy.
   */
  private async chooseSlugBase(title: string, spec: string): Promise<string> {
    const fallback = fallbackSlug(title)
    const nameSlug = this.deps.nameSlug
    if (nameSlug === undefined) return fallback

    const controller = new AbortController()
    let timer: ReturnType<typeof setTimeout> | undefined
    const deadline = new Promise<never>((_resolve, reject) => {
      timer = setTimeout(
        () => {
          controller.abort()
          reject(new Error('build slug naming deadline exceeded'))
        },
        Math.max(0, this.slugNamingTimeoutMs),
      )
    })

    try {
      const candidate = await Promise.race([nameSlug(spec, controller.signal), deadline])
      return validateSlugCandidate(candidate) ?? fallback
    } catch {
      return fallback
    } finally {
      if (timer !== undefined) clearTimeout(timer)
    }
  }

  /** Whether this store has an unresolved preparation attempt for the ticket. */
  private preparing(source: string, id: string): boolean {
    const facts = this.store.repositoryFacts()
    return Object.values(facts.preparation).some((attempt) => {
      const ref = resolveTicketRef(
        facts.ticketMigrations,
        attempt.ticket,
        this.deps.tickets.name,
        attempt.slug ?? attempt.attempt,
      )
      return ref.source === source && ref.id === id
    })
  }

  /**
   * A target node with no build in this store is either not yet claimed or
   * being built by another store (AUT-1106). One ticket read per distinct
   * target per admission scan; the forge branch lookup runs only when the
   * target's revision or foreign dispatch-comment slugs change. Never fails
   * admission: read failures fall back to the not-yet-claimed text.
   */
  private foreignTargetDiagnostic(
    target: string,
    source: string,
    scan: TargetScan,
  ): Promise<string> {
    const pending = `target node ${target} is not yet claimed`
    if (scan.listed.has(target) || this.preparing(source, target)) return Promise.resolve(pending)
    const memo = scan.foreign.get(target)
    if (memo !== undefined) return memo
    const share = 'dispatchers on one repository must share one store (ab connect)'
    const verdict = (async () => {
      let ticket: Ticket | null
      try {
        ticket = await this.deps.tickets.get(target)
      } catch (error) {
        if (error instanceof TicketSourceRateLimitError) throw error
        return pending
      }
      if (ticket === null) return pending
      const doing = ticketLifecycle(this.deps.config.tickets).doing
      if (!ticket.resolved && ticket.state?.toLowerCase() === doing.toLowerCase())
        return `target node ${target} is being built by another store: its ticket is claimed (${ticket.state}) but this store has no build for it; ${share}`
      const forge = this.deps.forge
      const exists = forge.remoteBranchExists
      if (ticket.comments === undefined || exists === undefined) return pending
      // Only a node branch this store owns is not evidence of another store:
      // separate stores may reuse a slug for unrelated tickets or prefixes.
      // A node's branch is always `ab-node/<its slug>`, so one record read
      // per dispatch-comment slug answers ownership (#1512).
      const named = [
        ...new Set(
          [...ticket.comments]
            .reverse()
            .flatMap((comment) => DISPATCH_COMMENT.exec(comment.body)?.[1] ?? []),
        ),
      ]
      const slugs: string[] = []
      try {
        for (const slug of named) {
          const record = await this.store.getBuild(slug)
          if (record?.repo !== this.deps.repo || record.branch !== `ab-node/${slug}`)
            slugs.push(slug)
        }
      } catch (error) {
        rethrowAuthorityLapse(error)
        return pending
      }
      if (slugs.length === 0) return pending
      const fingerprint = `${ticket.revision}\n${[...slugs].sort().join(',')}`
      const cached = this.foreignBranchCache.get(target)
      let branch: string | null
      if (cached?.fingerprint === fingerprint) {
        cached.scan = scan.generation
        branch = cached.branch
      } else {
        branch = null
        try {
          for (const slug of slugs) {
            if (await exists.call(forge, `ab-node/${slug}`)) {
              branch = `ab-node/${slug}`
              break
            }
          }
        } catch {
          return pending
        }
        this.foreignBranchCache.set(target, {
          fingerprint,
          branch,
          scan: scan.generation,
        })
      }
      return branch === null
        ? pending
        : `target node ${target} is being built by another store: its branch ${branch} exists on the remote but this store has no build for it; ${share}`
    })()
    scan.foreign.set(target, verdict)
    return verdict
  }

  /** Valid bounded base, deduped with -2/-3/… against this store's builds,
   * when the forge can answer, against build branches already on the remote
   * (another store's builds, AUT-1106), and, when the workspace provider
   * creates branches in a local checkout, against local branches there: a
   * stale local `ab/<slug>` must never become a new build's branch (#1261).
   * Claim-time only; a probe failure fails the naming stage and the claim is
   * handed back. */
  private async uniqueSlug(base: string, prefix: 'ab' | 'ab-node'): Promise<string> {
    const forge = this.deps.forge
    const exists = forge.remoteBranchExists
    const workspaces = this.deps.workspaces
    const local = workspaces.localBranchExists
    const checkout = this.deps.checkout ?? this.deps.repo
    for (let n = 1; n <= MAX_SLUG_CANDIDATES; n += 1) {
      const slug = n === 1 ? base : `${base}-${n}`
      if ((await this.store.getBuild(slug)) !== null) continue
      const branch = `${prefix}/${slug}`
      if (exists !== undefined && (await exists.call(forge, branch))) continue
      if (local !== undefined && (await local.call(workspaces, checkout, branch))) continue
      return slug
    }
    throw new Error(`no free slug for ${base} after ${MAX_SLUG_CANDIDATES} candidates`)
  }
}
