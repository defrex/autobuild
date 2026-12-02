// Core's operator surface: the tool registry behind `ab mcp`, the CLI-facing
// control/query/tickets/requests primitives, and the operator wire protocol.
// The operator HTTP server and client ship in
// `@defrex/autobuild-hosted-store-service` (see its `operator-api` subpath).
export {
  answerRequestSchema,
  buildControlRequestSchema,
  buildListScopeSchema,
  bulkControlRequestSchema,
  harvestControlRequestSchema,
  operatorErrorSchema,
  sessionApprovalRequestSchema,
  sessionCreateRequestSchema,
  sessionMessageRequestSchema,
  sessionWakeRequestSchema,
  settingRequestSchema,
  ticketBlockerRequestSchema,
  ticketCreateRequestSchema,
  ticketMoveRequestSchema,
  ticketPageSchema,
  ticketStartRequestSchema,
  ticketUpdateRequestSchema,
} from './protocol'
export type {
  OperatorAnswerRequest,
  OperatorBuildControlRequest,
  OperatorErrorBody,
  OperatorSessionApprovalRequest,
  OperatorSessionCreateRequest,
  OperatorSessionMessageRequest,
  OperatorSessionWakeRequest,
  OperatorTicketBlockerRequest,
  OperatorTicketStartRequest,
  OperatorTicketCreateRequest,
  OperatorTicketMoveRequest,
  OperatorTicketUpdateRequest,
} from './protocol'
export type {
  BuildListScope,
  OperatorBuildView,
  OperatorDashboardSnapshot,
} from './query'
export {
  controlHarvestRun,
  OperatorControlError,
  setRepositorySetting,
  toggleHarvestGate,
  toggleRepositorySetting,
} from './control'
export {
  listOperatorMergedBuilds,
  type OperatorMergedBuild,
  type OperatorMergedBuildPage,
} from './merged-builds'
export {
  REPO_ARGUMENT_CONTRACT,
  REPOSITORY_ARGUMENT_MESSAGE,
  hasRepositoryArgument,
} from './repo-argument'
export {
  getHarvestStatus,
  getOperatorBuild,
  getOperatorDashboard,
  getRepositoryStatus,
  listOperatorBuilds,
  OperatorQueryError,
  OrchestratorConfigError,
  orchestratorConfig,
  readOrchestratorGate,
  sandboxToolsListed,
  type OrchestratorGate,
} from './query'
export {
  orchestratorEnabled,
  type OrchestratorConfig,
  type OrchestratorHost,
} from '../config/schema'
export { randomIds } from '../ids'
export type { Config } from '../config/schema'
export {
  OPERATOR_NOTES_ARTIFACT,
  TOOLS,
  attributed,
  buildRegistry,
  operatorToolTable,
  RegistryError,
} from './registry'
export type {
  OperatorToolRegistry,
  RegistryErrorReason,
  RegistryOptions,
  ToolApproval,
  ToolContext,
  ToolEntry,
  ToolFailureBody,
  ToolHandler,
} from './registry'
export { OPERATOR_TOOL_ANNOTATIONS } from './annotations'
export type { OperatorToolName, ToolAnnotationsTableEntry } from './annotations'
export type { RouteRefusal } from './requests'
export { RouteRefusalError } from './requests'
export type {
  OperatorTicketBackend,
  OperatorTicketBuild,
  OperatorTicketContext,
  OperatorTicketDetail,
  OperatorTicketPage,
  OperatorTicketQueue,
  OperatorTicketView,
} from './tickets'
export type { OperatorTicketAsset, OperatorTicketAssetEntry } from './ticket-assets'
export {
  attachOperatorTicketAsset,
  getOperatorTicketAsset,
  removeOperatorTicketAsset,
} from './ticket-assets'
export {
  openOperatorTickets,
  operatorControlTickets,
  prepareOperatorTicketAssets,
  listOperatorTicketStates,
  createOperatorTicketState,
  getOperatorTicket,
  listOperatorTickets,
  mutateOperatorTicket,
  searchOperatorTickets,
} from './tickets'
export { TicketSearchCursorInvalid, TicketSearchUnsupported } from '../ports/tickets/search'
export { cancelTicketStart, controlTicketStart, requestTicketStart } from './ticket-start'
export type { TicketStartCancelled, TicketStartRequested } from './ticket-start'
export type { OperatorSandboxService } from './sandbox'
export {
  createOperatorSandboxResolver,
  SandboxUnavailableError,
  type OperatorSandboxResolver,
  type OperatorSandboxResolverOptions,
  type SandboxRequestCredentials,
  type SandboxUnavailableReason,
} from './sandbox-resolver'
export * from './presentation'

/**
 * Hosted operator-server composition. The moved server (in
 * `@defrex/autobuild-hosted-store-service`) builds its routes from these core
 * primitives; they are re-exported here so the hosted package needs no core
 * internals. Deliberately not a general public API — do not grow it for
 * core-internal convenience.
 */
export {
  BuildControlError,
  controlBuild,
  type BuildControlAction,
  type BuildControlResult,
} from '../cli/build-control'
export {
  BulkWalkError,
  bulkControlRepository,
  type BulkControlSummary,
} from '../cli/bulk-control'
export { effectiveStatus } from '../cli/dashboard/model'
export { reduceBuild } from '../kernel/reducer'
export { TicketOperationError } from '../ports/tickets/operations'
export { humanActor, type Via } from '../events/envelope'
export type { HarvestStatusView } from '../cli/harvest'
export { OPERATOR_PRESENCE_UNAVAILABLE } from '../cli/repository-status'
export type { RepositoryOperatorStatus, RepositoryStatus } from '../cli/repository-status'
export type { BuildSummary } from '../cli/status'
export type { SessionRecord } from '../store/types'

export {
  effectiveConfig,
  selectEffectiveConfig,
  findEffectiveConfigRef,
  decodeEffectiveConfig,
} from './query'

export { ticketStateCreateRequestSchema } from './protocol'

export { readBuildFacts } from '../store/reduced-reads'

export { listOperatorLandings } from './landings'
export { readTicketTree, getOperatorTicketTree } from './tickets'

export { requestNodeRestack } from './restack'
export {
  reviseObjective,
  settleUnmeasuredAttempt,
  showObjective,
  stopObjective,
  objectiveView,
  type ObjectiveView,
} from './optimization'

export { clearForgeDegradation } from './control'

export { readRepositoryAttentionPage, REPOSITORY_EVENTS_PAGE } from './repository-events'
export {
  dispatcherAttention,
  getOperatorAttention,
  repositoryEventResolution,
  waitingReasons,
  type OperatorAttention,
  type Resolution,
} from './attention'
export { repositoryNeedsAttention } from '../cli/attention'
export {
  contextIndex,
  contextInstructions,
  contextPromptMessages,
  contextPrompts,
  contextSource,
  promptLabel,
  readContextFile,
  type CanonicalSkillBundle,
  type ContextEntry,
  type ContextIndex,
  type ContextPrompt,
  type ContextReadResult,
} from './agent-context-serve'
export { registerContextPrompts, type ContextPromptSource } from './context-prompts'
