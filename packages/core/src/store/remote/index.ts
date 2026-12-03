export type { StoredEvent } from '../../events/compatibility'
// Client half + shared wire vocabulary for the remote BuildStore (SPEC §7.2).
// The HTTP server half ships in `@defrex/autobuild-hosted-store-service`;
// this barrel is what a local CLI and the hosted package both build against.
export { AuthError, RemoteBuildStore } from './client'
export type { RemoteBuildStoreOptions, RemoteStoreIdentity } from './client'
export { mintToken, tokenResource, verifyToken } from './token'
export type {
  OperatorTokenScope,
  InternalOperatorTokenScope,
  AdminTokenScope,
  TokenScope,
  DelegatedTokenScope,
} from './token'
export {
  CATALOG_IDENTITY_HEADER,
  REDUCER_VALUE_PROJECTION_HEADER,
  AUTOBUILD_VERSION,
  AUTOBUILD_VERSION_HEADER,
  REMOTE_STORE_PROTOCOL_VERSION,
  REMOTE_STORE_PROTOCOL_VERSION_HEADER,
} from './version'
// Diagnostic caller attribution: clients send it, the hosted service parses
// and logs it, nothing authorizes on it.
export {
  STORE_CALLER_HEADER,
  encodeStoreCaller,
  parseStoreCaller,
  sanitizeCallerValue,
  storeCallerHeaders,
} from '../caller-attribution'
export type { StoreCaller } from '../caller-attribution'
// The whole wire protocol: schemas, error vocabulary, and the placeholder-ref
// deposit convention. The protocol servers (hosted package) compose these;
// clients parse them for feedback.
export * from './protocol'
// Event vocabulary the wire envelopes and the server's D6 mapping rely on.
export { EventValidationError } from '../../events/catalog'
export type { Via } from '../../events/envelope'
export type { SessionEvent, SessionEventWrite } from '../../events/sessions'
export type {
  RepositoryEvent,
  RepositoryEventWrite,
} from '../../events/repository'
export { SNAPSHOT_REDUCER_NAME } from '../snapshots'
export type { ReducerSnapshot, SnapshotScope } from '../snapshots'

export * from './compatibility'

// The changed-builds feed and paged build listing: argument parsing the
// server shares with every adapter, and the client's typed capability error.
export {
  BuildFeedUnsupportedError,
  BuildFeedValidationError,
  parseBuildPageFilterParams,
  parseBuildPageLimitParam,
  parseChangePosition,
  parseMergedBuildWindowParams,
} from '../build-feed'
export {
  parseRelatedBuildQueryParams,
  parseWorkBuildQueryParams,
  resolveSlotIdle,
} from '../wake-index'
export type {
  RelatedBuildQuery,
  ResolvedWorkBuildQuery,
  SlotIdleVerdict,
  WorkBuildQuery,
} from '../wake-index'
export { landingEntry, landingQueryBody, resolveLandingQuery } from '../landing-index'
export type { LandingEntry, LandingQuery } from '../landing-index'

export {
  creationBuildSlug,
  projectBuildSlugBase,
} from '../../kernel/build-creation'

export { delegateCredential } from './credentials'

export { reduceBuild } from '../../kernel/reducer'
export { reduceHarvest } from '../../kernel/harvest'

export {
  readReducerValue,
  resolveReducerValue,
  reducerValueRequestSchema,
  reducerValueSchema,
} from '../reducer-values'
export type {
  ReducerValue,
  ReducerValueRequest,
  ReducerValueStorage,
  ValueCacheRow,
} from '../reducer-values'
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
} from '../rollups'
export type {
  ResolvedRollup,
  RollupAdvance,
  RollupReads,
  RollupRow,
  RollupStorage,
} from '../rollups'
export type { ReducerValueScope, RollupScope } from '../snapshots'

export type {
  BuildDelegationFacts,
  HarvestDelegationFacts,
} from '../../kernel/service-facts'

export { delegationFactKey } from '../../kernel/service-facts'
export {
  appendJudgePreference,
  JudgePreferenceContentionError,
  judgeLifecycleFacts,
  judgeScopeRefusal,
  judgeWriteRefusal,
  type JudgeScope,
} from '../judge-authority'

export { assertPublicSnapshotReducer } from '../snapshots'

export {
  validateForgeDegradation,
  validateForgeResetHorizon,
  FORGE_RESET_EVENT_TYPES,
  MAX_FORGE_DEGRADATION_MS,
} from '../../events/forge-degradation-policy'

export * from './released-clients'

export { StoreWriteTooLargeError } from './errors'
export {
  dispatchPlacementSchema,
  dispatchPlacementReducer,
} from '../../kernel/dispatch-placement'
export type { DispatchPlacement } from '../../kernel/dispatch-placement'
export { dispatchPlacementFactSchema } from '../../events/repository'
export type { DispatchPlacementFact } from '../../events/repository'

export { readDispatchPlacement } from '../reduced-reads'
export * from '../event-reads'

// Sizes the dispatcher's agent-context deposits are held to; the hosted
// service's artifact ceiling must admit both.
export {
  AGENT_CONTEXT_CACHE_SLOT_PAYLOAD,
  AGENT_CONTEXT_MAX_BYTES,
} from '../agent-context'

export { repoReadiness, type RepoReadiness } from '../readiness'
