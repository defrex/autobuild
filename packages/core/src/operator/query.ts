import { normalizeEffectiveConfigArtifact } from '../config/effective-artifact'
import { enrichDrainingRow, projectHandoffs } from '../cli/dashboard/handoff'
import { repositoryQueueDepth } from '../cli/dashboard/header'
import {
  enrichIntegrationRows,
  unresolvedIntegrationRecords,
} from '../cli/dashboard/integration-row'
import {
  dispatchCapacity,
  startClaimDemand,
  urgentClaimDemand,
  type CapacityBuild,
} from '../kernel/dispatch-capacity'
import { landingRestackDue } from '../kernel/engine'
import { capacityBuildFromFacts } from '../kernel/capacity-build'
import { forgeReadinessWarnings } from '../kernel/dispatch-status'
import { readBuildDigests } from '../store/reduced-reads'
import {
  readBuildFacts,
  readRepositoryFacts,
  type RepositoryReadFacts,
} from '../store/reduced-reads'
import { readDispatcherLiveness } from '../cli/dispatcher-liveness'
import { composeBuildConfig } from '../config/live'
import type { PipelineSourceMeta } from '../config/pipeline-source'
import {
  configSchema,
  orchestratorEnabled,
  type Config,
  type OrchestratorHost,
} from '../config/schema'
import {
  BUILD_EFFECTIVE_CONFIG_ARTIFACT,
  parseBuildConfigMetadata,
  parseEffectiveBuildConfig,
} from '../processes/build-execution-state'
import type { Artifact } from '../store/types'
import {
  detailFromFacts,
  statusFilter,
  summarizeFrom,
  type BuildDetail,
  type BuildSummary,
} from '../cli/status'
import {
  repositoryStatusFromFacts,
  localOverridesFromArtifact,
  readHeldEffectiveConfig,
  readRepositoryCapacity,
  type RepositoryStatus,
} from '../cli/repository-status'
import { projectHarvestStatus, type HarvestStatusView } from '../cli/harvest'
import {
  buildDashboardFromProjected,
  effectiveStatus,
  projectBuildFromFacts,
  type DashboardBuild,
  type DashboardModel,
} from '../cli/dashboard/model'
import type { BuildState } from '../kernel/reducer'
import { DISPATCHER_EFFECTIVE_CONFIG_ARTIFACT } from '../store/retention'
import { reduceDispatchStatus } from '../kernel/dispatch-status'
import type { RepoViewStore } from '../processes/repo-view'
import { withOperatorView } from './read-view'
import { doneEscalatedBuilds } from './done-escalations'
import type { RepositoryEvent } from '../events/repository'
import type { BuildRecord, BuildStore, Clock } from '../store/types'

export type BuildListScope = 'active' | 'queued' | 'all'

export class OperatorQueryError extends Error {
  constructor(
    readonly code:
      | 'not-found'
      | 'effective-config-unavailable'
      | 'no-dispatcher-run'
      | 'external-ticket-source',
    message: string,
  ) {
    super(message)
    this.name = 'OperatorQueryError'
  }
}

export async function listOperatorBuilds(opts: {
  store: BuildStore
  repo: string
  scope: BuildListScope
  now: Date
}): Promise<BuildSummary[]> {
  return withOperatorView(opts.store, opts.repo, 'builds', (view) => listFromView(view, opts))
}

/** A node's provisioning marker, for capacity; a leaf reads none. */
async function nodeProvisioning(
  view: RepoViewStore,
  slug: string,
  state: BuildState,
): Promise<{ provisioning: boolean; provisioningSeq?: number }> {
  if (state.kind !== 'node') return { provisioning: false }
  const marker = (await readBuildFacts(view, slug)).value.provisionMarker
  return marker === undefined
    ? { provisioning: false }
    : { provisioning: true, provisioningSeq: marker.seq }
}

async function listFromView(
  view: RepoViewStore,
  opts: { repo: string; scope: BuildListScope; now: Date },
): Promise<BuildSummary[]> {
  const statuses = new Set(statusFilter(opts.scope === 'all', opts.scope === 'queued'))
  // The active and queued scopes never show a terminal build, so they iterate
  // the store's open-build listing: its cost follows open builds and stays
  // flat as finished builds accumulate. The `--all` scope is an explicit
  // history read and lists every build; its terminal builds are restored from
  // the reducer snapshots the dispatcher leaves at settlement.
  const records =
    opts.scope === 'all'
      ? await view.listBuilds()
      : (await view.listOpenBuilds(opts.repo))
          // The digest's `terminal` follows `reduceBuild`'s terminal rule
          // exactly (pinned in store/digest.test.ts), so `terminal !==
          // undefined` is exactly reduced status `done`/`aborted`, which the
          // active and queued status sets never include. Skipping an aborted
          // build still in cleanup therefore cannot change the summaries.
          .filter(({ digest }) => digest.terminal === undefined)
          .map(({ record }) => record)
  const output: BuildSummary[] = []
  for (const record of records) {
    if (record.repo !== opts.repo) continue
    const facts = await view.buildFacts(record.slug)
    const projected = summarizeFrom(record, facts.state, opts.now, {
      record,
      state: facts.state,
      workspace: facts.workspace !== null,
      // The marker anchors runners launched before durable node admission.
      ...(await nodeProvisioning(view, record.slug, facts.state)),
      restackDue: landingRestackDue(facts.state, facts.log),
    })
    if (statuses.has(projected.status)) output.push(projected)
  }
  return output.sort((a, b) => b.updatedAt.localeCompare(a.updatedAt))
}

async function requireBuild(store: BuildStore, repo: string, slug: string) {
  const record = await store.getBuild(slug)
  if (record === null) throw new OperatorQueryError('not-found', `no build "${slug}" in this store`)
  if (record.repo !== repo) {
    throw new OperatorQueryError('not-found', `unknown build "${slug}"`)
  }
  return record
}

export async function effectiveConfig(
  store: BuildStore,
  repo: string,
  /** The bounded journal, when the caller already holds it (a repository
   * view); otherwise it is read from the store. */
  journal?: RepositoryReadFacts,
): Promise<{
  config: Config
  repositoryEvents: RepositoryReadFacts
  status: ReturnType<typeof reduceDispatchStatus>
}> {
  const repositoryEvents = journal ?? (await readRepositoryFacts(store, repo)).value
  const status = repositoryEvents.status
  if (status?.effectiveConfig === undefined) {
    if (repositoryEvents.config.run === undefined) throw noDispatcherRunError(repo)
    throw new OperatorQueryError(
      'effective-config-unavailable',
      `effective config unavailable for repository "${repo}"`,
    )
  }
  const ref = status.effectiveConfig!
  const artifact = await store.getRepoArtifact(repo, ref.kind, ref.rev)
  if (artifact === null) {
    throw new OperatorQueryError(
      'effective-config-unavailable',
      `effective config ${ref.kind}@${ref.rev} is not retrievable`,
    )
  }
  return {
    config: decodeEffectiveConfig(artifact.content, `${ref.kind}@${ref.rev}`),
    repositoryEvents,
    status,
  }
}

/** No `dispatcher.run-started` is recorded: pipeline configuration is not
 * merely unreadable, it has never existed. */
export function noDispatcherRunError(repo: string): OperatorQueryError {
  return new OperatorQueryError(
    'no-dispatcher-run',
    `effective config unavailable for repository "${repo}": no dispatcher run is recorded`,
  )
}

function latestDispatchConfigStatus(repositoryEvents: RepositoryEvent[]) {
  let latestRun: string | undefined
  for (const event of repositoryEvents) {
    if (event.type === 'dispatcher.run-started') latestRun = event.payload.run
  }
  return latestRun === undefined ? undefined : reduceDispatchStatus(repositoryEvents, latestRun)
}

/** Absence is distinct from a selected reference whose bytes cannot be read. */
export function findEffectiveConfigRef(repositoryEvents: RepositoryEvent[]) {
  return latestDispatchConfigStatus(repositoryEvents)?.effectiveConfig
}

export function selectEffectiveConfig(repositoryEvents: RepositoryEvent[], repo: string) {
  const status = latestDispatchConfigStatus(repositoryEvents)
  if (status === undefined) throw noDispatcherRunError(repo)
  if (status.effectiveConfig === undefined) {
    throw new OperatorQueryError(
      'effective-config-unavailable',
      `effective config unavailable for repository "${repo}"`,
    )
  }
  return status
}

export function decodeEffectiveConfig(content: Uint8Array, label: string): Config {
  let raw: unknown
  try {
    raw = JSON.parse(new TextDecoder().decode(content))
  } catch {
    throw new OperatorQueryError(
      'effective-config-unavailable',
      `effective config ${label} is not valid JSON`,
    )
  }
  const parsed = configSchema.safeParse(normalizeEffectiveConfigArtifact(raw))
  if (!parsed.success) {
    throw new OperatorQueryError(
      'effective-config-unavailable',
      `effective config ${label} is invalid: ${parsed.error.message}`,
    )
  }
  return parsed.data
}

export interface OperatorBuildView {
  detail: BuildDetail
  dashboardRow: DashboardBuild | null
}

interface PinnedProjection {
  config: Config
  revision?: number
  pipelineSource?: PipelineSourceMeta
}

/** Read one build's pinned effective-config artifact (SPEC §16.1): its parsed
 * build-owned sections composed over the live snapshot's deployment-owned
 * ones, plus the artifact's metadata projection. Every row must be projected
 * against the pipeline the build actually runs — the artifact's build-owned
 * sections — never the dispatcher's live base-branch snapshot, which a pinned
 * build may never execute. All read failures are display-only: an absent or
 * malformed artifact degrades to the live config, the pre-pin behavior. */
async function readPinnedConfig(
  store: BuildStore,
  slug: string,
  live: Config,
  pin?: BuildState['verify']['configPin'],
): Promise<PinnedProjection> {
  let artifact: Artifact | null
  try {
    artifact = await store.getArtifact(
      slug,
      pin?.artifact.kind ?? BUILD_EFFECTIVE_CONFIG_ARTIFACT,
      pin?.artifact.rev,
    )
  } catch {
    artifact = null
  }
  if (artifact === null) return { config: live }
  let config: Config
  try {
    config = composeBuildConfig(parseEffectiveBuildConfig(artifact), live)
  } catch {
    config = live
  }
  return { config, ...parseBuildConfigMetadata(artifact) }
}

/** The shared null-row gate (AUT-486 snapshot, AUT-496 getOperatorBuild,
 * AUT-487 digest): `effectiveStatus` maps only `done` outside the visible set
 * (cli/dashboard/model.ts `isVisible`), so `projectBuild` returns null
 * exactly for this state, and a pinned effective-config read for such a
 * build could never be surfaced. A `done` build with an open escalation
 * projects as `blocked`, so it passes this gate and renders a row. One
 * predicate so every consumer cannot diverge from each other or from the row
 * projection: the digest's `terminal` is a third consumer of the same gate —
 * the open listing holds no completed build, and the snapshot reads escalated
 * done builds through the `doneEscalations` rollup instead — so the snapshot
 * skips a finished build's history and pinned-config reads without weakening
 * this predicate as the authority. If cli/dashboard/model.ts ever adds a
 * non-visible status, this predicate must follow — the snapshot
 * byte-identical differential test and the done/aborted query tests pin the
 * coupling. */
function projectsNoDashboardRow(state: BuildState): boolean {
  return effectiveStatus(state) === 'done'
}

/** Attach the effective-config metadata (SPEC §16.1) to a projected row so an
 * operator can see which autobuild.toml the build runs under. */
function decorateWithPinnedMeta(row: DashboardBuild, pinned: PinnedProjection): DashboardBuild {
  if (pinned.revision !== undefined) row.effectiveConfigRev = pinned.revision
  if (pinned.pipelineSource !== undefined) row.pipelineSource = pinned.pipelineSource
  return row
}

export async function getOperatorBuild(opts: {
  store: BuildStore
  repo: string
  slug: string
  now: Date
}): Promise<OperatorBuildView> {
  const record = await requireBuild(opts.store, opts.repo, opts.slug)
  const facts = (await readBuildFacts(opts.store, opts.slug)).value
  const state = facts.state
  const { config, repositoryEvents } = await effectiveConfig(opts.store, opts.repo)
  let dashboardRow: DashboardBuild | null = null
  if (!projectsNoDashboardRow(state)) {
    const pinned = await readPinnedConfig(opts.store, opts.slug, config, state.verify.configPin)
    const row = projectBuildFromFacts(record, state, facts, config, undefined, pinned.config)
    // Implied by the gate; kept as an explicit check (not an assertion) so the
    // code never lies if `effectiveStatus` and `projectBuild` ever drift.
    if (row !== null) {
      dashboardRow = enrichDrainingRow(
        decorateWithPinnedMeta(row, pinned),
        projectHandoffs(repositoryEvents.upgrades).draining,
      )
      if (row.integrationDetail) {
        const records = await opts.store.listBuildsForRepo(opts.repo)
        const digests = await readBuildDigests(opts.store, opts.repo)
        const children: DashboardBuild[] = []
        for (const child of records) {
          if (
            child.repo !== opts.repo ||
            child.slug === row.slug ||
            digests.get(child.slug)?.terminal === 'done'
          )
            continue
          const facts = (await readBuildFacts(opts.store, child.slug)).value
          const projected = projectBuildFromFacts(child, facts.state, facts, config)
          if (projected) children.push(projected)
        }
        dashboardRow = enrichIntegrationRows([dashboardRow, ...children], records)[0]!
      }
    }
  }
  const detail = detailFromFacts(
    record,
    facts,
    opts.now,
    undefined,
    undefined,
    undefined,
    capacityBuildFromFacts(record, facts),
  )
  if (dashboardRow && detail.slot) dashboardRow.slot = detail.slot
  return { detail, dashboardRow }
}

export async function getRepositoryStatus(
  store: BuildStore,
  repo: string,
  now = new Date(),
): Promise<RepositoryStatus> {
  return withOperatorView(store, repo, 'journal', async (view) => {
    const { dispatcher } = await readDispatcherLiveness(store, repo, now)
    const facts = (await readRepositoryFacts(view, repo)).value
    const status = repositoryStatusFromFacts(repo, facts, dispatcher, now)
    const held = await readHeldEffectiveConfig(store, repo, facts, dispatcher)
    const capacity = await readRepositoryCapacity(store, repo, facts, held, now)
    const localOverrides = localOverridesFromArtifact(held)
    return {
      ...status,
      ...(capacity ? { capacity } : {}),
      ...(localOverrides ? { localOverrides } : {}),
    }
  })
}

export async function getHarvestStatus(
  store: BuildStore,
  repo: string,
): Promise<HarvestStatusView> {
  return withOperatorView(store, repo, 'journal', async (view) =>
    projectHarvestStatus(repo, view.repositoryFacts()),
  )
}

export interface OperatorDashboardSnapshot {
  generatedAt: string
  model: DashboardModel
  settingsHeader: {
    intake: boolean
    repositoryPaused: boolean
    defaultAutoMerge: boolean
    harvestPaused: boolean
  }
}

export async function getOperatorDashboard(opts: {
  store: BuildStore
  repo: string
  clock: Clock
}): Promise<OperatorDashboardSnapshot> {
  return withOperatorView(opts.store, opts.repo, 'builds', (view) => dashboardFromView(view, opts))
}

async function dashboardFromView(
  view: RepoViewStore,
  opts: { repo: string; clock: Clock },
): Promise<OperatorDashboardSnapshot> {
  const facts = view.repositoryFacts()
  // Only the absence of any run is an empty state; a run whose configuration
  // is missing or unreadable still fails below. This branch reads nothing
  // more: no build can exist before a dispatcher claims one.
  if (facts.config.run === undefined) return noDispatcherRunSnapshot(opts.repo, facts, opts.clock)
  const { config, repositoryEvents, status } = await effectiveConfig(view, opts.repo, facts)
  // The open-build listing covers every build that can render a row or hold
  // capacity (AUT-487, #1230): settled builds are never read, so the
  // snapshot's traffic stays flat as finished builds accumulate. Row-rendering
  // builds derive from the repository view's reducer snapshots plus a delta
  // read (AUT-650); every snapshot is a cache the event log regenerates, so
  // the response equals a full replay's.
  const open = await view.listOpenBuilds(opts.repo)
  const records = open.map(({ record }) => record)
  const projected: DashboardBuild[] = []
  const capacityBuilds: CapacityBuild[] = []
  for (const { record, digest } of open) {
    if (record.repo !== opts.repo) continue
    // The listing holds no completed build; the guard keeps the row gate
    // explicit should a store ever answer one.
    if (digest.terminal === 'done') continue
    // Both query surfaces share the `projectsNoDashboardRow` gate (AUT-486
    // snapshot, AUT-496 detail query): a build that projects no row —
    // `effectiveStatus` maps only `done` outside the visible set — never
    // reads its pinned effective-config artifact, because the read result
    // could never be surfaced. The digest already excluded `done` builds
    // above; the gate stays as the authority for the row projection so the
    // digest and the reducer cannot silently diverge. Every row-rendering
    // build still gets its facts and pinned pipeline.
    const facts = await view.buildFacts(record.slug)
    capacityBuilds.push({
      record,
      state: facts.state,
      workspace: facts.workspace !== null,
      ...(await nodeProvisioning(view, record.slug, facts.state)),
      restackDue: landingRestackDue(facts.state, facts.log),
    })
    if (projectsNoDashboardRow(facts.state)) continue
    const pinned = await readPinnedConfig(view, record.slug, config, facts.state.verify.configPin)
    const row = projectBuildFromFacts(
      record,
      facts.state,
      { dashboard: facts.dashboard, log: facts.log, deferral: facts.deferral },
      config,
      undefined,
      pinned.config,
    )
    if (row !== null) projected.push(decorateWithPinnedMeta(row, pinned))
  }
  // A done build with an open escalation renders a row until it is
  // acknowledged, through the `doneEscalations` rollup; it holds no slot.
  const openSlugs = new Set(open.map(({ record }) => record.slug))
  for (const { record, facts } of await doneEscalatedBuilds(view, opts.repo, openSlugs)) {
    const pinned = await readPinnedConfig(view, record.slug, config, facts.state.verify.configPin)
    const row = projectBuildFromFacts(
      record,
      facts.state,
      { dashboard: facts.dashboard, log: facts.log, deferral: facts.deferral },
      config,
      undefined,
      pinned.config,
    )
    if (row !== null) projected.push(decorateWithPinnedMeta(row, pinned))
  }
  // The pure core writes nothing — a snapshot performs no store writes and
  // never creates or locks the repository record.
  const warningLines = [
    ...status.roleWarnings,
    ...forgeReadinessWarnings(status),
    ...(status.warningNotice !== undefined ? [status.warningNotice] : []),
  ]
  const capacityProjection = dispatchCapacity(capacityBuilds, config.capacity, opts.clock(), {
    urgentClaims: urgentClaimDemand(repositoryEvents),
    openPrs: {
      policy: config.policy,
      engaged: repositoryEvents.openPrBackpressure !== undefined,
    },
    startRequests: startClaimDemand(repositoryEvents),
  })
  const model = buildDashboardFromProjected(
    enrichIntegrationRows(projected, await integrationRecords(view, opts.repo, projected, records)),
    {
      repo: opts.repo,
      queued: repositoryQueueDepth(repositoryEvents),
      activeCount: capacityProjection.occupied,
      capacityProjection,
      capacity: config.capacity,
      ...(status.triage !== undefined ? { triage: status.triage } : {}),
      ...(status.availableUpgrade !== undefined
        ? { availableUpgrade: status.availableUpgrade }
        : {}),
      ...(warningLines.length > 0 ? { warningLines } : {}),
    },
    repositoryEvents,
  )
  return dashboardSnapshot(model, opts.clock)
}

/** The records `enrichIntegrationRows` resolves node children against: the
 * open records, plus the settled child builds a rendered node row still needs
 * for a ticket identity or title. The extra reads are bounded by the rendered
 * rows' own unresolved children, never by repository history. */
async function integrationRecords(
  view: RepoViewStore,
  repo: string,
  rows: readonly DashboardBuild[],
  open: readonly BuildRecord[],
): Promise<BuildRecord[]> {
  const wanted = unresolvedIntegrationRecords(rows, new Set(open.map((record) => record.slug)))
  if (wanted.length === 0) return [...open]
  const settled = await Promise.all(wanted.map((slug) => view.getBuild(slug)))
  return [
    ...open,
    ...settled.filter((record): record is BuildRecord => record !== null && record.repo === repo),
  ].sort((a, b) => a.createdAt.localeCompare(b.createdAt) || a.slug.localeCompare(b.slug))
}

/** The dashboard of a repository with no recorded dispatcher run: repository
 * controls reduce from the journal, pipeline configuration is unknown. */
function noDispatcherRunSnapshot(
  repo: string,
  facts: RepositoryReadFacts,
  clock: Clock,
): OperatorDashboardSnapshot {
  const model: DashboardModel = {
    ...buildDashboardFromProjected(
      [],
      { repo, queued: repositoryQueueDepth(facts), activeCount: 0, capacity: 0 },
      facts,
    ),
    configuration: 'no-dispatcher-run',
  }
  return dashboardSnapshot(model, clock)
}

function dashboardSnapshot(model: DashboardModel, clock: Clock): OperatorDashboardSnapshot {
  return {
    generatedAt: clock().toISOString(),
    model,
    settingsHeader: {
      intake: !model.drained,
      repositoryPaused: model.repositoryPaused,
      defaultAutoMerge: model.defaultAutoMerge,
      harvestPaused: model.harvestPaused,
    },
  }
}

/** A deposited sandbox-gate config artifact is unreadable or invalid. */
export class OrchestratorConfigError extends Error {
  constructor(message: string) {
    super(message)
    this.name = 'OrchestratorConfigError'
  }
}

/** The sandbox gate's answer for one repository: its latest deposited
 * effective config when that config enables `[orchestrator]` for the given
 * host, else the reason the gate is closed. */
export type OrchestratorGate =
  | { enabled: true; config: Config; revision: number }
  | { enabled: false; reason: 'no-effective-config' | 'orchestrator-disabled' }

/** Read the sandbox gate from the repository's LATEST deposited effective
 * config, resolving `[orchestrator].enabled` for `host` through
 * `orchestratorEnabled` (an unset value is enabled on a hosted deployment).
 * Bounded: one repository read plus the latest artifact row and its blob,
 * never a listing of every revision. Throws `OrchestratorConfigError` when
 * the latest deposit is unreadable or invalid. */
export async function readOrchestratorGate(
  store: BuildStore,
  repo: string,
  host: OrchestratorHost,
): Promise<OrchestratorGate> {
  // A repository the store has no record for has no deposited artifact and
  // no dispatcher history: sandbox tools are disabled there.
  if ((await store.getRepo(repo)) === null) return { enabled: false, reason: 'no-effective-config' }
  const artifact = await store.getRepoArtifact(repo, DISPATCHER_EFFECTIVE_CONFIG_ARTIFACT)
  if (artifact === null) return { enabled: false, reason: 'no-effective-config' }
  const label = `${artifact.meta.kind}@${artifact.meta.revision}`
  let raw: unknown
  try {
    raw = JSON.parse(new TextDecoder().decode(artifact.content))
  } catch {
    throw new OrchestratorConfigError(`effective config ${label} is not valid JSON`)
  }
  const parsed = configSchema.safeParse(normalizeEffectiveConfigArtifact(raw))
  if (!parsed.success) {
    throw new OrchestratorConfigError(
      `effective config ${label} is invalid: ${parsed.error.message}`,
    )
  }
  return orchestratorEnabled(parsed.data, host)
    ? { enabled: true, config: parsed.data, revision: artifact.meta.revision }
    : { enabled: false, reason: 'orchestrator-disabled' }
}

/** Whether a repository-scoped binding lists `sandbox.*` for `repo`: the
 * same bounded gate read as a sandbox call (one repository read plus the
 * latest effective-config artifact), with an unusable deposit reading as
 * closed. Uses the hosted default for an unset enabled value. Listing never reads events or every revision. */
export async function sandboxToolsListed(store: BuildStore, repo: string): Promise<boolean> {
  try {
    return (await readOrchestratorGate(store, repo, 'hosted')).enabled
  } catch (error) {
    if (error instanceof OrchestratorConfigError) return false
    throw error
  }
}

/** Resolve the sandbox gate for `host` from the latest effective config;
 * no deposit or a closed gate returns null. */
export async function orchestratorConfig(
  store: BuildStore,
  repo: string,
  host: OrchestratorHost,
): Promise<Config | null> {
  const gate = await readOrchestratorGate(store, repo, host)
  return gate.enabled ? gate.config : null
}
