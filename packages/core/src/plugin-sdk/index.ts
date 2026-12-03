/**
 * Stable plugin-authoring surface. Internal source paths are not public API;
 * plugins should import only `@defrex/autobuild/plugin-sdk` (normally with
 * `import type`) and run these same contracts against their adapters.
 */
export type * from '../ports/types'
export { WorkspaceCleanupRequired } from '../ports/types'
export type * from '../ports/workspace/build-execution'
export type * from '../ports/workspace/harvest-execution'
export type * from '../store/types'
export * from '../store/session-reducer'
export type {
  RuntimeRegistration,
  RuntimeRegistry,
  SessionStreamInfo,
} from '../ports/runner/runtime'
export {
  STREAM_PART_MAX_BYTES,
  abortPart,
  errorPart,
  finishPart,
  finishStepPart,
  promptPart,
  reasoningDeltaPart,
  reasoningEndPart,
  reasoningStartPart,
  sessionPart,
  startPart,
  startStepPart,
  textDeltaPart,
  textEndPart,
  textStartPart,
  toolInputPart,
  toolOutputPart,
  truncationPart,
} from '../ports/runner/stream-parts'
export type {
  OneShotCompletion,
  OneShotCompletionInput,
  OneShotCompletionResult,
} from '../ports/runner/one-shot'

export {
  CONTRACT_FOLLOW_UP,
  CONTRACT_INVOCATION,
  CONTRACT_ONE_SHOT_PROMPT,
  CONTRACT_ONE_SHOT_TEXT,
  CONTRACT_PERMANENT_FAILURE,
  CONTRACT_RETRYABLE_FAILURE,
  CONTRACT_SKILL,
  describeAgentRunnerContract,
  describeNativeResumeContract,
} from '../ports/runner/contract'
export type {
  NativeResumeContractFixture,
  AgentRunnerContractFactory,
  AgentRunnerContractHarness,
  AgentRunnerContractOneShotHarness,
  AgentRunnerContractOneShotObservation,
  AgentRunnerContractScenario,
  AgentRunnerContractTurnObservation,
} from '../ports/runner/contract'

export {
  PLUGIN_API_VERSION,
  PluginApiCompatibilityError,
  pluginApiCompatibility,
  pluginManifestSchema,
  parsePluginManifest,
} from '../plugins/manifest'
export type {
  AgentRuntimePluginFactory,
  AgentRuntimePluginRegistration,
  AutobuildPluginManifest,
  ForgePluginFactory,
  ForgePluginRegistration,
  PluginAdapterRegistration,
  PluginApiCompatibility,
  PluginContractDescriptor,
  PluginFactory,
  PluginFactoryContext,
  TicketSourcePluginDescriptor,
  TicketSourcePluginFactory,
  TicketSourcePluginRegistration,
  WorkspaceProviderPluginDescriptor,
  WorkspaceProviderPluginFactory,
  WorkspaceProviderPluginFactoryContext,
  WorkspaceProviderPluginRegistration,
} from '../plugins/manifest'
export type {
  GuestProbeReport,
  InitValidationReport,
  ReadinessCheck,
  RuntimeReferencesSource,
  WorkspaceProviderCapabilities,
  WorkspaceProviderEnvRequirement,
  WorkspaceReadinessContext,
} from '../ports/workspace/provider-capabilities'
// The runtime-route group shape behind `RuntimeReferencesSource`, so plugin
// authors can name it without reaching for an internal path.
export type { RuntimeReferenceGroup } from '../config/roles'

/** The single shared capability object for the `vercel-sandbox` provider
 * (AUT-517): the builtin registration and the
 * `@defrex/autobuild-vercel-sandbox` plugin reference the same runtime value,
 * so their declarations cannot drift. The one runtime value a provider plugin
 * needs from the SDK. */
export { VERCEL_SANDBOX_CAPABILITIES } from '../ports/workspace/vercel-capabilities'

export {
  describeTicketSourceContract,
  CONTRACT_TICKET_BODY,
  contractIdempotencyKey,
  contractLabelName,
  contractTicketTitle,
} from '../ports/tickets/contract'
export type {
  TicketSourceContractFactory,
  TicketSourceContractHarness,
  TicketSourceContractStates,
} from '../ports/tickets/contract'

export { describeWorkspaceProviderContract } from '../ports/workspace/contract'
export type {
  WorkspaceProviderContractFactory,
  WorkspaceProviderContractHarness,
} from '../ports/workspace/contract'

export { describeForgeContract } from '../ports/forge/contract'
export type {
  ForgeContractControls,
  ForgeContractFactory,
  ForgeContractFactoryOptions,
  ForgeContractHarness,
} from '../ports/forge/contract'

export {
  describeBlobStoreContract,
  describeBuildStoreContract,
  CONTRACT_T0,
  ISO_TS,
  buildCreatedWrite,
  harvestStartedWrite,
  messagePostedWrite,
  planCompletedWrite,
  sampleBuildInput,
  sampleEventWrite,
} from '../store/contract'
export type {
  BlobStoreFactory,
  BlobStoreHarness,
  BuildStoreFactory,
  BuildStoreHarness,
} from '../store/contract'

export { FakeTicketSource } from '../ports/tickets/fake'
export { validateTicketUpdate } from '../ports/tickets/update'
export {
  TicketRevisionConflict,
  TicketRevisionUnsupported,
  ticketRevision,
  checkTicketRevision,
} from '../ports/tickets/revision'
export { TicketIssueLinksUnsupported, normalizeIssueLinks } from '../ports/tickets/issue-links'
export {
  TicketPriorityUnsupported,
  refuseUnsupportedPriority,
  withoutUnsupportedPriority,
  urgentFirst,
  byPriority,
  dispatchPriority,
  ticketPriority,
  TICKET_PRIORITIES,
} from '../ports/tickets/priority'
export {
  priorityLabelSource,
  priorityLabel,
  PRIORITY_LABEL_PREFIX,
  PRIORITY_LABELS,
} from '../ports/tickets/priority-labels'
export { TicketSearchCursorInvalid, TicketSearchUnsupported } from '../ports/tickets/search'
export {
  TICKET_COMPLETION_SCAN_LIMIT,
  TicketCompletionRangeTooBroad,
} from '../ports/tickets/completion'
export {
  TicketAssigneesUnsupported,
  refuseUnsupportedAssignees,
} from '../ports/tickets/assignees'
export {
  issueKeywordLines,
  landingMessage,
  neutralizeClosingReferences,
  withIssueKeywords,
} from '../kernel/issue-keywords'
export { FakeWorkspaceProvider } from '../ports/workspace/fake'
export {
  ArchiveConflictError,
  ForgeFailure,
  ForgeRejection,
  ForgeTreeUnlistable,
  ForgeWebhookDenied,
  ForgeWebhookSecretRequired,
  isArchiveConflict,
  isForgeFailure,
  isForgeRejection,
  isForgeTreeUnlistable,
  isForgeWebhookDenied,
  isForgeWebhookSecretRequired,
} from '../ports/forge-failure'
export type {
  ForgeFailureDetails,
  ForgeRejectionDetails,
  ForgeRequestContext,
  ForgeRequestObserver,
} from '../ports/forge-failure'
export { FakeForge } from '../ports/forge/fake'
// ScriptContext + defaultTurnResult are the scripted fake's own API: the
// script callback's context type and its default turn result (needed by the
// hosted-dispatcher integration test to script guest agents).
export {
  defaultTurnResult,
  ScriptedAgentRunner,
  type ScriptContext,
} from '../ports/runner/fake'
export { MemoryBlobStore, MemoryBuildStore } from '../store/memory'

// Runtime primitives needed by out-of-tree BuildStore adapters.
export { validateEventWrite } from '../events/catalog'
export type { AbEvent, EventEnvelope, EventWrite } from '../events/catalog'
export type { EventType } from '../events/payloads'
export { validateRepositoryEventWrite } from '../events/repository'
export type {
  RepositoryEvent,
  RepositoryEventEnvelope,
  RepositoryEventType,
  RepositoryEventWrite,
} from '../events/repository'
export { BuildScopeError, createBuildScopedStore } from '../store/build-scope'
export { createSessionStreamSink } from '../store/streams/session-writer'
export { pollingSubscribe } from '../store/subscribe'
export { assembleUIMessageDocument } from '../store/streams/assemble'
export { readStreamWithWait, STREAM_WAIT_POLL_MS } from '../store/streams/wait'
export {
  clampWaitSeconds,
  MAX_STREAM_WAIT_SECONDS,
  serializedBatchSize,
  STREAM_BATCH_MAX_BYTES,
  STREAM_FORMAT,
  StreamBatchTooLargeError,
  StreamClosedError,
  streamArtifactInput,
  validateStreamParts,
} from '../store/streams/types'
export type {
  StreamArtifactRef,
  StreamChunk,
  StreamOutcome,
  StreamPart,
  StreamRead,
  StreamRecord,
  StreamScope,
  StreamStatus,
} from '../store/streams/types'
export { contentHash, systemClock, toBytes, validateExpectedSeq } from '../store/types'
export {
  DEFAULT_TICKET_ASSET_LIMITS,
  effectiveTicketAssetLimits,
  summarizeTicketAsset,
  TICKET_ASSET_MAX_BYTES,
  TICKET_ASSET_MAX_ENTRIES,
  TicketAssetValidationError,
  validateTicketAssetInput,
  validateTicketAssetStructure,
} from '../store/ticket-assets'
export type {
  TicketAsset,
  TicketAssetContentEntry,
  TicketAssetEntry,
  TicketAssetEntryInput,
  TicketAssetInput,
  TicketAssetLayout,
  TicketAssetLimits,
  TicketAssetMeta,
  TicketAssetSummary,
} from '../store/ticket-assets'

export {
  readReducerValue,
  resolveReducerValue,
  reducerValueRequestSchema,
  reducerValueSchema,
} from '../store/reducer-values'
export type {
  ReducerValue,
  ReducerValueRequest,
  ReducerValueStorage,
  ValueCacheRow,
} from '../store/reducer-values'
export {
  KeyedMutex,
  ROLLUP_LEASE_MS,
  ROLLUP_LEASE_WAIT_MS,
  ROLLUP_RENEW_BATCH,
  RollupLeaseLostError,
  RollupLeaseTimeoutError,
  readRollupValue,
  resolveRollupValue,
  rollupEntry,
} from '../store/rollups'
export type {
  ResolvedRollup,
  RollupAdvance,
  RollupReads,
  RollupRow,
  RollupStorage,
} from '../store/rollups'
export type { ReducerValueScope, RollupScope } from '../store/snapshots'

export { resumeAgent } from '../ports/runner/native-session'
