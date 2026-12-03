import { ForgeRequestDeferred } from '../ports/forge-request-context'
import { currentStoreCaller, type StoreCaller, withStoreCaller } from '../store/caller-attribution'
import { readBuildFacts, readRepositoryFacts } from '../store/reduced-reads'
import { missingAccountCredentials, MissingAccountCredentialsError } from '../accounts/availability'
import {
  flaggedWorkspaceSweepReadBudget,
  parkedSweepReadBudget,
  ticketWaitIdleReadBudget,
  optimizationProposerReadBudget,
  provisionContinuationGuardReadBudget,
  deferredWorkReadBudget,
  passStateReadBudget,
  identityCoverageReadBudget,
  webhookSafetyPollReadBudget,
  boundedDispatchStagesReadBudget,
  teardownAdoptionReadBudget,
  sampledMeasurementReadBudget,
} from '../testing/reduced-read-budget'
import { commandObjective } from '../kernel/generators/optimization-log'
import { leafTransaction } from '../kernel/generators/leaf-restack-log'
import { historicalEffectiveConfig } from '../config/effective-artifact.fixture'
import { GitHubForge } from '../ports/forge/github'
import { GitHubApiError, type GitHubRequest } from '../ports/forge/github-transport'
import { buildNeedsAttention, mergeDecision } from '../cli/attention'
import { decideNext, decideNextFromFacts } from '../kernel/engine'
import {
  dispatchCapacity,
  epilogueLeaf,
  settlementKey,
  type CapacityBuild,
  type SlotState,
} from '../kernel/dispatch-capacity'
import { expectSlotAgreement } from '../testing/slot-agreement'
import { listOperatorBuilds } from '../operator/query'
import { requestTicketStart } from '../operator/ticket-start'
import {
  createdPriorityFields,
  prioritySetPayload,
  type StartTier,
} from '../ports/tickets/priority'
import type { TicketPriority } from '../ports/types'
import { buildPriority } from '../kernel/dispatch-capacity'
import { projectBuildFromFacts } from '../cli/dashboard/model'
import { abWait } from '../cli/wait'
import { publicationPending } from './publication-state'
import { RepoViewStore } from './repo-view'
import {
  BUILD_EFFECTIVE_CONFIG_ARTIFACT,
  effectiveBuildConfigContent,
} from './build-execution-state'
import { controlBuild } from '../cli/build-control'
/**
 * Dispatcher tests (SPEC §3.3, §6.3, §12, §15.7 D1, §15.6-C): memory store +
 * all fakes, sequentialIds + manualClock — deterministic and offline.
 */
import { describe, expect, test } from 'bun:test'
import { mkdtemp, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { bulkControlRepository } from '../cli/bulk-control'
import { parseConfig } from '../config/load'
import type { Config } from '../config/schema'
import type { AbEvent, EventEnvelope, EventWrite } from '../events/catalog'
import type { EventPayload, EventType } from '../events/payloads'
import { PASS_STAGE_NAMES, type RepositoryEvent } from '../events/repository'
import { DISPATCHER, KERNEL, agentActor, humanActor } from '../events/envelope'
import { waitGuidance } from '../kernel/ticket-wait'
import { sequentialIds } from '../ids'
import { pendingAutoMerge, recordAutoMergeDeferralObservation } from '../kernel/auto-merge'
import { reduceBuild } from '../kernel/reducer'
import type { WorkspaceBase } from '../ontology'
import { FakeForge } from '../ports/forge/fake'
import { FakeTicketSource } from '../ports/tickets/fake'
import { LinearTicketSource } from '../ports/tickets/linear'
import {
  ForgeFailure,
  NoCommitsBetweenBranchesError,
  TicketClaimBlockedError,
  type TicketClaimOptions,
  TicketSourceRateLimitError,
  WorkspaceCleanupRequired,
} from '../ports/types'
import { RepositoryAuthorityLapsed } from '../cli/repo-lease'
import { recordInfrastructureFailure } from './infrastructure-failure-budget'
import type { Forge, Ticket, WorkspaceFenceOutcome, WorkspaceProvider } from '../ports/types'
import {
  WorkspaceRecoveryDeferred,
  WorkspaceRecoveryStepError,
} from '../ports/workspace/recovery-step'
import type { BuildExecution } from '../ports/workspace/build-execution'
import { FakeWorkspaceProvider } from '../ports/workspace/fake'
import type { Exec } from '../ports/workspace/git-worktree'
import { MemoryBuildStore } from '../store/memory'
import { BuildFeedUnsupportedError } from '../store/build-feed'
import { textContent, type BuildStore, type NewBuildInput } from '../store/types'
import { creationBuildSlug, projectBuildSlugBase } from '../kernel/build-creation'
import { manualClock } from '../testing/fixed'
import { withFailingRepoAppend } from '../testing/store-failures'
import {
  Dispatcher,
  SWEEP_PIN_CACHE_CAPACITY,
  emptyTickReport,
  type DispatcherOpts,
  type LaunchRunnerResult,
} from './dispatcher'

const REPO = '/repos/origin'
const BASE_SHA = 'a'.repeat(40)

/** Conforming per the spec standard's checkable core (docs/spec-standard.md). */
const CONFORMING_BODY = [
  'Login attempts are currently unlimited; throttle repeated failures.',
  '',
  '## Acceptance criteria',
  '',
  '- a sixth failed login within five minutes returns 429',
  '',
  '## Out of scope',
  '',
  '- captcha',
  '',
].join('\n')

function readyTicket(id: string, over: Partial<Omit<Ticket, 'ref'>> = {}): Ticket {
  const title = over.title ?? 'Add rate limiting'
  return {
    revision: 'fixture',
    ref: { source: 'fake', id, title },
    ...(over.kind !== undefined ? { kind: over.kind } : {}),
    ...(over.target !== undefined ? { target: over.target } : {}),
    ...(over.creationKey !== undefined ? { creationKey: over.creationKey } : {}),
    title,
    body: over.body ?? CONFORMING_BODY,
    state: over.state ?? 'Ready',
    resolved: over.resolved ?? over.state === 'Done',
    labels: over.labels ?? ['autobuild'],
    ...(over.blockedBy !== undefined ? { blockedBy: over.blockedBy } : {}),
    ...(over.issueLinks !== undefined ? { issueLinks: over.issueLinks } : {}),
    ...(over.priority !== undefined ? { priority: over.priority } : {}),
  }
}

/**
 * `[tickets].readyState` is required. These harness tests seed `readyTicket`s
 * in "Ready", so unrelated fixtures get that state inserted into an existing
 * `[tickets]` table or receive the minimal file-source table. A fixture that
 * sets its own readyState is left untouched.
 */
function withReadyState(toml: string): string {
  // Older dispatcher scenarios explicitly wait for consent. Policy-default
  // behavior is covered by the landing-policy and declarative scenarios.
  if (!/(?:\[\[landing\]\]|^landing\s*=)/m.test(toml))
    toml = `${toml}\n[[merge]]\nmode = "consent"\n`
  if (/(^|\n)\s*readyState\s*=/.test(toml)) return toml
  if (/(^|\n)\[tickets\]/.test(toml)) {
    return toml.replace(/(^|\n)(\[tickets\][^\n]*\n)/, `$1$2readyState = "Ready"\n`)
  }
  return `${toml}${toml.endsWith('\n') || toml.length === 0 ? '' : '\n'}[tickets]\nsource = "file"\nreadyState = "Ready"\n`
}

function harness(
  opts: {
    missingAccounts?: () => import('../accounts/availability').MissingAccountCredential[]
    clock?: ReturnType<typeof manualClock>
    tickets?: Ticket[]
    toml?: string
    authorSpec?: (ticket: Ticket) => Promise<string | null>
    nameSlug?: (spec: string, signal: AbortSignal) => Promise<string | null>
    opts?: DispatcherOpts
    /** Wrap the fake ticket source — e.g. to make dependencyStates throw. */
    wrapTickets?: (source: FakeTicketSource) => FakeTicketSource
    startHarvest?: () => void
    activeHarvestExecutions?: () => ReadonlySet<string>
    launchResult?: LaunchRunnerResult
    onLaunch?: (slug: string, store: BuildStore) => Promise<void> | void
    workspaceBase?: WorkspaceBase
    prAttachments?: boolean
    dispatchForge?: Forge
    forge?: FakeForge
    exec?: Exec
    /** Mutable dispatcher snapshot used by hot-reload boundary tests. */
    repairBuildConfig?: (slug: string) => Promise<void>
    getConfig?: () => Config
    /** A store to dispatch over instead of a fresh in-memory one — the seam
     * the restart tests use to hand a second Dispatcher a reopened store. */
    store?: BuildStore
    workspaceProvider?: WorkspaceProvider
    retiredWorkspaces?: readonly WorkspaceProvider[]
    /** Present the harness fake under another provider name, for facts that
     * name a specific provider (the dispatcher routes by that name). */
    workspaceName?: string
    /** Physical checkout path, distinct from the store identity — the seam
     * the identity-split tests use (deps.repo as origin URL, checkout as
     * the local path). */
    checkout?: string
    /** Store identity override — an origin URL for the identity-split
     * tests; defaults to the origin-less path fixture. */
    repo?: string
    /** Explicit normalized origin for checkoutless dispatch. */
    repoOrigin?: string
    /** Trusted publication settlement seam (AUT-328 release guard). */
    settlePublication?: (slug: string) => Promise<void>
    orchestratorHost?: 'hosted' | 'local'
  } = {},
) {
  const clock = opts.clock ?? manualClock()
  const store = opts.store ?? new MemoryBuildStore({ clock })
  const fakeTickets = new FakeTicketSource(opts.tickets ?? [])
  const tickets = opts.wrapTickets ? opts.wrapTickets(fakeTickets) : fakeTickets
  const workspaces = new FakeWorkspaceProvider({
    root: '/ws',
    mode: 'logical',
    base: opts.workspaceBase ?? { source: 'remote', sha: BASE_SHA },
  })
  const forge =
    opts.forge ??
    new FakeForge({
      ...(opts.prAttachments === true ? { prAttachments: true } : {}),
    })
  if (!opts.forge) forge.seedBranch('main', BASE_SHA)
  const launches: string[] = []
  const execCalls: string[][] = []
  const execCwds: (string | undefined)[] = []
  const exec: Exec = async (cmd, execOpts) => {
    execCalls.push(cmd)
    execCwds.push(execOpts.cwd)
    return (
      opts.exec?.(cmd, execOpts) ??
      // Head path facts: the destination is the merge base and nothing changed.
      (cmd[1] === 'merge-base' && cmd[2] !== '--is-ancestor'
        ? { stdout: `${cmd[2]}\n`, stderr: '', exitCode: 0 }
        : cmd[1] === 'diff' && cmd[2] === '--no-renames'
          ? { stdout: '', stderr: '', exitCode: 0 }
          : { stdout: `${BASE_SHA}\trefs/heads/main\n`, stderr: '', exitCode: 0 })
    )
  }
  const dispatcher = new Dispatcher({
    store,
    tickets,
    workspaces:
      opts.workspaceProvider ??
      (opts.workspaceName === undefined
        ? workspaces
        : new Proxy(workspaces, {
            get: (target, key, receiver) =>
              key === 'name' ? opts.workspaceName : Reflect.get(target, key, receiver),
          })),
    ...(opts.retiredWorkspaces === undefined ? {} : { retiredWorkspaces: opts.retiredWorkspaces }),
    forge: opts.dispatchForge ?? forge,
    missingAccounts: opts.missingAccounts,
    config: parseConfig(withReadyState(opts.toml ?? '')),
    ...(opts.orchestratorHost !== undefined ? { orchestratorHost: opts.orchestratorHost } : {}),
    ...(opts.getConfig !== undefined ? { getConfig: opts.getConfig } : {}),
    ...(opts.repairBuildConfig ? { repairBuildConfig: opts.repairBuildConfig } : {}),
    repo: opts.repo ?? REPO,
    ...(opts.repoOrigin !== undefined ? { repoOrigin: opts.repoOrigin } : {}),
    ...(opts.checkout !== undefined ? { checkout: opts.checkout } : {}),
    exec,
    launchRunner: async (slug) => {
      await opts.onLaunch?.(slug, store)
      launches.push(slug)
      return opts.launchResult ?? 'scheduled'
    },
    ...(opts.authorSpec ? { authorSpec: opts.authorSpec } : {}),
    ...(opts.nameSlug ? { nameSlug: opts.nameSlug } : {}),
    ...(opts.startHarvest ? { startHarvest: opts.startHarvest } : {}),
    ...(opts.settlePublication ? { settlePublication: opts.settlePublication } : {}),
    ...(opts.activeHarvestExecutions !== undefined
      ? { activeHarvestExecutions: opts.activeHarvestExecutions }
      : {}),
    ids: sequentialIds(),
    clock,
    ...(opts.opts ? { opts: opts.opts } : {}),
  })
  return { clock, store, tickets, workspaces, forge, launches, execCalls, execCwds, dispatcher }
}

type Harness = ReturnType<typeof harness>

/** The slot state the status surfaces report for one build, after proving it
 * agrees with the dispatcher's own capacity projection (#1341): `held` is
 * counted in occupancy and `requested` is a waiter. */
async function reportedSlot(h: Pick<Harness, 'store' | 'clock'>, slug: string) {
  // A fresh dispatcher over the same store: a running one caches its build
  // listing for the tick.
  const { dispatcher } = harness({ store: h.store, clock: h.clock })
  const builds = await (
    Reflect.get(dispatcher, 'capacityBuilds') as () => Promise<CapacityBuild[]>
  ).call(dispatcher)
  const capacity = dispatchCapacity(builds, 1, h.clock())
  expectSlotAgreement(builds, h.clock(), capacity)
  const listed = await listOperatorBuilds({
    store: h.store,
    repo: REPO,
    scope: 'all',
    now: h.clock(),
  })
  const reported = listed.find((summary) => summary.slug === slug)?.slot
  // A build the measurement omitted carries an idle verdict (#1511): it
  // holds and requests nothing, so it reports none (or nothing once done).
  const measured = builds.some((build) => build.record.slug === slug)
  const idle: SlotState | undefined = reported === undefined ? undefined : { state: 'none' }
  expect({ slug, reported }).toEqual({
    slug,
    reported: measured ? capacity.slots?.[slug] : idle,
  })
  return reported
}

/** Seed a build's log directly — the janitor/sweep read events, not history
 * of how they got there (state is a reduction, §3.4). Mirrors dispatch (§12):
 * created → provisioned → spec imported (every dispatched build has a spec
 * before its runner launches), then attached. */
async function seedBuild(
  h: Harness,
  opts: {
    slug?: string
    baseBranch?: string
    ticketId?: string
    ticketSource?: string
    repo?: string
    workspace?: boolean
    workspaceRef?: string
    workspacePath?: string
    /** Provider recorded on the provisioned fact; defaults to the harness fake. */
    workspaceProvider?: string
    /** Remote publication marker recorded on the provisioned fact; defaults to
     * absent so unmodified seeds keep exercising the legacy fallback. */
    workspaceRemote?: boolean
    attached?: boolean
    targetObserved?: boolean
    pr?: { number: number; url: string; headSha: string }
  } = {},
): Promise<string> {
  const slug = opts.slug ?? 'auth-limit'
  const repo = opts.repo ?? REPO
  const ticket = {
    source: opts.ticketSource ?? 'fake',
    id: opts.ticketId ?? `T-${slug}`,
    title: slug,
  }
  await h.store.createBuild({
    slug,
    repo,
    ...(opts.ticketId ? { ticket } : {}),
    branch: `ab/${slug}`,
  })
  await h.store.append(slug, {
    actor: DISPATCHER,
    type: 'build.created',
    payload: {
      ticket,
      repo,
      baseBranch: opts.baseBranch ?? 'main',
      ...(opts.baseBranch
        ? { target: { ticket: { source: 'fake', id: 'NODE' }, build: 'node-build' } }
        : {}),
    },
  })
  if (opts.workspace !== false) {
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'workspace.provisioned',
      payload: {
        provider: opts.workspaceProvider ?? 'fake',
        ref: opts.workspaceRef ?? `/ws/ab/${slug}`,
        ...(opts.workspacePath !== undefined ? { path: opts.workspacePath } : {}),
        ...(opts.workspaceRemote !== undefined ? { remote: opts.workspaceRemote } : {}),
        branch: `ab/${slug}`,
        base: { source: 'remote', sha: BASE_SHA },
      },
    })
  }
  await h.store.append(slug, {
    actor: DISPATCHER,
    type: 'spec.imported',
    payload: { artifact: { kind: 'spec', rev: 0 }, ticket },
  })
  if (opts.targetObserved !== false) {
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'target.moved',
      payload: { branch: 'main', sha: BASE_SHA },
    })
  }
  if (opts.attached !== false) {
    await h.store.append(slug, {
      actor: KERNEL,
      type: 'runner.attached',
      payload: { instance: 'runner-1', host: 'local' },
    })
  }
  if (opts.pr) {
    await h.store.append(slug, {
      actor: KERNEL,
      type: 'finalize.completed',
      payload: { pr: opts.pr },
    })
  }
  return slug
}

/** The claim's first execution ran and stopped, spending the launch record
 * its `build.created` is: a question raised after it waits on a human alone
 * (SPEC §12 "What holds a slot"). The harness's launches record no
 * execution, so a fixture that models a stopped runner says so. */
async function firstRunEnded(h: Pick<Harness, 'store'>, slug: string, instance = 'first-run') {
  const workspaceRef = `/ws/ab/${slug}`
  await h.store.append(slug, {
    actor: DISPATCHER,
    type: 'execution.started',
    payload: { provider: 'fake', workspaceRef, instance },
  })
  await h.store.append(slug, {
    actor: DISPATCHER,
    type: 'execution.ended',
    payload: { instance, workspaceRef, outcome: 'completed' },
  })
}

async function seedHostedPrAttachment(h: Harness, slug: string, name = 'screenshot', assetId = 7) {
  const designated = await h.store.append(slug, {
    actor: agentActor('verify:visual', 's_visual'),
    type: 'pr-attachment.designated',
    payload: {
      artifact: { kind: `visual:${name}`, rev: 0 },
      filename: `${name}.png`,
      mediaType: 'image/png',
    },
  })
  return h.store.append(slug, {
    actor: KERNEL,
    type: 'pr-attachment.hosted',
    payload: {
      designationSeq: designated.seq,
      asset: {
        provider: 'github-release',
        repository: 'acme/review-assets',
        releaseId: 42,
        assetId,
        url: `https://github.com/acme/review-assets/releases/download/review/${name}.png`,
      },
    },
  })
}

/** Happy-path loop prefix: plan and code loops approved at round 1 — enough
 * log for `decideNext` to route past rules 5–6 into verify/finalize, the way
 * a real post-PR build's log would (§15.6). */
async function seedLoopsApproved(h: Harness, slug: string): Promise<void> {
  await h.store.append(slug, { actor: KERNEL, type: 'plan.started', payload: { round: 1 } })
  await h.store.append(slug, {
    actor: agentActor('plan', 's_seed'),
    type: 'plan.completed',
    payload: { round: 1, artifact: { kind: 'plan', rev: 0 } },
  })
  await h.store.append(slug, { actor: KERNEL, type: 'plan-review.started', payload: { round: 1 } })
  await h.store.append(slug, {
    actor: agentActor('plan-review', 's_seed'),
    type: 'plan-review.verdict',
    payload: {
      round: 1,
      verdict: 'approve',
      findings: [],
      artifact: { kind: 'plan-review', rev: 0 },
    },
  })
  await h.store.append(slug, { actor: KERNEL, type: 'implement.started', payload: { round: 1 } })
  await h.store.append(slug, {
    actor: agentActor('implement', 's_seed'),
    type: 'implement.completed',
    payload: {
      round: 1,
      commits: { base: 'sha-base', head: 'sha-head-1' },
      artifact: { kind: 'implement-notes', rev: 0 },
    },
  })
  await h.store.append(slug, { actor: KERNEL, type: 'code-review.started', payload: { round: 1 } })
  await h.store.append(slug, {
    actor: agentActor('code-review', 's_seed'),
    type: 'code-review.verdict',
    payload: {
      round: 1,
      verdict: 'approve',
      findings: [],
      artifact: { kind: 'code-review', rev: 0 },
    },
  })
}

/** A build whose dispatch was interrupted after `build.created`: a record and
 * a ticket, no workspace, no spec, no runner. Exactly what the recovery stage
 * exists to complete — and, because the recovery stage runs second in every
 * tick, the first thing to reach a queued build. */
async function seedInterrupted(
  h: Harness,
  slug = 'interrupted-dispatch',
  autoMergeRequestedBy?: string,
  ticketId = 'T-recover',
): Promise<void> {
  const ticket = (await h.tickets.get(ticketId))!
  await h.tickets.claim(ticket.ref.id)
  await h.store.createBuild({
    slug,
    repo: REPO,
    ticket: ticket.ref,
    branch: `ab/${slug}`,
  })
  await h.store.append(slug, {
    actor: DISPATCHER,
    type: 'build.created',
    payload: {
      ticket: ticket.ref,
      repo: REPO,
      baseBranch: 'main',
      ...(autoMergeRequestedBy !== undefined ? { autoMergeRequestedBy } : {}),
    },
  })
}

/** Seed a fully green build parked in the post-PR epilogue. */
async function seedAwaitingPr(
  h: Harness,
  slug = 'auth-limit',
  baseBranch?: string,
): Promise<string> {
  const ticketId = `T-${slug}`
  if (!(await h.tickets.get(ticketId)))
    await h.tickets.create(
      { title: slug, body: CONFORMING_BODY, labels: [] },
      { requestedId: ticketId },
    )
  await seedBuild(h, { slug, baseBranch, ticketId })
  await seedLoopsApproved(h, slug)
  await h.store.append(slug, {
    actor: KERNEL,
    type: 'finalize.completed',
    payload: { pr: PR },
  })
  return slug
}

const PR = { number: 1, url: 'https://fake.forge/pr/1', headSha: 'head-1' }

// ── Urgent intake order (AUT-1027) ───────────────────────────────────────────

describe('Dispatcher urgent intake order', () => {
  const CAPACITY = (n: number) =>
    `capacity = ${n}\n[tickets]\nsource = "file"\nreadyState = "Ready"`

  test('urgent ready work is claimed first, each class in source order', async () => {
    const h = harness({
      tickets: [
        readyTicket('N1', { title: 'First normal work' }),
        readyTicket('N2', { title: 'Second normal work' }),
        readyTicket('U1', { title: 'Urgent work filed last', priority: 'urgent' }),
      ],
      toml: CAPACITY(2),
    })
    const report = await h.dispatcher.tick()
    expect(report.dispatched).toBe(2)
    expect(h.tickets.claims).toEqual(['U1', 'N1'])
    expect((await h.tickets.get('N2'))?.state).toBe('Ready')
  })

  test('Linear priorities are claimed by level, each level in listing order', async () => {
    const calls: string[] = []
    const issue = (identifier: string, title: string, priority: number) => ({
      team: { key: 'ENG' },
      parent: null,
      id: `uuid-${identifier}`,
      identifier,
      title,
      description: CONFORMING_BODY,
      url: `https://linear.app/issue/${identifier}`,
      priority,
      state: { name: 'Ready', type: 'unstarted' },
      labels: {
        nodes: [{ name: 'autobuild' }],
        pageInfo: { hasNextPage: false, endCursor: null },
      },
      inverseRelations: { nodes: [], pageInfo: { hasNextPage: false, endCursor: null } },
    })
    const listingSource = new LinearTicketSource({
      apiKey: 'test',
      teamKey: 'ENG',
      fetchFn: async (_url, init) => {
        calls.push(JSON.parse(init.body).query)
        return {
          ok: true,
          status: 200,
          json: async () => ({
            data: {
              issues: {
                nodes: [
                  issue('N1', 'First normal work', 0),
                  // Linear's High dispatches after Urgent and before normal work.
                  issue('N2', 'High work', 2),
                  issue('U1', 'Urgent work filed last', 1),
                ],
                pageInfo: { hasNextPage: false, endCursor: null },
              },
            },
          }),
        }
      },
    })
    const h = harness({
      tickets: [
        readyTicket('N1', { title: 'First normal work' }),
        readyTicket('N2', { title: 'Second normal work' }),
        readyTicket('U1', { title: 'Urgent work filed last' }),
      ],
      toml: CAPACITY(2),
      wrapTickets: (source) => {
        Object.defineProperty(source, 'name', { value: 'linear' })
        source.listReady = listingSource.listReady.bind(listingSource)
        return source
      },
    })
    const report = await h.dispatcher.tick()
    expect(report.dispatched).toBe(2)
    expect(h.tickets.claims).toEqual(['U1', 'N2'])
    expect(calls).toHaveLength(1)
  })

  test('a blocked urgent ticket does not hold back normal work', async () => {
    const h = harness({
      tickets: [
        readyTicket('N1', { title: 'First normal work' }),
        readyTicket('N2', { title: 'Second normal work' }),
        readyTicket('U1', { title: 'Blocked urgent work', priority: 'urgent', blockedBy: ['B1'] }),
        readyTicket('B1', { title: 'Unfinished blocker', state: 'Triage' }),
      ],
      toml: CAPACITY(2),
    })
    const report = await h.dispatcher.tick()
    expect(report.dependencyBlocked).toBe(1)
    expect(report.dependencyDiagnostics).toEqual(['ticket U1 blocked by B1 (not complete)'])
    expect(h.tickets.claims).toEqual(['N1', 'N2'])
  })

  test('marking a ticket urgent never preempts a running build', async () => {
    const h = harness({
      tickets: [
        readyTicket('N1', { title: 'Running normal work' }),
        readyTicket('N2', { title: 'Later normal work' }),
      ],
      toml: CAPACITY(1),
    })
    expect((await h.dispatcher.tick()).dispatched).toBe(1)
    expect(h.tickets.claims).toEqual(['N1'])
    const [build] = await h.store.listBuilds()
    const before = (await h.store.getEvents(build!.slug)).map((event) => event.type)
    await h.tickets.update('N2', { priority: 'urgent' })
    h.clock.advance(60_000)
    const report = await h.dispatcher.tick()
    expect(report.dispatched).toBe(0)
    expect(h.tickets.claims).toEqual(['N1'])
    const after = (await h.store.getEvents(build!.slug)).map((event) => event.type)
    expect(after).toEqual(before)
    expect(after.some((type) => /pause|abort|stop/.test(type))).toBe(false)
  })

  test('the intake scan reads the same with and without urgent tickets or role profiles', async () => {
    const { urgentIntakeReadBudget } = await import('../testing/reduced-read-budget')
    const calls = await urgentIntakeReadBudget()
    expect(calls.listReady).toBe(1)
  }, 60_000)
})

describe('Dispatcher open-PR backpressure', () => {
  const POLICY = (policy: string, capacity = 5) =>
    `capacity = ${capacity}\n[tickets]\nsource = "file"\nreadyState = "Ready"\n[policy]\n${policy}\n`
  const backpressureEvents = async (h: Harness) =>
    (await h.store.getRepoEvents(REPO))
      .filter((event) => event.type.startsWith('dispatcher.open-pr-backpressure-'))
      .map((event) => ({ type: event.type, payload: event.payload }))
  const ready = () => [
    readyTicket('N1', { title: 'First normal work' }),
    readyTicket('N2', { title: 'Second normal work' }),
    readyTicket('U1', { title: 'Urgent work', priority: 'urgent' }),
  ]
  const close = (h: Harness, slug: string) =>
    h.store.append(slug, { actor: DISPATCHER, type: 'pr.closed', payload: {} })

  test('at the high watermark only urgent work is claimed, recorded once', async () => {
    const h = harness({ tickets: ready(), toml: POLICY('maxOpenPrs = 2') })
    await seedAwaitingPr(h, 'open-a')
    await seedAwaitingPr(h, 'open-b')
    const report = await h.dispatcher.tick()
    expect(h.tickets.claims).toEqual(['U1'])
    expect(report.ticketDiagnostics).toContain(
      'open-PR backpressure: 2 open root PRs ≥ maxOpenPrs 2; high, normal and low claims paused until ≤ 1 (urgent still claimed)',
    )
    expect(await backpressureEvents(h)).toEqual([
      {
        type: 'dispatcher.open-pr-backpressure-engaged',
        payload: { openPrs: 2, maxOpenPrs: 2, resumeOpenPrs: 1, excludeHeld: false },
      },
    ])
    h.clock.advance(60_000)
    await h.dispatcher.tick()
    expect(h.tickets.claims).toEqual(['U1'])
    expect(await backpressureEvents(h)).toHaveLength(1)
  })

  test('paused intake holds until the count drains to the resume watermark', async () => {
    const h = harness({
      tickets: ready().slice(0, 2),
      toml: POLICY('maxOpenPrs = 3\nresumeOpenPrs = 1'),
    })
    for (const slug of ['open-a', 'open-b', 'open-c']) await seedAwaitingPr(h, slug)
    await h.dispatcher.tick()
    expect(h.tickets.claims).toEqual([])
    await close(h, 'open-a')
    h.clock.advance(60_000)
    await h.dispatcher.tick()
    expect(h.tickets.claims).toEqual([])
    expect(await backpressureEvents(h)).toHaveLength(1)
    await close(h, 'open-b')
    h.clock.advance(60_000)
    await h.dispatcher.tick()
    expect(h.tickets.claims).toEqual(['N1', 'N2'])
    expect((await backpressureEvents(h)).at(-1)).toEqual({
      type: 'dispatcher.open-pr-backpressure-cleared',
      payload: { openPrs: 1, reason: 'drained' },
    })
  })

  test('high and low ready work is paused with normal; high and low start requests still start', async () => {
    const h = harness({
      tickets: [
        ...ready(),
        readyTicket('H1', { title: 'High work', priority: 'high' }),
        readyTicket('L1', { title: 'Low work', priority: 'low' }),
        readyTicket('S1', { title: 'High start' }),
        readyTicket('S2', { title: 'Low start' }),
      ],
      toml: POLICY('maxOpenPrs = 2'),
    })
    await seedAwaitingPr(h, 'open-a')
    await seedAwaitingPr(h, 'open-b')
    for (const [id, priority] of [
      ['S1', 'high'],
      ['S2', 'low'],
    ] as const)
      await requestTicketStart({
        store: h.store,
        repo: REPO,
        source: h.tickets,
        id,
        user: 'op',
        priority,
      })
    await h.dispatcher.tick()
    expect([...h.tickets.claims].sort()).toEqual(['S1', 'S2', 'U1'])
  })

  test('the resume watermark defaults to one below the high watermark', async () => {
    const h = harness({ tickets: ready().slice(0, 1), toml: POLICY('maxOpenPrs = 2') })
    await seedAwaitingPr(h, 'open-a')
    await seedAwaitingPr(h, 'open-b')
    await h.dispatcher.tick()
    expect(h.tickets.claims).toEqual([])
    await close(h, 'open-a')
    h.clock.advance(60_000)
    await h.dispatcher.tick()
    expect(h.tickets.claims).toEqual(['N1'])
  })

  test('held PRs count by default and leave the count when excluded', async () => {
    const counted = harness({ tickets: ready().slice(0, 1), toml: POLICY('maxOpenPrs = 2') })
    await seedAwaitingPr(counted, 'open-a')
    await seedAwaitingPr(counted, 'held-b')
    await counted.store.append('held-b', {
      actor: humanActor('op'),
      type: 'build.hold-requested',
      payload: {},
    })
    await counted.dispatcher.tick()
    expect(counted.tickets.claims).toEqual([])

    const excluded = harness({
      tickets: ready().slice(0, 1),
      toml: POLICY('maxOpenPrs = 2\nexcludeHeldOpenPrs = true'),
    })
    await seedAwaitingPr(excluded, 'open-a')
    await seedAwaitingPr(excluded, 'open-b')
    await excluded.dispatcher.tick()
    expect(excluded.tickets.claims).toEqual([])
    // A hold placed after engagement leaves the count on the next tick.
    await excluded.store.append('open-b', {
      actor: humanActor('op'),
      type: 'build.hold-requested',
      payload: {},
    })
    excluded.clock.advance(60_000)
    await excluded.dispatcher.tick()
    expect(excluded.tickets.claims).toEqual(['N1'])
    expect((await backpressureEvents(excluded)).map((event) => event.type)).toEqual([
      'dispatcher.open-pr-backpressure-engaged',
      'dispatcher.open-pr-backpressure-cleared',
    ])
  })

  test('without maxOpenPrs nothing is recorded; removing it while engaged clears', async () => {
    let config = parseConfig(withReadyState(POLICY('maxOpenPrs = 1')))
    const h = harness({ tickets: ready().slice(0, 1), getConfig: () => config })
    await seedAwaitingPr(h, 'open-a')
    await h.dispatcher.tick()
    expect(h.tickets.claims).toEqual([])
    config = parseConfig(withReadyState(POLICY('resumeOpenPrs = 0')))
    h.clock.advance(60_000)
    await h.dispatcher.tick()
    expect(h.tickets.claims).toEqual(['N1'])
    expect((await backpressureEvents(h)).at(-1)).toEqual({
      type: 'dispatcher.open-pr-backpressure-cleared',
      payload: { openPrs: 1, reason: 'disabled' },
    })

    const disabled = harness({ tickets: ready().slice(0, 1), toml: POLICY('', 5) })
    await seedAwaitingPr(disabled, 'open-a')
    await disabled.dispatcher.tick()
    expect(disabled.tickets.claims).toEqual(['N1'])
    expect(await backpressureEvents(disabled)).toEqual([])
  })

  test('open PRs recorded idle still count toward backpressure and its clearing (#1511)', async () => {
    let config = parseConfig(withReadyState(POLICY('maxOpenPrs = 2')))
    const h = harness({ tickets: ready().slice(0, 1), getConfig: () => config })
    for (const slug of ['open-a', 'open-b', 'open-c']) await seedAwaitingPr(h, slug)
    await h.dispatcher.tick()
    h.clock.advance(60_000)
    await h.dispatcher.tick()
    // Every open-PR leaf holds and requests nothing: none is a slot candidate.
    const rules = Reflect.get(h.dispatcher, 'slotRules') as string
    expect(await h.store.listWorkBuilds(REPO, { slotCandidates: rules })).toEqual([])
    expect(h.tickets.claims).toEqual([])
    expect(await backpressureEvents(h)).toEqual([
      {
        type: 'dispatcher.open-pr-backpressure-engaged',
        payload: { openPrs: 3, maxOpenPrs: 2, resumeOpenPrs: 1, excludeHeld: false },
      },
    ])
    config = parseConfig(withReadyState(POLICY('resumeOpenPrs = 0')))
    h.clock.advance(60_000)
    await h.dispatcher.tick()
    expect((await backpressureEvents(h)).at(-1)).toEqual({
      type: 'dispatcher.open-pr-backpressure-cleared',
      payload: { openPrs: 3, reason: 'disabled' },
    })
  })

  test('a quiet intake tick reads no more under backpressure than without it', async () => {
    const { openPrBackpressureReadBudget } = await import('../testing/reduced-read-budget')
    await openPrBackpressureReadBudget()
  }, 60_000)
})

// ── Dispatch (§12, §6.3) ─────────────────────────────────────────────────────

describe('Dispatcher dispatch', () => {
  test('conforming ticket end-to-end: events, spec rev 0, branch, launch', async () => {
    const ticket = readyTicket('T-1')
    const h = harness({ tickets: [ticket] })

    const report = await h.dispatcher.tick()
    expect(report).toEqual({ ...emptyTickReport(), dispatched: 1 })

    const builds = await h.store.listBuilds()
    expect(builds.map((b) => b.slug)).toEqual(['add-rate-limiting'])
    expect(builds[0]?.branch).toBe('ab/add-rate-limiting')

    // Exact event sequence (§12): setup facts precede notification and launch.
    const events = await h.store.getEvents('add-rate-limiting')
    expect(events.map((e) => e.type)).toEqual([
      'build.created',
      'workspace.provisioned',
      'spec.imported',
      'dispatch.comment-posted',
      'target.moved',
    ])
    expect(events[0]?.actor).toEqual({ kind: 'dispatcher' })
    // Strict: a ticket without issue links writes no issueLinks key at all.
    expect(events[0]?.payload).toStrictEqual({
      ticket: ticket.ref,
      repo: REPO,
      baseBranch: 'main',
    })
    expect(events[1]?.payload).toEqual({
      provider: 'fake',
      ref: '/ws/ab/add-rate-limiting',
      path: '/ws/ab/add-rate-limiting',
      remote: false,
      branch: 'ab/add-rate-limiting',
      base: { source: 'remote', sha: BASE_SHA },
    })
    expect(events[2]?.payload).toEqual({
      artifact: { kind: 'spec', rev: 0 },
      ticket: ticket.ref,
    })

    // The contract artifact (§6.3): kind spec, revision 0, the ticket body.
    const spec = await h.store.getArtifact('add-rate-limiting', 'spec')
    expect(spec?.meta.revision).toBe(0)
    expect(spec ? textContent(spec) : null).toBe(CONFORMING_BODY)

    expect(h.workspaces.provisions).toEqual([
      {
        repo: REPO,
        baseBranch: 'main',
        branch: 'ab/add-rate-limiting',
        fresh: { owner: expect.stringMatching(/^[0-9a-f]{32}$/) },
      },
    ])
    expect(h.tickets.comments).toEqual([{ id: 'T-1', body: 'build add-rate-limiting dispatched' }])
    expect(h.launches).toEqual(['add-rate-limiting'])
  })

  test('created builds record the served repository normalized origin, probed once in the physical checkout', async () => {
    let remoteCalls = 0
    const remoteCwds: (string | undefined)[] = []
    const h = harness({
      tickets: [readyTicket('T-1'), readyTicket('T-2')],
      toml: 'capacity = 2\n',
      // deps.repo is the store identity (an origin URL); deps.checkout is the
      // physical path. `git remote get-url origin` with cwd = the URL would
      // silently lose the origin (f_8061f912).
      repo: 'https://github.com/acme/app',
      checkout: '/repos/checkout',
      exec: async (cmd, execOpts) => {
        if (cmd[1] === 'remote') {
          remoteCalls += 1
          remoteCwds.push(execOpts.cwd)
          return { stdout: 'git@github.com:acme/app.git\n', stderr: '', exitCode: 0 }
        }
        return { stdout: `${BASE_SHA}\trefs/heads/main\n`, stderr: '', exitCode: 0 }
      },
    })
    await h.dispatcher.tick()
    const builds = await h.store.listBuilds()
    expect(builds).toHaveLength(2)
    expect(builds.map((build) => build.repoOrigin)).toEqual([
      'https://github.com/acme/app',
      'https://github.com/acme/app',
    ])
    expect(remoteCalls).toBe(1)
    expect(remoteCwds).toEqual(['/repos/checkout'])
  })

  test('a repository without an origin remote creates builds without a recorded origin', async () => {
    const h = harness({
      tickets: [readyTicket('T-1')],
      exec: async (cmd) =>
        cmd[1] === 'remote'
          ? { stdout: '', stderr: "error: No such remote 'origin'\n", exitCode: 2 }
          : { stdout: `${BASE_SHA}\trefs/heads/main\n`, stderr: '', exitCode: 0 },
    })
    await h.dispatcher.tick()
    const builds = await h.store.listBuilds()
    expect(builds.map((build) => build.repoOrigin)).toEqual([undefined])
  })

  test('uses the top-level baseBranch for the durable fact and workspace', async () => {
    const h = harness({
      tickets: [readyTicket('T-trunk')],
      toml: 'baseBranch = "trunk"\n',
    })

    await h.dispatcher.tick()

    const created = (await h.store.getEvents('add-rate-limiting')).find(
      (event) => event.type === 'build.created',
    )
    expect(created?.payload.baseBranch).toBe('trunk')
    expect(h.workspaces.provisions).toEqual([
      {
        repo: REPO,
        baseBranch: 'trunk',
        branch: 'ab/add-rate-limiting',
        fresh: { owner: expect.stringMatching(/^[0-9a-f]{32}$/) },
      },
    ])
  })

  test('freezes the claimed ticket issue links into build.created', async () => {
    const h = harness({
      tickets: [
        readyTicket('T-linked', {
          issueLinks: [
            { issue: 820, intent: 'refs' },
            { issue: 824, intent: 'closes' },
          ],
        }),
      ],
    })

    await h.dispatcher.tick()

    const created = (await h.store.getEvents('add-rate-limiting')).find(
      (event) => event.type === 'build.created',
    )
    expect(created?.payload.issueLinks).toEqual([
      { issue: 820, intent: 'refs' },
      { issue: 824, intent: 'closes' },
    ])
    // A later ticket edit never reaches the claimed build.
    await h.tickets.update('T-linked', { issueLinks: [{ issue: 1, intent: 'closes' }] })
    await h.dispatcher.tick()
    expect(reduceBuild(await h.store.getEvents('add-rate-limiting')).issueLinks).toEqual([
      { issue: 820, intent: 'refs' },
      { issue: 824, intent: 'closes' },
    ])
  })

  describe('label-selected role profiles (SPEC §9)', () => {
    const PROFILES = `
[profiles.deep]
label = "deep"

[profiles.deep.roles.implement]
model = "claude-opus-5-5"

[profiles.cheap]
label = "Budget"
`
    const createdProfile = async (h: ReturnType<typeof harness>) => {
      const [record] = await h.store.listBuilds()
      const created = (await h.store.getEvents(record!.slug)).find(
        (event) => event.type === 'build.created',
      )
      return { slug: record!.slug, payload: created?.payload }
    }

    test('a labelled ticket freezes its profile into build.created; relabelling changes nothing', async () => {
      const h = harness({
        toml: PROFILES,
        tickets: [readyTicket('T-deep', { labels: ['autobuild', 'DEEP'] })],
      })
      await h.dispatcher.tick()
      const { slug, payload } = await createdProfile(h)
      expect(payload?.profile).toBe('deep')
      await h.tickets.update('T-deep', { labels: ['budget'] })
      h.clock.advance(60_000)
      await h.dispatcher.tick()
      expect(reduceBuild(await h.store.getEvents(slug)).profile).toEqual({
        name: 'deep',
        configured: true,
      })
    })

    test('a ticket without a profile label writes no profile key', async () => {
      const h = harness({ toml: PROFILES, tickets: [readyTicket('T-plain')] })
      await h.dispatcher.tick()
      const { payload } = await createdProfile(h)
      expect(payload !== undefined && 'profile' in payload).toBe(false)
    })

    test('a node ticket uses the profile its own labels select', async () => {
      const h = harness({
        toml: PROFILES,
        tickets: [readyTicket('N', { kind: 'node', labels: ['budget'] })],
      })
      await h.dispatcher.tick()
      const { payload } = await createdProfile(h)
      expect(payload?.kind).toBe('node')
      expect(payload?.profile).toBe('cheap')
    })

    test('a ticket selecting two profiles is not claimed until relabelled', async () => {
      const h = harness({
        toml: PROFILES,
        tickets: [readyTicket('T-both', { labels: ['deep', 'budget'] })],
      })
      const diagnostic =
        'ticket T-both: labels "Budget" and "deep" select more than one profile ("cheap", "deep") — remove all but one profile label to make it claimable'
      const report = await h.dispatcher.tick()
      expect(report.dispatched).toBe(0)
      expect(report.invalidTickets).toBe(1)
      expect(report.ticketDiagnostics).toEqual([diagnostic])
      expect(h.tickets.claims).toEqual([])
      expect(await h.store.listBuilds()).toEqual([])

      // The persisted scan carries the diagnostic for status surfaces.
      const cold = harness({ store: h.store, toml: PROFILES })
      cold.clock.set(h.clock().toISOString())
      expect((await cold.dispatcher.tick({ acceptNewWork: false })).ticketDiagnostics).toEqual([
        diagnostic,
      ])
      expect(await h.dispatcher.observeReady({})).toMatchObject({
        queued: 0,
        invalidTickets: 1,
        ticketDiagnostics: [diagnostic],
      })

      await h.tickets.update('T-both', { labels: ['deep'] })
      h.clock.advance(60_000)
      expect((await h.dispatcher.tick()).dispatched).toBe(1)
      expect(h.tickets.claims).toEqual(['T-both'])
      expect((await createdProfile(h)).payload?.profile).toBe('deep')
    })
  })

  test('freezes an enabled PR image host into build.created', async () => {
    const h = harness({
      tickets: [readyTicket('T-host')],
      toml: `
[pr.imageHost]
provider = "github-release"
repository = "acme/review-assets"
releaseId = 42
`,
    })

    await h.dispatcher.tick()

    const created = (await h.store.getEvents('add-rate-limiting')).find(
      (event) => event.type === 'build.created',
    )
    expect(created?.payload).toMatchObject({
      pr: {
        imageHost: {
          provider: 'github-release',
          repository: 'acme/review-assets',
          releaseId: 42,
        },
      },
    })
  })

  test('legacy launch defaults never record human consent before runner launch', async () => {
    let launchSnapshot: string[] = []
    const h = harness({
      tickets: [readyTicket('T-auto')],
      onLaunch: async (slug, store) => {
        launchSnapshot = (await store.getEvents(slug)).map((event) => event.type)
      },
    })

    const report = await h.dispatcher.tick({
      defaultAutoMerge: true,
      autoMergeUser: '  dispatch-op  ',
    })
    expect(report).toEqual({ ...emptyTickReport(), dispatched: 1 })

    const events = await h.store.getEvents('add-rate-limiting')
    expect(events.map((event) => event.type)).toEqual([
      'build.created',
      'workspace.provisioned',
      'spec.imported',
      'dispatch.comment-posted',
      'target.moved',
    ])
    expect(events[0]?.payload).not.toHaveProperty('autoMergeRequestedBy')
    expect(launchSnapshot).toEqual(events.map((event) => event.type))
    expect(reduceBuild(events).autoMerge.requested).toBe(false)
  })

  test('copies local fallback evidence from the workspace result into the event', async () => {
    const base: WorkspaceBase = {
      source: 'local',
      sha: 'local-main-sha',
      remoteError: 'git fetch exited 128: authentication failed',
    }
    const h = harness({ tickets: [readyTicket('T-1')], workspaceBase: base })

    expect((await h.dispatcher.tick()).dispatched).toBe(1)
    const provisioned = (await h.store.getEvents('add-rate-limiting')).find(
      (event) => event.type === 'workspace.provisioned',
    )
    expect(provisioned?.payload).toEqual({
      provider: 'fake',
      ref: '/ws/ab/add-rate-limiting',
      path: '/ws/ab/add-rate-limiting',
      remote: false,
      branch: 'ab/add-rate-limiting',
      base,
    })
  })

  test('spec-aware naming sees the exact final spec and can surface a buried subject', async () => {
    let receivedSpec: string | undefined
    const h = harness({
      tickets: [
        readyTicket('T-1', {
          title: 'Please add support for throttling repeated login attempts',
        }),
      ],
      nameSlug: async (spec) => {
        receivedSpec = spec
        return 'login-rate-limit'
      },
    })

    expect((await h.dispatcher.tick()).dispatched).toBe(1)
    expect(receivedSpec).toBe(CONFORMING_BODY)
    expect((await h.store.listBuilds()).map((build) => build.slug)).toEqual(['login-rate-limit'])
    expect(h.workspaces.provisions[0]?.branch).toBe('ab/login-rate-limit')
  })

  test('absent, null, rejected, and invalid naming all take the exact title fallback', async () => {
    const title = 'Please add support for login throttling'
    const scenarios: Array<{
      name: string
      nameSlug?: (spec: string, signal: AbortSignal) => Promise<string | null>
    }> = [
      { name: 'absent' },
      { name: 'null', nameSlug: async () => null },
      {
        name: 'rejected',
        nameSlug: async () => {
          throw new Error('naming service unavailable')
        },
      },
      { name: 'invalid prose', nameSlug: async () => 'Slug: login-rate-limit' },
    ]

    for (const scenario of scenarios) {
      const h = harness({
        tickets: [readyTicket(`T-${scenario.name}`, { title })],
        ...(scenario.nameSlug !== undefined ? { nameSlug: scenario.nameSlug } : {}),
      })
      const report = await h.dispatcher.tick()
      expect(report.dispatched, scenario.name).toBe(1)
      expect((await h.store.listBuilds())[0]?.slug, scenario.name).toBe('please-add-support')
    }
  })

  test('a timed-out namer is aborted and cannot block dispatch', async () => {
    let namingSignal: AbortSignal | undefined
    const h = harness({
      tickets: [
        readyTicket('T-timeout', {
          title: 'Please add support for login throttling',
        }),
      ],
      nameSlug: (_spec, signal) => {
        namingSignal = signal
        return new Promise<string | null>(() => {})
      },
      opts: { slugNamingTimeoutMs: 5 },
    })

    expect((await h.dispatcher.tick()).dispatched).toBe(1)
    expect(namingSignal?.aborted).toBe(true)
    expect((await h.store.listBuilds())[0]?.slug).toBe('please-add-support')
  })

  test('a completed ticket still carrying the ready label is NOT dispatched — the AUT-10 regression guard (AC 3, 4)', async () => {
    // AUT-10: a ticket that had moved to Done but still carried the `autobuild`
    // label was dispatched a second time because no state gate constrained the
    // scan. With readyState required, the completed ticket is never a candidate,
    // no matter its labels — the label alone can no longer make it eligible.
    const done = readyTicket('T-done', {
      title: 'Already shipped',
      state: 'Done',
      labels: ['autobuild'],
    })
    const fresh = readyTicket('T-ready', {
      title: 'Fresh work',
      state: 'Ready',
      labels: ['autobuild'],
    })
    const h = harness({
      tickets: [done, fresh],
      toml: [
        'capacity = 2', // room for BOTH — so a skip is a real gate, not a cap
        '[tickets]',
        'source = "file"',
        'readyLabels = ["autobuild"]',
        'readyState = "Ready"',
      ].join('\n'),
    })

    const report = await h.dispatcher.tick()

    expect(report.dispatched).toBe(1)
    const builds = await h.store.listBuilds()
    expect(builds.map((b) => b.ticket?.id)).toEqual(['T-ready'])
    // The completed ticket is never even claimed — the gate precedes claim (§12).
    expect(h.tickets.claims).not.toContain('T-done')
  })

  test('a prior completed build does not suppress re-dispatch when the ticket is Ready again (AC 6)', async () => {
    // AC 6: reruns work by moving a ticket back into the configured ready state.
    // The dispatcher gates on the ticket's CURRENT state, never on build
    // history, so an already-merged earlier build for the same ticket id must
    // not permanently hold it back.
    const h = harness({ tickets: [readyTicket('T-1')] })
    const prior = await seedBuild(h, { slug: 'prior-run', ticketId: 'T-1' })
    await h.store.append(prior, {
      actor: DISPATCHER,
      type: 'build.completed',
      payload: { outcome: 'merged' },
    })

    const report = await h.dispatcher.tick()

    expect(report.dispatched).toBe(1)
    const builds = await h.store.listBuilds()
    // A second, distinct build was created for the same ticket — no suppression.
    expect(builds.map((b) => b.slug).sort()).toEqual(['add-rate-limiting', 'prior-run'])
    expect(h.launches).toEqual(['add-rate-limiting'])
  })

  test('claim race: lost claim skips the ticket without building', async () => {
    const h = harness({ tickets: [readyTicket('T-1')] })
    const claim = h.tickets.claim.bind(h.tickets)
    h.tickets.claim = async (id) => {
      await claim(id) // another dispatcher wins after listing, before our claim
      return false
    }

    const report = await h.dispatcher.tick()
    expect(report).toEqual({ ...emptyTickReport(), claimRaces: 1 })
    expect(await h.store.listBuilds()).toEqual([])
    expect(h.launches).toEqual([])
  })

  test('a blocker recorded after the dependency check blocks the claim until a later tick', async () => {
    const h = harness({ tickets: [readyTicket('T-1')] })
    const claim = h.tickets.claim.bind(h.tickets)
    const seen: unknown[] = []
    h.tickets.claim = async (id: string, opts?: TicketClaimOptions) => {
      seen.push(opts)
      if (seen.length === 1) throw new TicketClaimBlockedError('fake', id, ['T-9'])
      return claim(id)
    }

    const blocked = await h.dispatcher.tick()
    expect(blocked).toEqual({
      ...emptyTickReport(),
      dependencyBlocked: 1,
      queued: 1,
      dependencyDiagnostics: [
        'ticket T-1: blockers T-9 were recorded after the dependency check; waiting for the next scan',
      ],
    })
    expect(await h.store.listBuilds()).toEqual([])
    expect(h.launches).toEqual([])
    expect(seen).toEqual([{ blockedBy: [] }])

    h.clock.advance(60_000)
    expect(await h.dispatcher.tick()).toMatchObject({ dispatched: 1, claimRaces: 0 })
  })

  test('capacity 1, two ready tickets: second merges next tick after the first completes', async () => {
    const h = harness({
      tickets: [
        readyTicket('T-1', { title: 'First feature' }),
        readyTicket('T-2', { title: 'Second feature' }),
      ],
    })

    const first = await h.dispatcher.tick()
    // T-2 remains waiting behind capacity — the standing queue depth reports it.
    expect(first).toEqual({ ...emptyTickReport(), dispatched: 1, queued: 1 })
    expect((await h.store.listBuilds()).map((b) => b.slug)).toEqual(['first-feature'])
    // T-2 was never claimed — capacity ran out before it.
    expect(h.tickets.claims).toEqual(['T-1'])

    // First build completes (the janitor would do this on merge — §15.7).
    await h.store.append('first-feature', {
      actor: DISPATCHER,
      type: 'build.completed',
      payload: { outcome: 'merged' },
    })

    const second = await h.dispatcher.tick()
    // The first ticket left Ready at claim, so only T-2 is offered this tick.
    expect(second).toEqual({ ...emptyTickReport(), dispatched: 1 })
    expect((await h.store.listBuilds()).map((b) => b.slug)).toEqual([
      'first-feature',
      'second-feature',
    ])
    expect(h.launches).toEqual(['first-feature', 'second-feature'])
  })

  test('captures reloaded capacity once per tick without terminating work above a lowered limit', async () => {
    const configAt = (capacity: number): Config =>
      parseConfig(`
capacity = ${capacity}
[tickets]
source = "file"
readyState = "Ready"
`)
    let current = configAt(1)
    const h = harness({
      tickets: [
        readyTicket('T-1', { title: 'First feature' }),
        readyTicket('T-2', { title: 'Second feature' }),
        readyTicket('T-3', { title: 'Third feature' }),
      ],
      getConfig: () => current,
      onLaunch: async (slug, store) => {
        const events = await store.getEvents(slug)
        if (!events.some((event) => event.type === 'runner.attached')) {
          await store.append(slug, {
            actor: KERNEL,
            type: 'runner.attached',
            payload: { instance: `runner-${slug}`, host: 'test' },
          })
        }
        await store.claimLease(slug, `runner-${slug}`, 600_000)
      },
    })

    expect((await h.dispatcher.tick()).dispatched).toBe(1)
    current = configAt(3)
    h.clock.advance(60_000)
    expect((await h.dispatcher.tick()).dispatched).toBe(2)
    expect(h.launches).toHaveLength(3)

    current = configAt(1)
    await h.tickets.create(
      { title: 'Fourth feature', body: CONFORMING_BODY, labels: [] },
      { state: 'Ready' },
    )
    h.clock.advance(60_000)
    const lowered = await h.dispatcher.tick()
    expect(lowered.dispatched).toBe(0)
    expect(lowered.queued).toBe(1)
    expect(h.launches).toHaveLength(3)
    expect(await h.store.listBuilds()).toHaveLength(3)
  })

  test('blocked and paused builds free their slots (SPEC §12 "What holds a slot")', async () => {
    for (const release of ['blocked', 'paused'] as const) {
      const h = harness({ tickets: [readyTicket('T-1')] })
      await seedBuild(h, { slug: 'stuck' })
      await firstRunEnded(h, 'stuck')
      await h.store.append(
        'stuck',
        release === 'blocked'
          ? {
              actor: KERNEL,
              type: 'escalation.raised',
              payload: {
                id: 'e_1',
                phase: 'implement',
                source: 'stall',
                question: 'same finding 3 rounds',
              },
            }
          : { actor: KERNEL, type: 'build.paused', payload: {} },
      )
      // With capacity 1, the ready ticket is claimed while the build waits.
      await h.dispatcher.tick()
      expect((await h.store.listBuilds()).map((b) => b.slug).sort()).toHaveLength(2)
      expect(h.launches).not.toContain('stuck')
    }
  })

  test('nonconforming ticket bounces: Triage transition + comment naming missing parts, no build', async () => {
    const h = harness({ tickets: [readyTicket('T-1', { body: 'make it faster' })] })

    const report = await h.dispatcher.tick()
    expect(report).toEqual({ ...emptyTickReport(), bounced: 1 })
    expect(await h.store.listBuilds()).toEqual([])
    expect(h.launches).toEqual([])
    expect(h.workspaces.provisions).toEqual([])

    expect(h.tickets.transitions).toEqual([{ id: 'T-1', state: 'Triage' }])
    const comment = h.tickets.comments[0]
    expect(comment?.id).toBe('T-1')
    expect(comment?.body).toContain('.agents/skills/ab-guide/references/spec-standard.md')
    expect(comment?.body).not.toContain('docs/spec-standard.md')
    expect(comment?.body).toContain("an '## Acceptance criteria' heading")
    expect(comment?.body).toContain("an '## Out of scope' heading")
    const journal = await h.store.getRepoEvents(REPO)
    const reports = journal.filter((event) => event.type === 'ticket.handed-back')
    expect(reports).toHaveLength(1)
    expect(reports[0]?.payload).toMatchObject({
      ticket: { id: 'T-1' },
      cause: 'spec-bounce',
      state: 'Triage',
      role: 'triage',
      missing: expect.arrayContaining(["an '## Out of scope' heading"]),
    })
    const resolved = journal.findIndex((event) => event.type === 'ticket-preparation.resolved')
    expect(journal.indexOf(reports[0]!)).toBeLessThan(resolved)
  })

  test('an unconfirmed claim whose ticket stayed Ready resolves without a hand-back report', async () => {
    const h = harness({ tickets: [readyTicket('T-1')] })
    h.tickets.claim = async () => {
      throw new Error('claim request offline')
    }
    await h.dispatcher.tick().catch(() => undefined)
    const journal = await h.store.getRepoEvents(REPO)
    expect(
      journal.filter((event) => event.type === 'ticket-preparation.resolved').at(-1)?.payload,
    ).toMatchObject({ outcome: 'handed-back' })
    expect(journal.some((event) => event.type === 'ticket.handed-back')).toBe(false)
  })

  test('a bounce report whose acknowledgement is lost is resolved by recovery without a second report', async () => {
    const h = harness({ tickets: [readyTicket('T-1', { body: 'make it faster' })] })
    const appendRepo = h.store.appendRepo.bind(h.store)
    let fail = true
    h.store.appendRepo = (async (repo, event) => {
      const committed = await appendRepo(repo, event)
      if (event.type === 'ticket.handed-back' && fail) {
        fail = false
        throw new Error('acknowledgement lost')
      }
      return committed
    }) as typeof h.store.appendRepo

    await h.dispatcher.tick().catch(() => undefined)
    h.clock.advance(60_000)
    await h.dispatcher.tick().catch(() => undefined)
    const journal = await h.store.getRepoEvents(REPO)
    expect(journal.filter((event) => event.type === 'ticket.handed-back')).toHaveLength(1)
    expect(
      journal.filter((event) => event.type === 'ticket-preparation.resolved').at(-1)?.payload,
    ).toMatchObject({ outcome: 'bounced' })
    expect(h.tickets.transitions).toEqual([{ id: 'T-1', state: 'Triage' }])
  })

  for (const lost of ['ticket.handed-back', 'ticket-preparation.resolved'] as const) {
    test(`a watcher move to the claimed state after a reported bounce survives a lost ${lost} write`, async () => {
      const h = harness({ tickets: [readyTicket('T-1', { body: 'make it faster' })] })
      const appendRepo = h.store.appendRepo.bind(h.store)
      let fail = true
      h.store.appendRepo = (async (repo, event) => {
        if (event.type === lost && fail) {
          fail = false
          const committed = lost === 'ticket.handed-back' ? await appendRepo(repo, event) : null
          // The watcher acts on the committed report before the dispatcher
          // learns the outcome, moving the ticket to the claimed state.
          await h.tickets.transition('T-1', 'Doing')
          throw new Error(committed ? 'acknowledgement lost' : 'resolution failed')
        }
        return appendRepo(repo, event)
      }) as typeof h.store.appendRepo

      await h.dispatcher.tick().catch(() => undefined)
      for (let i = 0; i < 3; i++) {
        h.clock.advance(60_000)
        await h.dispatcher.tick().catch(() => undefined)
      }
      expect((await h.tickets.get('T-1'))?.state).toBe('Doing')
      expect(h.tickets.transitions).toEqual([
        { id: 'T-1', state: 'Triage' },
        { id: 'T-1', state: 'Doing' },
      ])
      const journal = await h.store.getRepoEvents(REPO)
      expect(journal.filter((event) => event.type === 'ticket.handed-back')).toHaveLength(1)
      expect(
        journal.filter((event) => event.type === 'ticket-preparation.resolved').at(-1)?.payload,
      ).toMatchObject({ outcome: 'bounced' })
    })
  }

  test('bounce target: Backlog for linear, [tickets].triageState, then opts.triageState; proposalState never moves it', async () => {
    const LINEAR = '[tickets]\nsource = "linear"\nteamKey = "AUT"\n'
    const cases: { toml: string; opts?: DispatcherOpts; state: string }[] = [
      // Linear teams only have a "Triage" state when the triage feature is
      // enabled — Backlog is the hand-back state every team has.
      { toml: LINEAR, state: 'Backlog' },
      // [tickets] config beats the source default...
      { toml: `${LINEAR}triageState = "Todo"\n`, state: 'Todo' },
      // ...and opts beat config.
      {
        toml: `${LINEAR}triageState = "Todo"\n`,
        opts: { triageState: 'Backlog' },
        state: 'Backlog',
      },
      // proposalState is harvest-only: a repository that files proposals
      // straight into readyState must still bounce nonconforming work
      // somewhere a dispatch tick will not immediately reclaim it.
      { toml: `${LINEAR}proposalState = "Todo"\n`, state: 'Backlog' },
    ]
    for (const [index, { toml, opts, state }] of cases.entries()) {
      const h = harness({
        tickets: [readyTicket('T-1', { body: 'make it faster' })],
        toml,
        ...(opts !== undefined ? { opts } : {}),
      })
      const report = await h.dispatcher.tick()
      if (index === 0) expect(report).toEqual({ ...emptyTickReport(), bounced: 1 })
      expect(h.tickets.transitions).toEqual([{ id: 'T-1', state }])
    }
  })

  test('authorSpec success: authored body is recorded and then supplied to naming', async () => {
    let namedSpec: string | undefined
    const h = harness({
      tickets: [readyTicket('T-1', { body: 'thin but groomed' })],
      authorSpec: async () => CONFORMING_BODY,
      nameSlug: async (spec) => {
        namedSpec = spec
        return 'login-rate-limit'
      },
    })

    const report = await h.dispatcher.tick()
    expect(report).toEqual({ ...emptyTickReport(), dispatched: 1, authored: 1 })

    const events = await h.store.getEvents('login-rate-limit')
    expect(events.map((e) => e.type)).toEqual([
      'build.created',
      'workspace.provisioned',
      'spec.authored',
      'dispatch.comment-posted',
      'target.moved',
    ])
    expect(events[2]?.actor).toEqual({ kind: 'agent', role: 'spec', session: 's_1' })
    expect(events[2]?.payload).toEqual({
      artifact: { kind: 'spec', rev: 0 },
      session: 's_1',
    })
    // The authored body, not the thin ticket body, is both the contract and
    // the naming input (§6.3).
    const spec = await h.store.getArtifact('login-rate-limit', 'spec')
    expect(spec ? textContent(spec) : null).toBe(CONFORMING_BODY)
    expect(namedSpec).toBe(CONFORMING_BODY)
    expect(h.launches).toEqual(['login-rate-limit'])
  })

  test('authorSpec returning nonconforming or null bounces', async () => {
    const h = harness({
      tickets: [
        readyTicket('T-1', { body: 'thin', title: 'One' }),
        readyTicket('T-2', { body: 'thin', title: 'Two' }),
      ],
      authorSpec: async (ticket) => (ticket.ref.id === 'T-1' ? 'still not a spec' : null),
    })

    const report = await h.dispatcher.tick()
    expect(report).toEqual({ ...emptyTickReport(), bounced: 2 })
    expect(await h.store.listBuilds()).toEqual([])
    expect(h.launches).toEqual([])
    expect(h.tickets.transitions).toEqual([
      { id: 'T-1', state: 'Triage' },
      { id: 'T-2', state: 'Triage' },
    ])
  })

  test('equal meaningful candidates dedupe with a suffix outside the word budget', async () => {
    const h = harness({
      tickets: [readyTicket('T-1'), readyTicket('T-2')],
      toml: 'capacity = 2\n',
      nameSlug: async () => 'login-rate-limit',
    })

    const report = await h.dispatcher.tick()
    expect(report).toEqual({ ...emptyTickReport(), dispatched: 2 })
    const builds = await h.store.listBuilds()
    expect(builds.map((b) => b.slug)).toEqual(['login-rate-limit', 'login-rate-limit-2'])
    expect(builds.map((b) => b.branch)).toEqual(['ab/login-rate-limit', 'ab/login-rate-limit-2'])
    expect(h.launches).toEqual(['login-rate-limit', 'login-rate-limit-2'])
  })

  test('uniqueness skips later occupied suffixes and never changes an existing long slug', async () => {
    const oldSlug = 'existing-build-with-a-long-historical-slug'
    const h = harness({
      tickets: [readyTicket('T-new')],
      toml: 'capacity = 4\n',
      nameSlug: async () => 'login-rate-limit',
    })
    await h.store.createBuild({
      slug: oldSlug,
      repo: REPO,
      branch: `ab/${oldSlug}`,
    })
    await h.store.createBuild({
      slug: 'login-rate-limit',
      repo: REPO,
      branch: 'ab/login-rate-limit',
    })
    await h.store.createBuild({
      slug: 'login-rate-limit-2',
      repo: REPO,
      branch: 'ab/login-rate-limit-2',
    })

    expect((await h.dispatcher.tick()).dispatched).toBe(1)
    expect(await h.store.getBuild('login-rate-limit-3')).not.toBeNull()
    expect((await h.store.getBuild(oldSlug))?.branch).toBe(`ab/${oldSlug}`)
  })

  test('two stores sharing one remote take distinct branches for the same name (AUT-1106)', async () => {
    const remote = new FakeForge()
    remote.seedBranch('main', BASE_SHA)
    const nameSlug = async () => 'login-rate-limit'
    // Control: before any remote branch exists, a fresh store picks the bare
    // name — the collision that would otherwise happen across stores.
    const control = harness({ forge: remote, tickets: [readyTicket('C-1')], nameSlug })
    expect((await control.dispatcher.tick()).dispatched).toBe(1)
    expect((await control.store.listBuilds()).map((b) => b.slug)).toEqual(['login-rate-limit'])

    const a = harness({ forge: remote, tickets: [readyTicket('A-1')], nameSlug })
    const b = harness({ forge: remote, tickets: [readyTicket('B-1')], nameSlug })
    expect((await a.dispatcher.tick()).dispatched).toBe(1)
    expect((await a.store.listBuilds()).map((r) => r.branch)).toEqual(['ab/login-rate-limit'])
    // A's implement publishes its branch.
    remote.remoteBranches.set('ab/login-rate-limit', 'a-commit')
    expect((await b.dispatcher.tick()).dispatched).toBe(1)
    const builds = await b.store.listBuilds()
    expect(builds.map((r) => r.slug)).toEqual(['login-rate-limit-2'])
    expect(builds.map((r) => r.branch)).toEqual(['ab/login-rate-limit-2'])
    expect(remote.remoteBranches.get('ab/login-rate-limit')).toBe('a-commit')
  })

  test('a local branch of the chosen name in the checkout is a collision (#1261)', async () => {
    const h = harness({ tickets: [readyTicket('T-1')], nameSlug: async () => 'login-rate-limit' })
    h.workspaces.localBranches.add('ab/login-rate-limit')
    expect((await h.dispatcher.tick()).dispatched).toBe(1)
    expect((await h.store.listBuilds()).map((r) => [r.slug, r.branch])).toEqual([
      ['login-rate-limit-2', 'ab/login-rate-limit-2'],
    ])
  })

  test('a failed local branch probe fails naming closed and hands the claim back', async () => {
    const h = harness({ tickets: [readyTicket('T-1')] })
    h.workspaces.localBranchExists = async () => {
      throw new Error('checkout unreadable')
    }
    await expect(h.dispatcher.tick()).rejects.toThrow('ticket preparation failed (naming)')
    expect(await h.store.listBuilds()).toEqual([])
    expect(h.tickets.transitions).toContainEqual({ id: 'T-1', state: 'Ready' })
  })

  test("only a build's first provision is fresh, with one owner across its retries (#1261)", async () => {
    const fake = new FakeWorkspaceProvider({ root: '/ws', mode: 'logical' })
    const owners: Array<string | undefined> = []
    let failing = true
    const workspaceProvider = new Proxy(fake, {
      get: (target, key, receiver) =>
        key === 'provision'
          ? async (input: Parameters<WorkspaceProvider['provision']>[0]) => {
              owners.push(input.fresh?.owner)
              if (failing) throw new Error('workspace backend offline')
              return target.provision(input)
            }
          : Reflect.get(target, key, receiver),
    })
    const first = harness({ tickets: [readyTicket('T-recover')], workspaceProvider })
    await seedInterrupted(first)
    await first.dispatcher.tick({ acceptNewWork: false })
    failing = false
    await first.dispatcher.tick({ acceptNewWork: false })
    expect(owners).toHaveLength(2)
    expect(owners[0]).toMatch(/^[0-9a-f]{32}$/)
    expect(owners[1]).toBe(owners[0])

    // A replacement provision after a release is a resume, never fresh.
    const replacements: Array<{ fresh?: { owner: string } }> = []
    const replacing: WorkspaceProvider = {
      name: 'remote-test',
      preservation: async () => ({ outcome: 'preserved', heads: [] }),
      recovery: {
        fence: async () => ({ outcome: 'confirmed' }),
        reap: async () => ({ outcome: 'absent', snapshots: { outcome: 'confirmed', deleted: 0 } }),
      },
      provision: async (input) => {
        replacements.push({ ...(input.fresh ? { fresh: input.fresh } : {}) })
        throw new Error('remote environment no longer exists')
      },
      release: async () => undefined,
    }
    const h = harness({ workspaceProvider: replacing })
    const slug = await seedBuild(h, {
      pr: PR,
      workspaceRef: 'sandbox-g0',
      workspaceProvider: 'remote-test',
    })
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'workspace.released',
      payload: { ref: 'sandbox-g0', reason: 'replacement' },
    })
    h.forge.setPrState(1, { state: 'open', mergeable: false })
    await h.dispatcher.tick()
    await h.dispatcher.drainProvisioning()
    expect(replacements).toEqual([{}])
  })

  test('a node branch another store opened is skipped and left untouched', async () => {
    const remote = new FakeForge()
    remote.seedBranch('main', BASE_SHA)
    const nameSlug = async () => 'auth-node'
    const a = harness({ forge: remote, tickets: [readyTicket('NA', { kind: 'node' })], nameSlug })
    const b = harness({ forge: remote, tickets: [readyTicket('NB', { kind: 'node' })], nameSlug })
    await a.dispatcher.tick()
    expect((await a.store.listBuilds()).map((r) => r.branch)).toEqual(['ab-node/auth-node'])
    const head = remote.remoteBranches.get('ab-node/auth-node')
    expect(head).toBe(BASE_SHA)
    remote.remoteBranches.set('ab-node/auth-node', 'a-child')
    await b.dispatcher.tick()
    expect((await b.store.listBuilds()).map((r) => r.branch)).toEqual(['ab-node/auth-node-2'])
    expect(remote.remoteBranches.get('ab-node/auth-node')).toBe('a-child')
  })

  test('remote branch probes happen only at claim time', async () => {
    const forge = new FakeForge()
    forge.seedBranch('main', BASE_SHA)
    const probes: string[] = []
    const exists = forge.remoteBranchExists.bind(forge)
    forge.remoteBranchExists = async (branch) => {
      probes.push(branch)
      return exists(branch)
    }
    const h = harness({
      forge,
      tickets: [
        readyTicket('BLOCKED', { blockedBy: ['OPEN'] }),
        readyTicket('OPEN', { state: 'Todo' }),
      ],
      nameSlug: async () => 'login-rate-limit',
    })
    await h.dispatcher.tick()
    h.clock.advance(60_000)
    await h.dispatcher.tick()
    await h.dispatcher.tick()
    expect(probes).toEqual([])
    h.tickets.add(readyTicket('T-1'))
    h.clock.advance(60_000)
    expect((await h.dispatcher.tick()).dispatched).toBe(1)
    expect(probes).toEqual(['ab/login-rate-limit'])
    h.clock.advance(60_000)
    await h.dispatcher.tick()
    expect(probes).toEqual(['ab/login-rate-limit'])
  })

  test('a failed remote branch probe fails naming closed and hands the claim back', async () => {
    const forge = new FakeForge()
    forge.seedBranch('main', BASE_SHA)
    forge.remoteBranchExists = async () => {
      throw new Error('forge offline')
    }
    const h = harness({ forge, tickets: [readyTicket('T-1')] })
    await expect(h.dispatcher.tick()).rejects.toThrow('ticket preparation failed (naming)')
    expect(await h.store.listBuilds()).toEqual([])
    expect(h.tickets.transitions).toContainEqual({ id: 'T-1', state: 'Ready' })
  })

  test('a forge without remote branch existence keeps store-only deduplication', async () => {
    const forge = new FakeForge()
    forge.seedBranch('main', BASE_SHA)
    forge.remoteBranches.set('ab/login-rate-limit', 'foreign')
    const dispatchForge = new Proxy(forge, {
      get: (target, key, receiver) =>
        key === 'remoteBranchExists' ? undefined : Reflect.get(target, key, receiver),
      has: (target, key) => key !== 'remoteBranchExists' && Reflect.has(target, key),
    })
    const h = harness({
      forge,
      dispatchForge,
      tickets: [readyTicket('T-1')],
      nameSlug: async () => 'login-rate-limit',
    })
    expect((await h.dispatcher.tick()).dispatched).toBe(1)
    expect((await h.store.listBuilds()).map((r) => r.slug)).toEqual(['login-rate-limit'])
  })
})

// ── Invocation budget (deadlineAt, AUT-319) ──────────────────────────────────

describe('Dispatcher invocation budget', () => {
  test('a tick whose budget is already spent performs no stage work and returns the empty report', async () => {
    const h = harness({ tickets: [readyTicket('T-1')] })

    const report = await h.dispatcher.tick({ deadlineAt: h.clock().getTime() - 1000 })

    // No fabricated counts, no stage entry: no ticket claim, no launch, no
    // forge probe, no build created — the whole pass is deferred.
    expect(report).toEqual(emptyTickReport())
    expect(h.tickets.claims).toEqual([])
    expect(h.launches).toEqual([])
    expect(h.forge.getPrStateCalls).toEqual([])
    expect(await h.store.listBuilds()).toEqual([])
  })

  test('a slow claim that spends the budget mid-dispatch stops the ready loop before the next ticket claim', async () => {
    let h!: Harness
    // The claim transport call for the first ticket overruns the invocation
    // bound (one slow forge/store round trip). The gate is per ticket, so the
    // first ticket still dispatches completely; the second is left
    // un-attempted for the next invocation.
    h = harness({
      tickets: [readyTicket('T-1'), readyTicket('T-2', { title: 'Add retry budget' })],
      toml: 'capacity = 2\n',
      wrapTickets: (source) =>
        new Proxy(source, {
          get(target, property, receiver) {
            if (property === 'claim') {
              return async (id: string): Promise<boolean> => {
                h.clock.advance(60_000)
                return target.claim(id)
              }
            }
            return Reflect.get(target, property, receiver)
          },
        }) as FakeTicketSource,
    })

    // Enough budget to start one preparation (the 30 s default estimate)
    // before intake's scan-completion reserve (5 s, #1460).
    const deadline = h.clock().getTime() + 36_000
    const report = await h.dispatcher.tick({ deadlineAt: deadline })

    // Ticket 1 dispatched; ticket 2's claim (a transport call) never started.
    expect(report.dispatched).toBe(1)
    expect(h.tickets.claims).toEqual(['T-1'])
    expect(h.launches).toEqual(['add-rate-limiting'])
    const builds = await h.store.listBuilds()
    expect(builds.map((build) => build.slug)).toEqual(['add-rate-limiting'])
  })

  test('a slow forge probe that spends the budget mid-janitor stops the record loop before the next PR probe', async () => {
    const h = harness({
      tickets: [readyTicket('T-1', { labels: [] })],
      toml: 'capacity = 10\n',
    })
    await seedBuild(h, { slug: 'pr-probe-first', pr: { ...PR, number: 11 } })
    await seedBuild(h, { slug: 'pr-probe-second', pr: { ...PR, number: 12 } })
    h.forge.setPrState(11, { state: 'merged', sha: 'squash-11' })
    h.forge.setPrState(12, { state: 'merged', sha: 'squash-12' })
    // The first PR probe overruns the invocation bound; the second build's
    // probe must never start.
    const getPrState = h.forge.getPrState.bind(h.forge)
    h.forge.getPrState = async (workspacePath, number) => {
      h.clock.advance(60_000)
      return getPrState(workspacePath, number)
    }

    const deadline = h.clock().getTime() + 1000
    const report = await h.dispatcher.tick({ deadlineAt: deadline })

    // Both builds owe their next run, so the deferred stage launched them as
    // continuations (#1491) before the janitor. Only the first build was then
    // probed (and settled — merged is its durable boundary); the second
    // build's forge probe was never started, and no later stage (recovery,
    // resume, sweep, dispatch) ran either.
    const { stages, ...counts } = report
    expect(counts).toEqual({ ...emptyTickReport(), merged: 1, swept: 2 })
    expect(stages?.at(-1)).toMatchObject({ stage: 'janitor', items: 1, stopped: 'deadline' })
    expect(h.forge.getPrStateCalls).toEqual([
      { workspacePath: '/ws/ab/pr-probe-first', number: 11 },
    ])
    expect(h.launches).toEqual(['pr-probe-first', 'pr-probe-second'])
    expect(h.tickets.claims).toEqual([])
  })

  test('hosted store calls inside each pass stage name that stage and keep the run', async () => {
    const clock = manualClock()
    const seen: (StoreCaller | undefined)[] = []
    const store = new Proxy(new MemoryBuildStore({ clock }), {
      get(target, key) {
        const value = Reflect.get(target, key, target) as unknown
        if (typeof value !== 'function') return value
        return (...args: unknown[]) => {
          seen.push(currentStoreCaller())
          return value.apply(target, args)
        }
      },
    }) as BuildStore
    const h = harness({ clock, store, tickets: [readyTicket('T-1')] })
    await seedBuild(h, { slug: 'pr-probe', pr: { ...PR, number: 11 } })
    // A recorded execution still open: no continuation, so the lease sweep
    // reads it.
    await seedBuild(h, { slug: 'open-run' })
    await h.store.append('open-run', {
      actor: DISPATCHER,
      type: 'execution.started',
      payload: { provider: 'fake', workspaceRef: '/ws/ab/open-run', instance: 'open-run-1' },
    })
    seen.length = 0
    await withStoreCaller({ kind: 'dispatcher', run: 'r' }, () =>
      h.dispatcher.tick({ deadlineAt: clock().getTime() + 60_000 }),
    )
    const stages = new Set(seen.map((caller) => (caller as { stage?: string } | undefined)?.stage))
    for (const stage of stages) expect([undefined, ...PASS_STAGE_NAMES]).toContain(stage as never)
    for (const stage of ['janitor', 'sweep', 'intake']) expect(stages).toContain(stage)
    expect(seen.every((caller) => caller?.kind === 'dispatcher' && caller.run === 'r')).toBe(true)
  })

  test('a claim that spends the budget leaves the harvest trigger unstarted', async () => {
    let h!: Harness
    let harvests = 0
    h = harness({
      tickets: [readyTicket('T-1')],
      startHarvest: () => {
        harvests += 1
      },
      wrapTickets: (source) => {
        const claim = source.claim.bind(source)
        source.claim = async (id: string) => {
          h.clock.advance(60_000)
          return claim(id)
        }
        return source
      },
    })
    // Enough budget to start one preparation (the 30 s default estimate)
    // before intake's scan-completion reserve (5 s, #1460).
    const report = await h.dispatcher.tick({ deadlineAt: h.clock().getTime() + 36_000 })
    expect(report.dispatched).toBe(1)
    expect(harvests).toBe(0)
  })
})

// ── Harvest coordination (§12) ───────────────────────────────────────────────

describe('Dispatcher harvest coordination', () => {
  test('starts harvest after ready-ticket dispatch without folding its later outcome into this tick', async () => {
    let h!: Harness
    h = harness({
      tickets: [readyTicket('T-harvest', { title: 'Harvest ordering' })],
      startHarvest: () => {
        expect(h.launches).toEqual(['harvest-ordering'])
      },
    })

    expect(await h.dispatcher.tick()).toEqual({
      ...emptyTickReport(),
      dispatched: 1,
    })
  })

  test('a long harvest promise does not delay tick completion', async () => {
    let release!: () => void
    const gate = new Promise<void>((resolve) => {
      release = resolve
    })
    let started = false
    const h = harness({
      startHarvest: async () => {
        started = true
        await gate
      },
    })

    const result = await Promise.race([
      h.dispatcher.tick(),
      new Promise<'timed-out'>((resolve) => setTimeout(() => resolve('timed-out'), 20)),
    ])
    expect(result).not.toBe('timed-out')
    expect(started).toBe(true)
    release()
  })

  test('an acknowledged pause gates every tick, while an unacknowledged pause still launches settlement', async () => {
    let calls = 0
    const h = harness({
      startHarvest: () => {
        calls += 1
      },
    })
    await h.store.ensureRepo(REPO)
    await h.store.appendRepo(REPO, {
      actor: humanActor('operator'),
      type: 'harvest.pause-requested',
      payload: {},
    })

    await h.dispatcher.tick()
    expect(calls).toBe(1)
    await h.store.appendRepo(REPO, {
      actor: KERNEL,
      type: 'harvest.paused',
      payload: {},
    })
    await h.dispatcher.tick()
    await h.dispatcher.tick({ acceptNewWork: false })
    expect(calls).toBe(1)
  })

  test('a pending resume reopens harvest launch even while drained and at build capacity', async () => {
    let calls = 0
    const h = harness({
      startHarvest: () => {
        calls += 1
      },
    })
    await seedBuild(h, { slug: 'capacity-holder' })
    await h.store.claimLease('capacity-holder', 'live-runner', 3_600_000)
    await h.store.ensureRepo(REPO)
    await h.store.appendRepo(REPO, {
      actor: humanActor('operator'),
      type: 'harvest.pause-requested',
      payload: {},
    })
    await h.store.appendRepo(REPO, {
      actor: KERNEL,
      type: 'harvest.paused',
      payload: {},
    })
    await h.store.appendRepo(REPO, {
      actor: humanActor('operator'),
      type: 'harvest.resume-requested',
      payload: {},
    })

    expect(await h.dispatcher.tick({ acceptNewWork: false })).toEqual(emptyTickReport())
    expect(calls).toBe(1)
    expect(h.launches).toEqual([])
  })

  test('a shadowed errored run is selected for automatic recovery on every eligible tick', async () => {
    let calls = 0
    const h = harness({
      startHarvest: () => {
        calls += 1
      },
    })
    await seedBuild(h, { slug: 'capacity-holder' })
    await h.store.claimLease('capacity-holder', 'live-runner', 3_600_000)
    await h.store.ensureRepo(REPO)
    await h.store.appendRepo(REPO, {
      actor: KERNEL,
      type: 'harvest.started',
      payload: {
        run: 'h_errored',
        observations: [{ build: 'capacity-holder', seq: 1 }],
        scan: { kind: 'harvest-scan', rev: 0 },
      },
    })
    await h.store.appendRepo(REPO, {
      actor: KERNEL,
      type: 'harvest.failed',
      payload: {
        run: 'h_errored',
        step: 'file',
        attempt: 2,
        error: 'ticket provider unavailable',
        willRetry: false,
      },
    })
    await h.store.appendRepo(REPO, {
      actor: KERNEL,
      type: 'harvest.started',
      payload: {
        run: 'h_later_completed',
        observations: [{ build: 'later-build', seq: 1 }],
        scan: { kind: 'harvest-scan', rev: 1 },
      },
    })
    await h.store.appendRepo(REPO, {
      actor: KERNEL,
      type: 'harvest.completed',
      payload: {
        run: 'h_later_completed',
        dispositions: [
          {
            occurrence: { build: 'later-build', seq: 1 },
            action: 'suppressed',
            proposalKey: 'later-completed',
          },
        ],
        report: { kind: 'harvest-report', rev: 1 },
      },
    })

    expect(await h.dispatcher.tick()).toEqual(emptyTickReport())
    expect(await h.dispatcher.tick({ acceptNewWork: false })).toEqual(emptyTickReport())
    expect(calls).toBe(2)

    await h.store.appendRepo(REPO, {
      actor: humanActor('operator'),
      type: 'harvest.resume-requested',
      payload: {},
    })
    expect(await h.dispatcher.tick({ acceptNewWork: false })).toEqual(emptyTickReport())
    expect(calls).toBe(3)
    expect(h.launches).toEqual([])
  })

  test('an exhausted attention barrier suppresses repeated ticks until a human acknowledgement request', async () => {
    let calls = 0
    const h = harness({
      startHarvest: () => {
        calls += 1
      },
    })
    await h.store.ensureRepo(REPO)
    await h.store.appendRepo(REPO, {
      actor: KERNEL,
      type: 'harvest.started',
      payload: {
        run: 'h_exhausted',
        observations: [{ build: 'old-build', seq: 1 }],
        scan: { kind: 'harvest-scan', rev: 0 },
      },
    })
    await h.store.appendRepo(REPO, {
      actor: KERNEL,
      type: 'harvest.failed',
      payload: {
        run: 'h_exhausted',
        step: 'synthesize',
        round: 1,
        attempt: 2,
        error: 'provider unavailable',
        willRetry: false,
      },
    })
    for (const attempt of [1, 2]) {
      await h.store.appendRepo(REPO, {
        actor: KERNEL,
        type: 'harvest.recovery-requested',
        payload: { run: 'h_exhausted', attempt, limit: 2 },
      })
      await h.store.appendRepo(REPO, {
        actor: KERNEL,
        type: 'harvest.resumed',
        payload: {},
      })
      await h.store.appendRepo(REPO, {
        actor: KERNEL,
        type: 'harvest.failed',
        payload: {
          run: 'h_exhausted',
          step: 'synthesize',
          round: 1,
          attempt: attempt + 2,
          error: 'provider unavailable',
          willRetry: false,
        },
      })
    }
    await h.store.appendRepo(REPO, {
      actor: KERNEL,
      type: 'harvest.started',
      payload: {
        run: 'h_later_terminal',
        observations: [{ build: 'later-build', seq: 1 }],
        scan: { kind: 'harvest-scan', rev: 1 },
      },
    })
    await h.store.appendRepo(REPO, {
      actor: KERNEL,
      type: 'harvest.completed',
      payload: {
        run: 'h_later_terminal',
        dispositions: [
          {
            occurrence: { build: 'later-build', seq: 1 },
            action: 'suppressed',
            proposalKey: 'later-terminal',
          },
        ],
        report: { kind: 'harvest-report', rev: 1 },
      },
    })
    await h.store.appendRepo(REPO, {
      actor: KERNEL,
      type: 'harvest.recovery-exhausted',
      payload: {
        run: 'h_exhausted',
        step: 'synthesize',
        round: 1,
        error: 'provider unavailable',
        attempts: 2,
        limit: 2,
        releasedObservations: [{ build: 'old-build', seq: 1 }],
        committedDispositions: [],
        pendingProposals: [],
      },
    })

    await h.dispatcher.tick()
    await h.dispatcher.tick({ acceptNewWork: false })
    expect(calls).toBe(0)

    await h.store.appendRepo(REPO, {
      actor: humanActor('operator'),
      type: 'harvest.resume-requested',
      payload: {},
    })
    await h.dispatcher.tick({ acceptNewWork: false })
    expect(calls).toBe(1)
  })

  test('harvest remains independent of drain and occupied build capacity', async () => {
    let calls = 0
    const h = harness({
      tickets: [readyTicket('T-blocked-by-capacity')],
      startHarvest: () => {
        calls += 1
      },
    })
    await seedBuild(h, { slug: 'capacity-holder' })
    await h.store.claimLease('capacity-holder', 'live-runner', 3_600_000)

    expect(await h.dispatcher.tick({ acceptNewWork: false })).toEqual(emptyTickReport())
    expect(await h.dispatcher.tick()).toEqual({ ...emptyTickReport(), queued: 1 })
    expect(calls).toBe(2)
    expect(h.launches).toEqual([])
    expect(h.tickets.claims).toEqual([])
  })
})

// ── Janitor (§15.7, D1) ──────────────────────────────────────────────────────

describe('Dispatcher tick-time intake gate', () => {
  test('drained skips even listing/claiming ready tickets; a later normal tick dispatches', async () => {
    const h = harness({ tickets: [readyTicket('T-drain')] })
    const listReady = h.tickets.listReady.bind(h.tickets)
    let lists = 0
    h.tickets.listReady = async (...args) => {
      lists += 1
      return listReady(...args)
    }

    expect(await h.dispatcher.tick({ acceptNewWork: false })).toEqual(emptyTickReport())
    expect(lists).toBe(0)
    expect(h.tickets.claims).toEqual([])
    expect(await h.store.listBuilds()).toEqual([])

    expect(await h.dispatcher.tick()).toEqual({
      ...emptyTickReport(),
      dispatched: 1,
    })
    expect(lists).toBe(1)
    expect(h.tickets.claims).toEqual(['T-drain'])
  })

  test('observation-only ready listing reports depth without claim or build side effects', async () => {
    const h = harness({ tickets: [readyTicket('T-observe')] })
    const observed = await h.dispatcher.observeReady()
    expect(observed).toEqual({ queued: 1, invalidTickets: 0, ticketDiagnostics: [] })
    expect(h.tickets.claims).toEqual([])
    expect(await h.store.listBuilds()).toEqual([])
  })

  test('drained still performs janitor completion without refilling capacity', async () => {
    const h = harness({ tickets: [readyTicket('T-next')] })
    const slug = await seedBuild(h, { pr: PR })
    h.forge.setPrState(1, { state: 'merged', sha: 'squash-drain' })

    expect(await h.dispatcher.tick({ acceptNewWork: false })).toEqual({
      ...emptyTickReport(),
      merged: 1,
    })
    expect((await h.store.getEvents(slug)).map((e) => e.type)).toContain('build.completed')
    expect(h.tickets.claims).toEqual([])
  })

  test('drained still sweeps a stale runner', async () => {
    const h = harness({ tickets: [readyTicket('T-next')] })
    const slug = await seedBuild(h)

    expect(await h.dispatcher.tick({ acceptNewWork: false })).toEqual({
      ...emptyTickReport(),
      swept: 1,
    })
    expect(h.launches).toEqual([slug])
    expect(h.tickets.claims).toEqual([])
  })
})

// ── Repository-wide pause hold ───────────────────────────────────────────────

/** Write the repository-wide quiescence fact the dashboard's pause-all writes. */
async function pauseRepo(store: BuildStore, enabled: boolean, repo = REPO): Promise<void> {
  await store.ensureRepo(repo)
  await store.appendRepo(repo, {
    actor: humanActor('operator'),
    type: 'dispatcher.pause-set',
    payload: { enabled },
  })
}

describe('Dispatcher repository pause hold', () => {
  test('recovery does not complete an interrupted dispatch while the repository is paused', async () => {
    const h = harness({ tickets: [readyTicket('T-recover')] })
    await seedInterrupted(h, 'held-recovery')
    await pauseRepo(h.store, true)

    expect(await h.dispatcher.tick()).toEqual(emptyTickReport())
    expect(h.launches).toEqual([])
    // Nothing durable happened either: no workspace, no dispatched comment.
    const types = (await h.store.getEvents('held-recovery')).map((event) => event.type)
    expect(types).toEqual(['build.created'])

    await pauseRepo(h.store, false)
    expect(await h.dispatcher.tick()).toEqual({ ...emptyTickReport(), recovered: 1 })
    expect(h.launches).toEqual(['held-recovery'])
  })

  test('startup resume does not attach a runner to a queued build while paused', async () => {
    const h = harness()
    // No ticket on the record, so recovery skips it; a healthy lease, so the
    // sweep skips it. Startup resume is the only stage that can reach it.
    const slug = await seedBuild(h, { attached: false })
    await h.store.claimLease(slug, 'runner-1', 3_600_000)
    await pauseRepo(h.store, true)

    expect(await h.dispatcher.tick({ resumeCurrent: true })).toEqual(emptyTickReport())
    expect(h.launches).toEqual([])

    await pauseRepo(h.store, false)
    expect(await h.dispatcher.tick({ resumeCurrent: true })).toEqual({
      ...emptyTickReport(),
      resumed: 1,
    })
    expect(h.launches).toEqual([slug])
  })

  test('the lease sweep leaves a queued build with an expired lease held', async () => {
    const h = harness()
    const slug = await seedBuild(h, { attached: false })
    await pauseRepo(h.store, true)

    expect(await h.dispatcher.tick()).toEqual(emptyTickReport())
    expect(h.launches).toEqual([])

    await pauseRepo(h.store, false)
    expect(await h.dispatcher.tick()).toEqual({ ...emptyTickReport(), swept: 1 })
    expect(h.launches).toEqual([slug])
  })

  test('a running build with a dead runner is still swept — the hold never strands command delivery', async () => {
    const h = harness()
    const slug = await seedBuild(h)
    await h.store.claimLease(slug, 'runner-1', 1000)
    h.clock.advance(2000)
    await pauseRepo(h.store, true)

    expect(await h.dispatcher.tick()).toEqual({ ...emptyTickReport(), swept: 1 })
    expect(h.launches).toEqual([slug])
  })

  test('an abort on a queued build is still honored while paused', async () => {
    const h = harness({ tickets: [readyTicket('T-queued-abort', { labels: [] })] })
    const slug = await seedBuild(h, {
      slug: 'paused-abort',
      ticketId: 'T-queued-abort',
      attached: false,
    })
    await h.store.append(slug, {
      actor: humanActor('operator'),
      type: 'build.abort-requested',
      payload: { reason: 'cancel queued work' },
    })
    await pauseRepo(h.store, true)

    expect(await h.dispatcher.tick()).toEqual({ ...emptyTickReport(), abandoned: 1 })
    expect(reduceBuild(await h.store.getEvents(slug))).toMatchObject({
      status: 'done',
      outcome: 'abandoned',
    })
  })

  test('a discard on a queued build is still honored while paused', async () => {
    const h = harness({ tickets: [readyTicket('T-recover')] })
    await seedInterrupted(h, 'paused-discard')
    await h.store.append('paused-discard', {
      actor: humanActor('operator'),
      type: 'build.discard-requested',
      payload: {},
    })
    await pauseRepo(h.store, true)

    // The discard returns the ticket to Ready, and the ready scan still runs
    // while paused, so the standing queue-depth report picks it straight back
    // up — it is simply not claimed into a new build until the resume.
    expect(await h.dispatcher.tick()).toEqual({
      ...emptyTickReport(),
      discarded: 1,
      queued: 1,
    })
    expect(reduceBuild(await h.store.getEvents('paused-discard'))).toMatchObject({
      status: 'done',
      outcome: 'discarded',
    })
    // …and no second build was created from it while the pause holds.
    expect(await h.store.listBuilds()).toHaveLength(1)
  })

  test('intake off on its own leaves an already-queued build launchable', async () => {
    // The spec's settled decision: intake governs new ticket intake, not work
    // the repository has already accepted. No pause fact is written here.
    const swept = harness()
    const slug = await seedBuild(swept, { attached: false })
    expect(await swept.dispatcher.tick({ acceptNewWork: false })).toEqual({
      ...emptyTickReport(),
      swept: 1,
    })
    expect(swept.launches).toEqual([slug])

    const recovered = harness({ tickets: [readyTicket('T-recover')] })
    await seedInterrupted(recovered, 'intake-off-recovery')
    expect(await recovered.dispatcher.tick({ acceptNewWork: false })).toEqual({
      ...emptyTickReport(),
      recovered: 1,
    })
    expect(recovered.launches).toEqual(['intake-off-recovery'])
  })

  test('the dispatch stage claims no ticket while paused, but still reports queue depth', async () => {
    // Reachable only when intake is back on without a resume (or when the
    // intake write failed after the pause write landed).
    const h = harness({ tickets: [readyTicket('T-held')] })
    await pauseRepo(h.store, true)

    expect(await h.dispatcher.tick()).toEqual({ ...emptyTickReport(), queued: 1 })
    expect(h.tickets.claims).toEqual([])
    expect(await h.store.listBuilds()).toEqual([])

    await pauseRepo(h.store, false)
    h.clock.advance(60_000)
    expect(await h.dispatcher.tick()).toEqual({ ...emptyTickReport(), dispatched: 1 })
    expect(h.tickets.claims).toEqual(['T-held'])
  })

  test('the hold survives a dispatcher restart and is not defeated by re-running dispatch', async () => {
    const seeded = harness({ tickets: [readyTicket('T-recover')] })
    await seedInterrupted(seeded, 'restart-held')
    await pauseRepo(seeded.store, true)

    // A brand-new Dispatcher over the same store: nothing but the durable
    // journal carries the hold across the restart. File-level reopen
    // durability is the local store's own test.
    const h = harness({ tickets: [readyTicket('T-recover')], store: seeded.store })
    expect(await h.dispatcher.tick()).toEqual(emptyTickReport())
    expect(await h.dispatcher.tick()).toEqual(emptyTickReport())
    expect(h.launches).toEqual([])

    await pauseRepo(h.store, false)
    expect(await h.dispatcher.tick()).toEqual({ ...emptyTickReport(), recovered: 1 })
    expect(h.launches).toEqual(['restart-held'])
  })

  test('a bulk pause whose intake write fails still leaves queued work unlaunchable', async () => {
    // The composed proof that the write order is load-bearing: under the
    // reverse order the pause fact never lands and this tick launches.
    const h = harness({ tickets: [readyTicket('T-recover')] })
    await seedInterrupted(h, 'partial-pause')
    const failing = withFailingRepoAppend(h.store, 'dispatcher.intake-set')

    await expect(
      bulkControlRepository({
        store: failing,
        repo: REPO,
        env: { USER: 'operator' },
        direction: 'pause',
      }),
    ).rejects.toThrow(/dispatcher.intake-set/)

    expect(await h.dispatcher.tick()).toEqual(emptyTickReport())
    expect(h.launches).toEqual([])
  })

  test('another repository’s pause does not hold this one, and vice versa', async () => {
    const h = harness()
    const slug = await seedBuild(h, { attached: false })
    await pauseRepo(h.store, true, '/repos/elsewhere')
    // This repository has no row at all, and still ticks normally.
    expect(await h.store.getRepo(REPO)).toBeNull()

    expect(await h.dispatcher.tick()).toEqual({ ...emptyTickReport(), swept: 1 })
    expect(h.launches).toEqual([slug])

    // With THIS repo paused, a foreign build record is likewise untouched —
    // it was never this dispatcher's to launch.
    const foreign = harness()
    await seedBuild(foreign, { slug: 'foreign-build', repo: '/repos/elsewhere', attached: false })
    await pauseRepo(foreign.store, true)
    expect(await foreign.dispatcher.tick()).toEqual(emptyTickReport())
    expect(foreign.launches).toEqual([])
    expect(reduceBuild(await foreign.store.getEvents('foreign-build')).status).toBe('queued')
  })
})

describe('Dispatcher in-flight creation gate', () => {
  test('a ready scan racing reservation, source create, and blocker filing withholds then gates the fresh dependency', async () => {
    const creationKey = crypto.randomUUID()
    let firstListing = true
    let h!: Harness
    h = harness({
      tickets: [
        readyTicket('T-created', { title: 'Generated work', creationKey }),
        readyTicket('T-blocker', { title: 'Prerequisite', state: 'In Progress' }),
      ],
      wrapTickets: (source) => {
        const listReady = source.listReady.bind(source)
        source.listReady = async (criteria) => {
          const stale = await listReady(criteria)
          if (!firstListing) return stale
          firstListing = false
          // The source listing has captured the newly visible ticket without
          // blockers. Filing then finishes entirely before dispatch receives
          // that stale projection, reproducing the production race.
          await h.store.appendRepo(REPO, {
            actor: KERNEL,
            type: 'harvest.proposal.id-reserved',
            payload: { run: 'h_race', proposalKey: 'cluster-race', id: creationKey },
          })
          await source.addBlocker('T-created', 'T-blocker')
          await h.store.appendRepo(REPO, {
            actor: KERNEL,
            type: 'harvest.proposal.filed',
            payload: {
              run: 'h_race',
              proposalKey: 'cluster-race',
              ticket: { source: 'fake', id: 'T-created', title: 'Generated work' },
            },
          })
          return stale
        }
        return source
      },
    })
    await h.store.ensureRepo(REPO)
    await h.store.appendRepo(REPO, {
      actor: KERNEL,
      type: 'harvest.started',
      payload: {
        run: 'h_race',
        observations: [{ build: 'origin', seq: 1 }],
        scan: { kind: 'harvest-scan', rev: 0 },
      },
    })

    const raced = await h.dispatcher.tick()
    expect(raced).toMatchObject({
      queued: 1,
      creationWithheld: 1,
      dependencyBlocked: 0,
      dispatched: 0,
    })
    expect(raced.creationDiagnostics).toEqual([
      expect.stringContaining('ticket T-created: creation withheld — Harvest run h_race'),
    ])
    expect(h.tickets.claims).toEqual([])
    expect(h.tickets.dependencyQueries).toEqual([])
    expect(await h.store.listBuilds()).toEqual([])
    expect(h.workspaces.provisions).toEqual([])
    expect(h.launches).toEqual([])

    // The conservative current-scan hold is gone. A fresh source projection
    // now carries the blocker written by filing, so the ordinary dependency
    // gate — not the creation gate — explains why the ticket still waits.
    h.clock.advance(60_000)
    const blocked = await h.dispatcher.tick()
    expect(blocked).toMatchObject({
      queued: 1,
      creationWithheld: 0,
      dependencyBlocked: 1,
      dispatched: 0,
    })
    expect(blocked.dependencyDiagnostics).toEqual([
      'ticket T-created blocked by T-blocker (not complete)',
    ])
    expect(h.tickets.claims).toEqual([])

    await h.tickets.transition('T-blocker', 'Done')
    h.clock.advance(60_000)
    expect(await h.dispatcher.tick()).toEqual({ ...emptyTickReport(), dispatched: 1 })
    expect(h.tickets.claims).toEqual(['T-created'])
  })
  test('a held ticket spends no capacity and a later ready ticket dispatches', async () => {
    const creationKey = crypto.randomUUID()
    const h = harness({
      tickets: [
        readyTicket('T-held', { title: 'Held generated work', creationKey, target: 'UNCLAIMED' }),
        readyTicket('T-next', { title: 'Independent work' }),
      ],
    })
    await h.store.ensureRepo(REPO)
    await h.store.appendRepo(REPO, {
      actor: KERNEL,
      type: 'harvest.started',
      payload: {
        run: 'h_active',
        observations: [{ build: 'origin', seq: 1 }],
        scan: { kind: 'harvest-scan', rev: 0 },
      },
    })
    await h.store.appendRepo(REPO, {
      actor: KERNEL,
      type: 'harvest.proposal.id-reserved',
      payload: { run: 'h_active', proposalKey: 'cluster-held', id: creationKey },
    })

    expect(await h.dispatcher.tick()).toEqual({
      ...emptyTickReport(),
      queued: 1,
      creationWithheld: 1,
      creationDiagnostics: [expect.stringContaining('ticket T-held: creation withheld')],
      dispatched: 1,
    })
    expect(h.tickets.claims).toEqual(['T-next'])
  })
})

describe('Dispatcher dependency gate', () => {
  /** readyState pins the candidate set to Ready tickets, so a blocker parked
   * in another state is a dependency and not itself dispatchable work — the
   * arrangement these tests are actually about. */
  const CAPACITY_2 = ['capacity = 2', '[tickets]', 'source = "file"', 'readyState = "Ready"'].join(
    '\n',
  )

  test('27-ticket milestone chain reads only the completed boundary', async () => {
    const tickets = Array.from({ length: 27 }, (_, index) => {
      const n = index + 1
      return readyTicket(`T-${n}`, {
        title: `Milestone number ${n}`,
        state: n <= 7 ? 'Done' : 'Ready',
        ...(n > 1 ? { blockedBy: [`T-${n - 1}`] } : {}),
      })
    })
    const h = harness({ tickets, toml: CAPACITY_2 })
    const report = await h.dispatcher.tick()
    expect(h.tickets.dependencyQueries).toEqual([['T-7']])
    expect(h.tickets.claims).toEqual(['T-8'])
    expect(report.dispatched).toBe(1)
    expect(report.dependencyBlocked).toBe(19)
    expect(report.dependencyDiagnostics).toEqual(
      Array.from(
        { length: 19 },
        (_, i) => `ticket T-${i + 9} blocked by T-${i + 8} (not complete)`,
      ),
    )
  })

  test('completed branches stop before missing and cycling history', async () => {
    const h = harness({
      tickets: [
        readyTicket('A', { blockedBy: ['B'] }),
        readyTicket('B', { state: 'Done', blockedBy: ['missing', 'C'] }),
        readyTicket('C', { state: 'In Progress', blockedBy: ['C'] }),
      ],
      toml: CAPACITY_2,
    })
    const report = await h.dispatcher.tick()
    expect(report.dispatched).toBe(1)
    expect(report.dependencyDiagnostics).toEqual([])
    expect(h.tickets.dependencyQueries).toEqual([['B']])
  })

  test('mixed ready and non-ready cycles traverse listing facts', async () => {
    const h = harness({
      tickets: [
        readyTicket('A', { blockedBy: ['B'] }),
        readyTicket('B', { blockedBy: ['C'] }),
        readyTicket('C', { state: 'In Progress', blockedBy: ['A'] }),
      ],
      toml: CAPACITY_2,
    })
    const report = await h.dispatcher.tick()
    expect(report.dependencyDiagnostics).toEqual([
      'ticket A: dependency cycle A → B → C → A',
      'ticket B: dependency cycle B → C → A → B',
    ])
    expect(h.tickets.dependencyQueries).toEqual([['C']])
  })

  test('cached history cannot close a cycle through a completed node', async () => {
    const h = harness({
      tickets: [
        readyTicket('C', { blockedBy: ['B'] }),
        readyTicket('A', { blockedBy: ['C'] }),
        readyTicket('B', { state: 'Done', blockedBy: ['C'] }),
      ],
      toml: CAPACITY_2,
    })
    const report = await h.dispatcher.tick()
    expect(report.dependencyDiagnostics).toEqual(['ticket A blocked by C (not complete)'])
    expect(h.tickets.dependencyQueries).toEqual([['B']])
  })

  test('active-build listing members remain dependency facts', async () => {
    const h = harness({
      tickets: [
        readyTicket('A', { blockedBy: ['B'] }),
        readyTicket('B', { title: 'Active prerequisite' }),
      ],
      toml: CAPACITY_2,
    })
    await seedBuild(h, { slug: 'active-prerequisite', ticketId: 'B' })
    const report = await h.dispatcher.tick()
    expect(report.dependencyDiagnostics).toEqual(['ticket A blocked by B (not complete)'])
    expect(h.tickets.dependencyQueries).toEqual([])
  })

  test('ready listing facts refresh on the next tick', async () => {
    const h = harness({
      tickets: [
        readyTicket('A', { blockedBy: ['B'] }),
        readyTicket('B', { blockedBy: ['missing'] }),
      ],
      toml: CAPACITY_2,
    })
    const first = await h.dispatcher.tick()
    expect(first.dependencyBlocked).toBe(2)
    expect(first.dependencyDiagnostics).toContain(
      'ticket B blocked by missing, which does not exist in this ticket source',
    )
    expect(await h.store.listBuilds()).toEqual([])
    expect(h.tickets.dependencyQueries).toEqual([['missing']])
    await h.tickets.transition('B', 'Done')
    h.clock.advance(60_000)
    const report = await h.dispatcher.tick()
    expect(report.dispatched).toBe(1)
    expect(report.dependencyDiagnostics).toEqual([])
    expect(h.tickets.dependencyQueries).toEqual([['missing'], ['B']])
  })
  test('an unresolved blocker: not claimed, no build, no workspace, no comment; it completes and the NEXT tick dispatches', async () => {
    const h = harness({
      tickets: [
        readyTicket('T-1', { title: 'Blocked work', blockedBy: ['T-9'] }),
        readyTicket('T-9', { title: 'The blocker', state: 'In Progress' }),
      ],
      toml: CAPACITY_2,
    })

    const report = await h.dispatcher.tick()

    expect(report.dependencyBlocked).toBe(1)
    expect(report.dependencyDiagnostics).toEqual(['ticket T-1 blocked by T-9 (not complete)'])
    expect(h.tickets.dependencyQueries).toEqual([['T-9']])
    // Never claimed (§12: the gate precedes claim-before-launch)…
    expect(h.tickets.claims).not.toContain('T-1')
    // …no build, no workspace, no projection outward.
    expect((await h.store.listBuilds()).map((b) => b.slug)).not.toContain('blocked-work')
    expect(h.workspaces.provisions.map((p) => p.branch)).not.toContain('ab/blocked-work')
    expect(h.tickets.comments.map((c) => c.id)).not.toContain('T-1')
    expect(h.launches).not.toContain('blocked-work')

    // Native lifecycle only: the blocker reaches the source's done state, and
    // the next tick dispatches with no manual step.
    await h.tickets.transition('T-9', 'Done')
    h.clock.advance(60_000)
    const second = await h.dispatcher.tick()
    expect(h.tickets.dependencyQueries).toEqual([['T-9'], ['T-9']])
    expect(second.dependencyBlocked).toBe(0)
    expect(second.dependencyDiagnostics).toEqual([])
    expect(second.dispatched).toBe(1)
    expect((await h.store.listBuilds()).map((b) => b.slug)).toContain('blocked-work')
  })

  /** The strongest test here: a blocked ticket must not spend a slot. With
   * capacity 1 and the blocked ticket first in the ready list, the eligible
   * one behind it still dispatches in the SAME tick. */
  test('a blocked ticket consumes no capacity — the next eligible ticket still dispatches', async () => {
    const h = harness({
      tickets: [
        readyTicket('T-1', { title: 'Blocked work', blockedBy: ['T-9'] }),
        readyTicket('T-2', { title: 'Free work' }),
        readyTicket('T-9', { title: 'The blocker', state: 'In Progress' }),
      ],
      toml: ['capacity = 1', '[tickets]', 'source = "file"', 'readyState = "Ready"'].join('\n'),
    })

    const report = await h.dispatcher.tick()

    expect(report.dependencyBlocked).toBe(1)
    expect(report.dispatched).toBe(1)
    expect((await h.store.listBuilds()).map((b) => b.slug)).toEqual(['free-work'])
  })

  test('a dependency cycle or self-dependency keeps every affected ticket undispatched and names the loop', async () => {
    const h = harness({
      tickets: [
        readyTicket('T-1', { title: 'First', blockedBy: ['T-2'] }),
        readyTicket('T-2', { title: 'Second', blockedBy: ['T-1'] }),
        readyTicket('T-3', { title: 'Ouroboros', blockedBy: ['T-3'] }),
      ],
      toml: CAPACITY_2,
    })

    const report = await h.dispatcher.tick()

    expect(report.dependencyBlocked).toBe(3)
    expect(report.dispatched).toBe(0)
    expect(report.dependencyDiagnostics).toEqual([
      'ticket T-1: dependency cycle T-1 → T-2 → T-1',
      'ticket T-2: dependency cycle T-2 → T-1 → T-2',
      'ticket T-3 depends on itself',
    ])
    expect(h.tickets.dependencyQueries).toEqual([])
    expect(await h.store.listBuilds()).toEqual([])
  })

  /** An invalid graph is one ticket's problem: the tick must not throw, and
   * unrelated eligible tickets must still dispatch. */
  test('a dependencyStates failure skips that ticket only — the tick survives', async () => {
    const h = harness({
      tickets: [
        readyTicket('T-1', { title: 'Blocked work', blockedBy: ['T-9'] }),
        readyTicket('T-2', { title: 'Free work' }),
      ],
      toml: CAPACITY_2,
      wrapTickets: (source) =>
        Object.assign(source, {
          dependencyStates: () => Promise.reject(new Error('provider exploded')),
        }),
    })

    const report = await h.dispatcher.tick()

    expect(report.dependencyBlocked).toBe(0)
    expect(report.dependencyCheckFailed).toBe(1)
    expect(report.dependencyDiagnostics).toEqual([
      'ticket T-1: dependency check failed — provider exploded',
    ])
    expect(report.dispatched).toBe(1)
    expect((await h.store.listBuilds()).map((b) => b.slug)).toEqual(['free-work'])
  })

  /** Gate order: the dependency check runs BEFORE the spec gate, so a blocked
   * ticket is held, not bounced — its body is not this tick's business. */
  test('a blocked ticket with a nonconforming body is held, not bounced', async () => {
    const h = harness({
      tickets: [
        readyTicket('T-1', {
          title: 'Blocked work',
          body: 'thin',
          blockedBy: ['T-9'],
        }),
        readyTicket('T-9', { title: 'The blocker', state: 'In Progress' }),
      ],
      toml: CAPACITY_2,
    })

    const report = await h.dispatcher.tick()

    expect(report.dependencyBlocked).toBe(1)
    expect(report.bounced).toBe(0)
    expect(h.tickets.transitions).toEqual([])
  })

  /** The unchanged-behavior criterion, mechanically enforced: a ticket with
   * no dependencies never touches the dependency port at all. */
  test('Linear listing with completed blockers dispatches without another dependency read', async () => {
    const calls: string[] = []
    const listingSource = new LinearTicketSource({
      apiKey: 'test',
      teamKey: 'ENG',
      fetchFn: async (_url, init) => {
        calls.push(JSON.parse(init.body).query)
        return {
          ok: true,
          status: 200,
          json: async () => ({
            data: {
              issues: {
                nodes: [
                  {
                    team: { key: 'ENG' },
                    parent: null,
                    id: 'uuid-1',
                    identifier: 'T-1',
                    title: 'Add rate limiting',
                    description: CONFORMING_BODY,
                    url: 'https://linear.app/issue/T-1',
                    state: { name: 'Ready', type: 'unstarted' },
                    labels: {
                      nodes: [{ name: 'autobuild' }],
                      pageInfo: { hasNextPage: false, endCursor: null },
                    },
                    inverseRelations: {
                      nodes: [
                        {
                          type: 'blocks',
                          issue: { identifier: 'T-9', state: { type: 'completed' } },
                        },
                      ],
                      pageInfo: { hasNextPage: false, endCursor: null },
                    },
                  },
                ],
                pageInfo: { hasNextPage: false, endCursor: null },
              },
            },
          }),
        }
      },
    })
    const h = harness({
      tickets: [readyTicket('T-1')],
      toml: CAPACITY_2,
      wrapTickets: (source) => {
        Object.defineProperty(source, 'name', { value: 'linear' })
        source.listReady = listingSource.listReady.bind(listingSource)
        return source
      },
    })
    expect((await h.dispatcher.tick()).dispatched).toBe(1)
    expect(h.tickets.dependencyQueries).toEqual([])
    expect(calls).toHaveLength(1)
  })

  test.each([true, false, undefined])(
    'listing hint %s skips dependency reads only when true',
    async (hint) => {
      const h = harness({
        tickets: [readyTicket('T-1', { blockedBy: ['T-9'] })],
        toml: CAPACITY_2,
        wrapTickets: (source) => {
          const list = source.listReady.bind(source)
          source.listReady = async (criteria) => {
            const result = await list(criteria)
            return {
              ...result,
              tickets: result.tickets.map((ticket) => ({
                ...ticket,
                ...(hint === undefined ? {} : { blockersResolved: hint }),
              })),
            }
          }
          return source
        },
      })
      const report = await h.dispatcher.tick()
      expect(report.dispatched).toBe(hint === true ? 1 : 0)
      expect(h.tickets.dependencyQueries).toEqual(hint === true ? [] : [['T-9']])
    },
  )

  describe('the rejected role', () => {
    const WITH_REJECTED = `${CAPACITY_2}\nrejectedState = "Canceled"`
    /** A source whose native lifecycle counts Canceled as complete, like Linear. */
    const cancelResolves = (source: FakeTicketSource) => {
      const original = source.dependencyStates.bind(source)
      source.dependencyStates = async (ids) =>
        (await original(ids)).map((state) =>
          state.state === 'Canceled' ? { ...state, resolved: true } : state,
        )
      return source
    }
    const tickets = () => [
      readyTicket('T-1', { title: 'Blocked work', blockedBy: ['T-9'] }),
      readyTicket('T-9', { title: 'The blocker', state: 'Canceled', resolved: true }),
    ]

    test('a rejected blocker never resolves and the diagnostic names it', async () => {
      const h = harness({ tickets: tickets(), toml: WITH_REJECTED, wrapTickets: cancelResolves })
      const report = await h.dispatcher.tick()
      expect(report.dependencyBlocked).toBe(1)
      expect(report.dependencyDiagnostics).toEqual([
        'ticket T-1 blocked by T-9, which was rejected',
      ])
      expect(h.tickets.claims).not.toContain('T-1')

      // Moving it out of the rejected state restores ordinary gating.
      await h.tickets.transition('T-9', 'Triage')
      h.clock.advance(60_000)
      expect((await h.dispatcher.tick()).dependencyDiagnostics).toEqual([
        'ticket T-1 blocked by T-9 (not complete)',
      ])
      await h.tickets.transition('T-9', 'Done')
      h.clock.advance(60_000)
      const released = await h.dispatcher.tick()
      expect(released.dependencyDiagnostics).toEqual([])
      expect(h.tickets.claims).toContain('T-1')
    })

    test('roles and the triage sample cost no extra source request per tick at any log length', async () => {
      const { ticketRoleTickBudget } = await import('../testing/reduced-read-budget')
      const perTick = await ticketRoleTickBudget(async () => {
        let requests = 0
        const source = new FakeTicketSource([], { createState: 'triage', doneState: 'done' })
        const tickets = new Proxy(source, {
          get(target, key) {
            const value = Reflect.get(target, key, target)
            if (typeof value !== 'function') return value
            return (...args: unknown[]) => {
              requests++
              return value.apply(target, args)
            }
          },
        })
        return { tickets, requests: () => requests }
        // The fake source has no bounded counts: the triage sample requests nothing.
      }, 0)
      expect(perTick.every((count) => count > 0)).toBe(true)
    }, 60_000)

    test('with the key unset a natively complete blocker resolves as before', async () => {
      const h = harness({ tickets: tickets(), toml: CAPACITY_2, wrapTickets: cancelResolves })
      const report = await h.dispatcher.tick()
      expect(report.dependencyDiagnostics).toEqual([])
      expect(h.tickets.claims).toContain('T-1')
    })

    test('a configured role bypasses the listing blockersResolved fast path', async () => {
      const h = harness({
        tickets: tickets(),
        toml: WITH_REJECTED,
        wrapTickets: (source) => {
          const list = source.listReady.bind(source)
          source.listReady = async (criteria) => {
            const result = await list(criteria)
            return {
              ...result,
              tickets: result.tickets.map((ticket) => ({ ...ticket, blockersResolved: true })),
            }
          }
          return cancelResolves(source)
        },
      })
      const report = await h.dispatcher.tick()
      expect(report.dependencyDiagnostics).toEqual([
        'ticket T-1 blocked by T-9, which was rejected',
      ])
      expect(h.tickets.claims).not.toContain('T-1')
    })
  })

  test('a dependency-free ticket dispatches with ZERO dependencyStates calls', async () => {
    const h = harness({ tickets: [readyTicket('T-1')], toml: CAPACITY_2 })

    const report = await h.dispatcher.tick()

    expect(report.dispatched).toBe(1)
    expect(h.tickets.dependencyQueries).toEqual([])
  })

  /** A shared blocker is fetched once per tick, not once per dependent. */
  test('the per-tick node cache fetches a shared blocker only once', async () => {
    const h = harness({
      tickets: [
        readyTicket('T-1', { title: 'First', blockedBy: ['T-9'] }),
        readyTicket('T-2', { title: 'Second', blockedBy: ['T-9'] }),
        readyTicket('T-9', { title: 'The blocker', state: 'In Progress' }),
      ],
      toml: CAPACITY_2,
    })

    const report = await h.dispatcher.tick()

    expect(report.dependencyBlocked).toBe(2)
    expect(h.tickets.dependencyQueries).toEqual([['T-9']])
  })

  /**
   * Regression (f_8bc9ee0c): the tick-wide node cache must never be polluted
   * with a fabricated node for the ticket being gated. It used to be seeded
   * `resolved: false` so a cycle could close back onto it; because the cache
   * is shared across the ready loop, a later ticket blocked by that
   * already-gated ticket then skipped the port call and read the fabricated
   * value — held forever, told its complete blocker was incomplete.
   *
   * The reproduction needs the intermediate blocker (T-2) to be *processed in
   * the ready loop before* its dependent (T-3) so its cache node is seeded, and
   * to be genuinely resolved so the FIXED gate lets T-3 through. Since the fake
   * treats only its `doneState` ("Done") as resolved, the shared ready state
   * that keeps all three in one ready list is "Done" — readyState is required
   * now, so it must be set, and setting it to "Done" preserves both the ordering
   * and the resolution the scenario depends on.
   */
  test('a done blocker gated earlier in the tick does not hold its dependent', async () => {
    const h = harness({
      tickets: [
        // Ready-list order is the natural one: blockers first (file-<n> ids
        // list this way), so T-2 is gated — and cached — before T-3 needs it.
        readyTicket('T-1', { title: 'First', state: 'Done' }),
        readyTicket('T-2', { title: 'Second', state: 'Done', blockedBy: ['T-1'] }),
        readyTicket('T-3', { title: 'Third', state: 'Done', blockedBy: ['T-2'] }),
      ],
      toml: ['capacity = 5', '[tickets]', 'source = "file"', 'readyState = "Done"'].join('\n'),
    })

    const report = await h.dispatcher.tick()

    expect(h.tickets.dependencyQueries).toEqual([])
    // T-2 is Done, so T-3 reaches claim using native listing facts.
    // The source then refuses all three because claim never reopens terminal
    // work, so this dependency-cache regression creates no build.
    expect(report.dependencyDiagnostics).toEqual([])
    expect(report.dependencyBlocked).toBe(0)
    expect(h.tickets.claims).toContain('T-3')
    expect(await h.store.listBuilds()).toEqual([])
  })

  test('a transitive chain is closed lazily: A → B → C, only A is dispatchable-checked', async () => {
    const h = harness({
      tickets: [
        readyTicket('T-1', { title: 'First', blockedBy: ['T-2'] }),
        readyTicket('T-2', { title: 'Second', state: 'In Progress', blockedBy: ['T-3'] }),
        readyTicket('T-3', { title: 'Third', state: 'In Progress' }),
      ],
      toml: CAPACITY_2,
    })

    const report = await h.dispatcher.tick()

    // T-1's DIRECT blocker T-2 is incomplete, which alone holds it — the
    // deeper walk exists only so a cycle could be named.
    expect(report.dependencyDiagnostics).toContain('ticket T-1 blocked by T-2 (not complete)')
    expect(h.tickets.dependencyQueries).toEqual([['T-2'], ['T-3']])
  })
})

describe('Dispatcher interrupted-dispatch recovery', () => {
  test('dispatch budget parks, survives restart, and grants a fresh budget on each answer kind', async () => {
    const h = harness({ tickets: [readyTicket('T-recover')] })
    await seedInterrupted(h)
    h.workspaces.setFailure('provision', new Error('offline'))
    for (let i = 0; i < 6; i++)
      await h.dispatcher.tick({ acceptNewWork: false, resumeCurrent: true })
    let events = await h.store.getEvents('interrupted-dispatch')
    expect(events.filter((e) => e.type === 'dispatch.failed')).toHaveLength(3)
    expect(events.filter((e) => e.type === 'escalation.raised')).toHaveLength(1)
    expect(h.launches).toEqual([])
    // A bare answer resolves as a retry.
    await controlBuild({
      store: h.store,
      repo: REPO,
      slug: 'interrupted-dispatch',
      action: { kind: 'answer' },
    })
    events = await h.store.getEvents('interrupted-dispatch')
    expect(events.at(-1)?.payload).toMatchObject({ resolution: 'retry' })
    const restarted = harness({ store: h.store, tickets: [readyTicket('T-recover')] })
    restarted.workspaces.setFailure('provision', new Error('still offline'))
    for (let i = 0; i < 5; i++)
      await restarted.dispatcher.tick({ acceptNewWork: false, resumeCurrent: true })
    events = await h.store.getEvents('interrupted-dispatch')
    expect(events.filter((e) => e.type === 'dispatch.failed')).toHaveLength(6)
    expect(events.filter((e) => e.type === 'escalation.raised')).toHaveLength(2)
    expect(restarted.launches).toEqual([])
    // An answer with text resolves the fresh escalation as guidance.
    await controlBuild({
      store: h.store,
      repo: REPO,
      slug: 'interrupted-dispatch',
      action: { kind: 'answer', text: 'token rotated, try again' },
    })
    events = await h.store.getEvents('interrupted-dispatch')
    expect(events.at(-1)?.payload).toMatchObject({ resolution: 'guidance' })
  })

  test('repairs the failure/raise crash gap before workspace or startup launch', async () => {
    const h = harness({ tickets: [readyTicket('T-recover')] })
    await seedInterrupted(h)
    for (let i = 1; i <= 3; i++)
      await h.store.append('interrupted-dispatch', {
        actor: DISPATCHER,
        type: 'dispatch.failed',
        payload: { stage: 'comment', attempt: i, error: 'offline' },
      })
    await h.dispatcher.tick({ acceptNewWork: false, resumeCurrent: true })
    expect(h.workspaces.provisions).toHaveLength(0)
    expect(h.launches).toEqual([])
    expect(reduceBuild(await h.store.getEvents('interrupted-dispatch')).status).toBe('blocked')
    await controlBuild({
      store: h.store,
      repo: REPO,
      slug: 'interrupted-dispatch',
      action: { kind: 'abort' },
    })
    await h.dispatcher.tick({ acceptNewWork: false, resumeCurrent: true })
    // The dispatcher acknowledges the blocked build's abort itself.
    expect(h.launches).toEqual([])
    expect(h.workspaces.provisions).toHaveLength(0)
    expect(
      (await h.store.getEvents('interrupted-dispatch')).find((e) => e.type === 'build.aborted')
        ?.actor,
    ).toEqual(DISPATCHER)
  })

  test('background comment failures use dispatch budget without infrastructure double counting', async () => {
    const local = new FakeWorkspaceProvider({ root: '/ws', mode: 'logical' })
    const provider: WorkspaceProvider = {
      name: local.name,
      preservation: async () => ({ outcome: 'preserved', heads: [] }),
      recovery: {
        fence: async () => ({ outcome: 'confirmed' }),
        reap: async () => ({ outcome: 'absent', snapshots: { outcome: 'confirmed', deleted: 0 } }),
      },
      provision: (input) => local.provision(input),
      release: (handle) => local.release(handle),
    }
    let comments = 0
    const h = harness({
      tickets: [readyTicket('T-recover')],
      workspaceProvider: provider,
      wrapTickets: (source) => {
        source.comment = async () => {
          comments++
          throw new Error('comment denied')
        }
        return source
      },
    })
    await seedInterrupted(h)
    await h.dispatcher.tick({ acceptNewWork: false })
    await h.dispatcher.drainProvisioning()
    for (let i = 0; i < 5; i++)
      await h.dispatcher.tick({ acceptNewWork: false, resumeCurrent: true })
    const events = await h.store.getEvents('interrupted-dispatch')
    expect(comments).toBe(3)
    expect(events.filter((e) => e.type === 'dispatch.failed')).toHaveLength(3)
    expect(events.filter((e) => e.type === 'infrastructure.failed')).toHaveLength(0)
    expect(events.filter((e) => e.type === 'escalation.raised')).toHaveLength(1)
    expect(h.launches).toEqual([])
  })

  test('a detached dispatch exhaustion write failure is contained and repaired without workspace attribution', async () => {
    const memory = new MemoryBuildStore()
    let failRaise = true
    const store = new Proxy(memory, {
      get(target, key) {
        if (key === 'appendIfCurrent')
          return async (...args: Parameters<BuildStore['appendIfCurrent']>) => {
            if (args[2].type === 'escalation.raised' && failRaise) {
              failRaise = false
              throw new Error('store unavailable')
            }
            return target.appendIfCurrent(...args)
          }
        const value = Reflect.get(target, key)
        return typeof value === 'function' ? value.bind(target) : value
      },
    })
    const local = new FakeWorkspaceProvider({ root: '/ws', mode: 'logical' })
    const provider: WorkspaceProvider = {
      name: local.name,
      preservation: async () => ({ outcome: 'preserved', heads: [] }),
      recovery: {
        fence: async () => ({ outcome: 'confirmed' }),
        reap: async () => ({
          outcome: 'confirmed',
          snapshots: { outcome: 'confirmed', deleted: 0 },
        }),
      },
      provision: (input) => local.provision(input),
      release: (handle) => local.release(handle),
    }
    let comments = 0
    const h = harness({
      store,
      tickets: [readyTicket('T-recover')],
      workspaceProvider: provider,
      toml: '[policy]\nmaxDispatchAttempts = 1',
      wrapTickets: (source) => {
        source.comment = async () => {
          comments++
          throw new Error('comment denied')
        }
        return source
      },
    })
    await seedInterrupted(h)
    await h.dispatcher.tick({ acceptNewWork: false })
    for (let i = 0; i < 100 && h.dispatcher.provisioningInFlight(); i++) {
      await new Promise<void>((resolve) => setImmediate(resolve))
    }
    await new Promise((resolve) => setTimeout(resolve, 0))
    expect(h.dispatcher.provisioningInFlight()).toBe(false)
    let events = await store.getEvents('interrupted-dispatch')
    expect(events.filter((e) => e.type === 'dispatch.failed')).toHaveLength(1)
    expect(events.filter((e) => e.type === 'infrastructure.failed')).toHaveLength(0)
    expect(events.filter((e) => e.type === 'escalation.raised')).toHaveLength(0)
    await h.dispatcher.tick({ acceptNewWork: false })
    events = await store.getEvents('interrupted-dispatch')
    expect(comments).toBe(1)
    expect(events.filter((e) => e.type === 'dispatch.failed')).toHaveLength(1)
    expect(
      events.filter((e) => e.type === 'escalation.raised').map((e) => e.payload.policyCause),
    ).toEqual(['dispatch-failure-limit'])
    expect(h.launches).toEqual([])
  })

  test('a failed escalation write is repaired after restart without another dispatch attempt', async () => {
    const memory = new MemoryBuildStore()
    let failRaise = true
    const store = new Proxy(memory, {
      get(target, key) {
        if (key === 'appendIfCurrent')
          return async (...args: Parameters<BuildStore['appendIfCurrent']>) => {
            if (args[2].type === 'escalation.raised' && failRaise) {
              failRaise = false
              throw new Error('raise unavailable')
            }
            return target.appendIfCurrent(...args)
          }
        const value = Reflect.get(target, key)
        return typeof value === 'function' ? value.bind(target) : value
      },
    })
    const h = harness({
      store,
      tickets: [readyTicket('T-recover')],
      toml: '[policy]\nmaxDispatchAttempts = 1',
    })
    await seedInterrupted(h)
    h.workspaces.setFailure('provision', new Error('offline'))
    await expect(h.dispatcher.tick({ acceptNewWork: false })).rejects.toThrow('raise unavailable')
    const restarted = harness({
      store,
      tickets: [readyTicket('T-recover')],
      toml: '[policy]\nmaxDispatchAttempts = 1',
    })
    await restarted.dispatcher.tick({ acceptNewWork: false, resumeCurrent: true })
    expect(restarted.workspaces.provisions).toHaveLength(0)
    expect(restarted.launches).toEqual([])
    const events = await store.getEvents('interrupted-dispatch')
    expect(events.filter((e) => e.type === 'dispatch.failed')).toHaveLength(1)
    expect(events.filter((e) => e.type === 'escalation.raised')).toHaveLength(1)
  })

  test('records increasing provisioning failures, then resumes workspace/spec/launch on an ordinary tick', async () => {
    const h = harness({ tickets: [readyTicket('T-recover')] })
    await seedInterrupted(h)
    h.workspaces.setFailure('provision', new Error('workspace backend offline'))

    expect(await h.dispatcher.tick({ acceptNewWork: false })).toEqual({
      ...emptyTickReport(),
      dispatchFailed: 1,
    })
    expect(await h.dispatcher.tick({ acceptNewWork: false })).toEqual({
      ...emptyTickReport(),
      dispatchFailed: 1,
    })
    let events = await h.store.getEvents('interrupted-dispatch')
    expect(
      events.filter((event) => event.type === 'dispatch.failed').map((event) => event.payload),
    ).toEqual([
      { stage: 'workspace', attempt: 1, error: 'workspace backend offline' },
      { stage: 'workspace', attempt: 2, error: 'workspace backend offline' },
    ])

    h.workspaces.setFailure('provision', null)
    expect(await h.dispatcher.tick({ acceptNewWork: false })).toEqual({
      ...emptyTickReport(),
      recovered: 1,
    })
    events = await h.store.getEvents('interrupted-dispatch')
    expect(events.filter((event) => event.type === 'build.created')).toHaveLength(1)
    expect(events.filter((event) => event.type === 'workspace.provisioned')).toHaveLength(1)
    expect(events.filter((event) => event.type === 'spec.imported')).toHaveLength(1)
    expect(h.workspaces.provisions).toHaveLength(1)
    expect(h.launches).toEqual(['interrupted-dispatch'])
  })

  test('budgets repeated remote provisioning-step failures and escalates setup', async () => {
    const diagnostic =
      'system provisioning step "browser packages" failed\n' +
      'command: install browser packages\n' +
      'exit status: 23\n' +
      'stderr: chromium package unavailable\n' +
      'remediation: fix [workspace.config].provisioning and rerun ab init --validate'
    let provisions = 0
    const workspaceProvider: WorkspaceProvider = {
      name: 'remote-test',
      preservation: async () => ({ outcome: 'preserved', heads: [] }),
      recovery: {
        fence: async () => ({ outcome: 'confirmed' }),
        reap: async () => ({ outcome: 'absent', snapshots: { outcome: 'confirmed', deleted: 0 } }),
      },
      provision: async () => {
        provisions += 1
        throw new Error(diagnostic)
      },
      release: async () => {},
    }
    const h = harness({
      tickets: [readyTicket('T-recover')],
      toml: '[policy]\nmaxInfrastructureAttempts = 2\nmaxDispatchAttempts = 1\n',
      workspaceProvider,
    })
    await seedInterrupted(h, 'provisioning-budget')

    for (const attempt of [1, 2]) {
      // The tick records the durable marker and returns without awaiting the
      // background continuation; the failure lands durably inside it.
      expect(await h.dispatcher.tick({ acceptNewWork: false })).toEqual({
        ...emptyTickReport(),
        provisioning: 1,
      })
      await h.dispatcher.drainProvisioning()
      const failures = (await h.store.getEvents('provisioning-budget')).filter(
        (event) => event.type === 'infrastructure.failed',
      )
      expect(failures.at(-1)?.payload).toEqual({
        provider: 'remote-test',
        workspaceRef: 'provisioning-budget',
        instance: 'dispatcher-recovery',
        operation: 'provision',
        cause: 'unknown-outcome',
        attempt,
        retryable: true,
        cleanupPending: true,
        error: diagnostic,
      })
    }

    expect(await h.dispatcher.tick({ acceptNewWork: false })).toEqual(emptyTickReport())
    const events = await h.store.getEvents('provisioning-budget')
    expect(events.filter((event) => event.type === 'infrastructure.failed')).toHaveLength(2)
    const escalations = events.filter(
      (event) =>
        event.type === 'escalation.raised' &&
        event.payload.policyCause === 'infrastructure-failure-limit',
    )
    expect(escalations).toHaveLength(1)
    expect(
      events.filter(
        (event) =>
          event.type === 'escalation.raised' &&
          event.payload.policyCause === 'dispatch-failure-limit',
      ),
    ).toHaveLength(0)
    const escalation = escalations[0]
    expect(escalation?.payload).toMatchObject({
      phase: 'setup',
      source: 'policy',
      policyCause: 'infrastructure-failure-limit',
      refs: ['provisioning-budget'],
    })
    if (escalation?.type !== 'escalation.raised') throw new Error('setup escalation missing')
    expect(escalation.payload.question).toContain(diagnostic)
    expect(events.some((event) => event.type === 'workspace.provisioned')).toBe(false)
    expect(h.launches).toEqual([])
    expect(provisions).toBe(2)
  })

  test('reconstructs an empty dispatch stream with a conditional build.created append', async () => {
    const h = harness({ tickets: [readyTicket('T-recover')] })
    const ticket = (await h.tickets.get('T-recover'))!
    await h.tickets.claim(ticket.ref.id)
    await h.store.createBuild({
      slug: 'empty-dispatch',
      repo: REPO,
      ticket: ticket.ref,
      branch: 'ab/empty-dispatch',
    })

    expect(await h.dispatcher.tick({ acceptNewWork: false })).toEqual({
      ...emptyTickReport(),
      recovered: 1,
    })
    const events = await h.store.getEvents('empty-dispatch')
    expect(events.map((event) => event.type)).toEqual([
      'build.created',
      'workspace.provisioned',
      'spec.imported',
      'dispatch.comment-posted',
      'target.moved',
    ])
  })

  test('recovery never resurrects a retired claim-time default', async () => {
    const h = harness({ tickets: [readyTicket('T-recover')] })
    await seedInterrupted(h, 'auto-merge-interrupted', 'claiming-operator')

    expect(
      await h.dispatcher.tick({
        acceptNewWork: false,
        defaultAutoMerge: false,
        autoMergeUser: 'different-current-operator',
      }),
    ).toEqual({ ...emptyTickReport(), recovered: 1 })

    const events = await h.store.getEvents('auto-merge-interrupted')
    const request = events.find((event) => event.type === 'build.auto-merge-requested')
    expect(request).toBeUndefined()
    expect(reduceBuild(events).autoMerge.requested).toBe(false)
  })

  test('a failed launch retries without duplicating the dispatched ticket comment', async () => {
    const h = harness({
      tickets: [readyTicket('T-recover')],
      onLaunch: () => {
        throw new Error('runner scheduler offline')
      },
    })
    await seedInterrupted(h, 'launch-retry')

    expect(await h.dispatcher.tick({ acceptNewWork: false })).toEqual({
      ...emptyTickReport(),
      dispatchFailed: 1,
    })
    const retry = harness({
      store: h.store,
      clock: h.clock,
      forge: h.forge,
      workspaceProvider: h.workspaces,
      wrapTickets: () => h.tickets,
      onLaunch: () => {
        throw new Error('runner scheduler offline')
      },
    })
    expect(await retry.dispatcher.tick({ acceptNewWork: false })).toEqual({
      ...emptyTickReport(),
      dispatchFailed: 1,
    })

    const events = await h.store.getEvents('launch-retry')
    expect(events.filter((event) => event.type === 'dispatch.comment-posted')).toHaveLength(1)
    expect(
      events
        .filter((event) => event.type === 'dispatch.failed')
        .map((event) => event.payload.stage),
    ).toEqual(['launch', 'launch'])
    expect(
      h.tickets.comments.filter(({ body }) => body === 'build launch-retry dispatched'),
    ).toHaveLength(1)
  })

  test('a discard requested during setup parks before runner launch', async () => {
    const h = harness({ tickets: [readyTicket('T-recover')] })
    await seedInterrupted(h, 'discard-before-launch')
    const comment = h.tickets.comment.bind(h.tickets)
    let requested = false
    h.tickets.comment = async (id, body) => {
      await comment(id, body)
      if (!requested && body === 'build discard-before-launch dispatched') {
        requested = true
        await h.store.append('discard-before-launch', {
          actor: humanActor('operator'),
          type: 'build.discard-requested',
          payload: {},
        })
      }
    }

    expect(await h.dispatcher.tick({ acceptNewWork: false })).toEqual(emptyTickReport())
    expect(h.launches).toEqual([])
    expect(reduceBuild(await h.store.getEvents('discard-before-launch')).status).toBe('queued')

    expect(await h.dispatcher.tick({ acceptNewWork: false })).toEqual({
      ...emptyTickReport(),
      discarded: 1,
    })
  })

  test('a discard racing after the pre-launch check is inert once the runner attaches', async () => {
    let launchedOnce = false
    const h = harness({
      tickets: [readyTicket('T-recover')],
      onLaunch: async (slug, store) => {
        if (launchedOnce) return
        launchedOnce = true
        await store.append(slug, {
          actor: humanActor('operator'),
          type: 'build.discard-requested',
          payload: {},
        })
        await store.append(slug, {
          actor: KERNEL,
          type: 'runner.attached',
          payload: { instance: 'live-runner', host: 'local' },
        })
        await store.claimLease(slug, 'live-runner', 60_000)
      },
    })
    await seedInterrupted(h, 'late-discard-race')

    expect(await h.dispatcher.tick({ acceptNewWork: false })).toEqual({
      ...emptyTickReport(),
      recovered: 1,
    })
    expect(await h.dispatcher.tick({ acceptNewWork: false })).toEqual(emptyTickReport())

    const state = reduceBuild(await h.store.getEvents('late-discard-race'))
    expect(state.status).toBe('running')
    expect(state.discardRequest).toBeDefined()
    expect(h.workspaces.releases).toEqual([])
    expect(h.tickets.transitions).not.toContainEqual({ id: 'T-recover', state: 'Ready' })
  })

  test('discard works without a runner, lease, or workspace and returns the ticket to a custom Ready state', async () => {
    const h = harness({
      tickets: [readyTicket('T-recover', { state: 'Selected' })],
      toml: '[tickets]\nsource = "file"\nreadyState = "Selected"',
    })
    await seedInterrupted(h, 'discard-me')
    await h.store.append('discard-me', {
      actor: humanActor('operator'),
      type: 'build.discard-requested',
      payload: {},
    })

    expect(await h.dispatcher.tick({ acceptNewWork: false })).toEqual({
      ...emptyTickReport(),
      discarded: 1,
    })
    const state = reduceBuild(await h.store.getEvents('discard-me'))
    expect(state).toMatchObject({ status: 'done', outcome: 'discarded' })
    expect(h.tickets.transitions).toContainEqual({ id: 'T-recover', state: 'Selected' })
    expect(h.tickets.comments.at(-1)?.body).toContain('returned to Selected')

    expect(await h.dispatcher.tick()).toEqual({ ...emptyTickReport(), dispatched: 1 })
    const builds = await h.store.listBuilds()
    expect(builds.filter((record) => record.ticket?.id === 'T-recover')).toHaveLength(2)
  })

  test('discard waits for a live execution lease before releasing a partial workspace', async () => {
    const h = harness({ tickets: [readyTicket('T-recover')] })
    await seedInterrupted(h, 'partial-discard')
    const handle = await h.workspaces.provision({
      repo: REPO,
      baseBranch: 'main',
      branch: 'ab/partial-discard',
    })
    await h.store.append('partial-discard', {
      actor: DISPATCHER,
      type: 'workspace.provisioned',
      payload: { ...handle },
    })
    await h.store.append('partial-discard', {
      actor: humanActor('operator'),
      type: 'build.discard-requested',
      payload: {},
    })
    await h.store.claimLease('partial-discard', 'launching-execution', 60_000)

    expect(await h.dispatcher.tick({ acceptNewWork: false })).toEqual(emptyTickReport())
    expect(h.workspaces.releases).toEqual([])
    await h.store.releaseLease('partial-discard', 'launching-execution')
    expect(await h.dispatcher.tick({ acceptNewWork: false })).toEqual({
      ...emptyTickReport(),
      discarded: 1,
    })
    expect(h.workspaces.releases).toHaveLength(1)
    expect(
      (await h.store.getEvents('partial-discard')).map((event) => event.type).slice(-3),
    ).toEqual(['workspace.released', 'build.ticket-returned', 'build.completed'])
  })
})

describe('Dispatcher janitor', () => {
  test('merged PR: pr.merged once, Done transition, completed{merged}, then release without preservation; second tick no-ops', async () => {
    const h = harness({ tickets: [readyTicket('T-1', { labels: [] })] })
    const slug = await seedBuild(h, {
      ticketId: 'T-1',
      pr: PR,
      workspaceRef: 'fake:workspace-1',
      workspacePath: '/local/workspace-1',
    })
    h.forge.setPrState(1, { state: 'merged', sha: 'squash-1' })

    const report = await h.dispatcher.tick()
    expect(report).toEqual({ ...emptyTickReport(), merged: 1 })

    const events = await h.store.getEvents(slug)
    // Completion comes first, and a merged workspace is never fenced or
    // preserved: the merged commit is on the target (#1443).
    expect(events.map((e) => e.type).slice(-3)).toEqual([
      'pr.merged',
      'build.completed',
      'workspace.released',
    ])
    const prMerged = events.find((e) => e.type === 'pr.merged')
    expect(prMerged?.payload).toEqual({ sha: 'squash-1', buildTrailerPresent: false })
    expect(events.at(-2)?.payload).toEqual({ outcome: 'merged' })
    expect(h.forge.getPrStateCalls).toEqual([{ workspacePath: '/local/workspace-1', number: 1 }])
    expect(h.workspaces.releases).toEqual([
      {
        provider: 'fake',
        ref: 'fake:workspace-1',
        path: '/local/workspace-1',
        branch: `ab/${slug}`,
      },
    ])
    expect(h.tickets.transitions).toEqual([{ id: 'T-1', state: 'Done' }])
    expect(h.tickets.comments).toEqual([{ id: 'T-1', body: expect.stringContaining(PR.url) }])

    // Second tick: the build is done — the whole pass is a no-op.
    expect(await h.dispatcher.tick()).toEqual(emptyTickReport())
    expect(await h.store.getEvents(slug)).toHaveLength(events.length)
    expect(h.workspaces.releases).toHaveLength(1)
    expect(h.tickets.transitions).toHaveLength(1)
  })

  test('hosted merged transition follows the current project doneState while direct sources retain Done', async () => {
    for (const source of ['hosted', 'linear']) {
      let config = parseConfig(
        withReadyState(`[tickets]\nsource = "${source}"\nteamKey = "ENG"\ndoneState = "Initial"\n`),
      )
      const h = harness({
        tickets: [readyTicket('T-1', { labels: [] })],
        toml: `[tickets]\nsource = "${source}"\nteamKey = "ENG"\ndoneState = "Initial"\n`,
        getConfig: () => config,
      })
      await seedBuild(h, {
        ticketId: 'T-1',
        pr: PR,
        workspaceRef: 'fake:workspace-1',
        workspacePath: '/local/workspace-1',
      })
      config = { ...config, tickets: { ...config.tickets, doneState: 'Shipped' } }
      h.forge.setPrState(1, { state: 'merged', sha: 'squash-1' })
      await h.dispatcher.tick()
      expect(h.tickets.transitions).toEqual([
        { id: 'T-1', state: source === 'hosted' ? 'Shipped' : 'Done' },
      ])
    }
  })

  test('per-build poll failures do not stop sibling janitor work, lease sweep, dispatch, or retry', async () => {
    const h = harness({
      tickets: [readyTicket('T-ready')],
      toml: 'capacity = 10\n',
    })
    const failedA = await seedBuild(h, {
      slug: 'poll-failed-a',
      pr: { ...PR, number: 91 },
    })
    const failedB = await seedBuild(h, {
      slug: 'poll-failed-b',
      pr: { ...PR, number: 92 },
    })
    const merged = await seedBuild(h, {
      slug: 'merged-sibling',
      pr: { ...PR, number: 93 },
    })
    const stale = await seedBuild(h, { slug: 'stale-runner' })
    h.forge.setPrState(91, { state: 'merged', sha: 'squash-a' })
    h.forge.setPrState(92, { state: 'merged', sha: 'squash-b' })
    h.forge.setPrState(93, { state: 'merged', sha: 'squash-sibling' })

    const failedPolls = new Set([91, 92])
    const pollCounts = new Map<number, number>()
    const getPrState = h.forge.getPrState.bind(h.forge)
    h.forge.getPrState = async (workspacePath, number) => {
      pollCounts.set(number, (pollCounts.get(number) ?? 0) + 1)
      if (failedPolls.has(number)) throw new Error(`forge poll unavailable for PR #${number}`)
      return getPrState(workspacePath, number)
    }
    const failedABefore = await h.store.getEvents(failedA)
    const failedBBefore = await h.store.getEvents(failedB)
    await h.store.claimLease(failedA, 'poll-a-live', 60_000)
    await h.store.claimLease(failedB, 'poll-b-live', 60_000)

    expect(await h.dispatcher.tick()).toEqual({
      ...emptyTickReport(),
      merged: 1,
      swept: 1,
      dispatched: 1,
      janitorFailed: 2,
      janitorDiagnostics: [
        'build poll-failed-a: janitor failed — forge poll unavailable for PR #91',
        'build poll-failed-b: janitor failed — forge poll unavailable for PR #92',
      ],
    })
    expect(reduceBuild(await h.store.getEvents(merged)).status).toBe('done')
    expect(h.launches).toEqual([stale, 'add-rate-limiting'])
    expect((await h.store.listBuilds()).some((record) => record.ticket?.id === 'T-ready')).toBe(
      true,
    )
    expect(
      (await h.store.getEvents(failedA))
        .filter((e): boolean => e.type !== 'target.distance')
        .slice(0, -1),
    ).toEqual(failedABefore)
    expect(
      (await h.store.getEvents(failedB))
        .filter((e): boolean => e.type !== 'target.distance')
        .slice(0, -1),
    ).toEqual(failedBBefore)
    expect(reduceBuild(await h.store.getEvents(failedA)).status).not.toBe('done')

    // Materialize the fake launch boundary and keep both launched runners out
    // of later recovery/sweeps, so the next report isolates janitor retries.
    await h.store.append('add-rate-limiting', {
      actor: KERNEL,
      type: 'runner.attached',
      payload: { instance: 'new-runner', host: 'local' },
    })
    await h.store.claimLease(stale, 'stale-live', 300_000)
    await h.store.claimLease('add-rate-limiting', 'new-live', 300_000)
    h.clock.advance(30_000)
    expect(await h.dispatcher.tick()).toEqual({
      ...emptyTickReport(),
      janitorFailed: 2,
      janitorDiagnostics: [
        'build poll-failed-a: janitor failed — forge poll unavailable for PR #91',
        'build poll-failed-b: janitor failed — forge poll unavailable for PR #92',
      ],
    })
    expect(pollCounts.get(91)).toBe(2)
    expect(pollCounts.get(92)).toBe(2)

    h.clock.advance(60_000)
    failedPolls.clear()
    await h.store.releaseLease(failedA, 'poll-a-live')
    await h.store.releaseLease(failedB, 'poll-b-live')
    expect(await h.dispatcher.tick()).toEqual({ ...emptyTickReport(), merged: 2 })
    expect(reduceBuild(await h.store.getEvents(failedA)).status).toBe('done')
    expect(reduceBuild(await h.store.getEvents(failedB)).status).toBe('done')
  })

  test('ticket comment failure is attributed and leaves partial merged facts retryable', async () => {
    const h = harness({
      tickets: [readyTicket('T-bad', { labels: [] }), readyTicket('T-good', { labels: [] })],
    })
    const failed = await seedBuild(h, {
      slug: 'ticket-outage',
      ticketId: 'T-bad',
      pr: { ...PR, number: 11 },
    })
    const sibling = await seedBuild(h, {
      slug: 'ticket-healthy',
      ticketId: 'T-good',
      pr: { ...PR, number: 12 },
    })
    h.forge.setPrState(11, { state: 'merged', sha: 'squash-bad' })
    h.forge.setPrState(12, { state: 'merged', sha: 'squash-good' })
    const comment = h.tickets.comment.bind(h.tickets)
    let outage = true
    h.tickets.comment = async (id, body) => {
      if (id === 'T-bad' && outage) {
        outage = false
        throw new Error('ticket comment unavailable')
      }
      return comment(id, body)
    }

    expect(await h.dispatcher.tick()).toEqual({
      ...emptyTickReport(),
      merged: 1,
      // The merged, not yet completed build is never relaunched (#1443).
      janitorFailed: 1,
      janitorDiagnostics: ['build ticket-outage: janitor failed — ticket comment unavailable'],
    })
    expect(reduceBuild(await h.store.getEvents(sibling)).status).toBe('done')
    const partial = await h.store.getEvents(failed)
    expect(partial.map((event) => event.type)).toContain('pr.merged')
    // The workspace is released only after completion (#1443).
    expect(partial.map((event) => event.type)).not.toContain('workspace.released')
    expect(partial.map((event) => event.type)).not.toContain('build.completed')
    expect(
      partial.slice(partial.findIndex((event) => event.type === 'pr.merged')).map((e) => e.type),
    ).not.toContain('slot.admitted')
    expect(h.tickets.transitions.filter((entry) => entry.id === 'T-bad')).toEqual([
      { id: 'T-bad', state: 'Done' },
    ])

    h.clock.advance(30_000)
    expect(await h.dispatcher.tick()).toEqual({ ...emptyTickReport(), merged: 1 })
    expect(reduceBuild(await h.store.getEvents(failed)).status).toBe('done')
    expect(h.tickets.transitions.filter((entry) => entry.id === 'T-bad')).toHaveLength(2)
    expect(
      h.workspaces.releases.filter((release) => release.branch === `ab/${failed}`),
    ).toHaveLength(1)
  })

  test('closed PR: closed-unmerged outcome, back to Triage', async () => {
    const h = harness({ tickets: [readyTicket('T-1', { labels: [] })] })
    const slug = await seedBuild(h, { ticketId: 'T-1', pr: PR })
    h.forge.setPrState(1, { state: 'closed' })

    const report = await h.dispatcher.tick()
    expect(report).toEqual({ ...emptyTickReport(), closed: 1 })

    const events = await h.store.getEvents(slug)
    expect(events.map((e) => e.type).slice(-6)).toEqual([
      'pr.closed',
      'workspace.fenced',
      'workspace.commits-preserved',
      'workspace.released',
      'build.ticket-returned',
      'build.completed',
    ])
    expect(events.at(-1)?.payload).toEqual({ outcome: 'closed-unmerged' })
    expect(h.workspaces.releases).toHaveLength(1)
    // Closed-unmerged goes back to a human, not to Done (§15.7).
    expect(h.tickets.transitions).toEqual([{ id: 'T-1', state: 'Triage' }])
    expect(h.launches).toEqual([])
  })

  test('open PR: maintains explicit historical consent with correlated native receipts', async () => {
    const h = harness()
    const slug = await seedAwaitingPr(h)
    const command = await h.store.append(slug, {
      actor: humanActor('operator'),
      type: 'build.auto-merge-requested',
      payload: {},
    })
    h.forge.setPrState(1, { state: 'open', mergeable: true })
    await h.store.claimLease(slug, 'runner-live', 60_000)

    expect(await h.dispatcher.tick()).toEqual(emptyTickReport())
    expect(h.forge.autoMergeCalls.at(-1)).toMatchObject({ number: 1, enabled: true, changed: true })
    const applied = (await h.store.getEvents(slug)).at(-1)
    expect(applied?.type).toBe('landing.native-applied')
    expect(applied?.actor).toEqual(DISPATCHER)
    expect(applied?.payload).toMatchObject({ commandSeq: command.seq })

    // An applied candidate only gets the identity readback while its message
    // still matches (SPEC §15.7): no mutation and no second receipt.
    expect(await h.dispatcher.tick()).toEqual(emptyTickReport())
    expect(h.forge.autoMergeCalls).toHaveLength(2)
    expect(h.forge.autoMergeCalls.at(-1)).toMatchObject({
      number: 1,
      enabled: true,
      changed: false,
    })
    expect(h.forge.identityReads).toEqual([1])
    expect(
      (await h.store.getEvents(slug)).filter(
        (e) => e.type === 'landing.native-applied' && e.payload.enabled,
      ),
    ).toHaveLength(1)
  })

  test('finalize and janitor racing at conditional append record one deferral observation', async () => {
    const h = harness()
    const slug = await seedAwaitingPr(h)
    const command = await h.store.append(slug, {
      actor: humanActor('operator'),
      type: 'build.auto-merge-requested',
      payload: {},
    })
    h.forge.setPrState(1, { state: 'open', mergeable: true })
    h.forge.setGateProbeError(1, 'ruleset probe forbidden')
    await h.store.claimLease(slug, 'runner-live', 60_000)

    // Hold both processors at the compare-and-append seam so they make the
    // same absent-marker decision before either can win.
    const appendIfCurrent = h.store.appendIfCurrent.bind(h.store)
    let arrivals = 0
    let release!: () => void
    const gate = new Promise<void>((resolve) => {
      release = resolve
    })
    h.store.appendIfCurrent = async (build, expectedSeq, event) => {
      if (event.type !== 'observation.recorded') return appendIfCurrent(build, expectedSeq, event)
      arrivals += 1
      if (arrivals === 2) release()
      await gate
      return appendIfCurrent(build, expectedSeq, event)
    }

    const realSet = h.forge.setAutoMerge.bind(h.forge)
    let finalizeWrite: Promise<unknown> | undefined
    h.forge.setAutoMerge = async (...args) => {
      const result = await realSet(...args)
      if (!args[2]) return result
      if (result.kind !== 'deferred' || result.reason === undefined) {
        throw new Error('expected a reason-bearing deferral')
      }
      finalizeWrite = recordAutoMergeDeferralObservation(
        h.store,
        slug,
        result.reason,
        1,
        command.seq,
        'obs_finalize',
      )
      return result
    }

    await h.dispatcher.tick()
    await finalizeWrite

    const observations = (await h.store.getEvents(slug)).filter(
      (event) =>
        event.type === 'observation.recorded' &&
        event.payload.refs?.includes(`auto-merge-gate:pr:1:command:${command.seq}`),
    )
    expect(observations).toHaveLength(1)
    const observation = observations[0]
    if (observation?.type !== 'observation.recorded') {
      throw new Error('expected the correlated observation')
    }
    expect(observation.payload.id).toBe('obs_finalize')
  })

  test('a cancellation supersedes enable, including a stale enable acknowledgement', async () => {
    const h = harness()
    const slug = await seedBuild(h, { pr: PR })
    const enable = await h.store.append(slug, {
      actor: humanActor('operator'),
      type: 'build.auto-merge-requested',
      payload: {},
    })
    h.forge.setPrState(1, { state: 'open', mergeable: true })
    h.forge.setAutoMergeState(1, true)
    await h.store.append(slug, {
      actor: humanActor('operator'),
      type: 'build.auto-merge-cancelled',
      payload: {},
    })
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'pr.auto-merge-enabled',
      payload: { commandSeq: enable.seq },
    })
    await h.store.claimLease(slug, 'runner-live', 60_000)

    await h.dispatcher.tick()

    expect(h.forge.autoMergeCalls.at(-1)).toMatchObject({ enabled: false, changed: true })
    const writes = await h.store.getEvents(slug)
    const applied = writes.findLast((event) => event.type === 'landing.native-applied')
    expect(writes.at(-1)?.type).toBe('landing.command-acknowledged')
    expect(applied?.type).toBe('landing.native-applied')
    expect(applied?.payload).toEqual({ enabled: false })
  })

  test('call-before-event and failure windows retry through the idempotent setter', async () => {
    const h = harness()
    const slug = await seedAwaitingPr(h)
    const command = await h.store.append(slug, {
      actor: humanActor('operator'),
      type: 'build.auto-merge-requested',
      payload: {},
    })
    h.forge.setPrState(1, { state: 'open', mergeable: true })
    // Simulate a previous process succeeding remotely and dying before append.
    h.forge.setAutoMergeState(1, true)
    await h.store.claimLease(slug, 'runner-live', 60_000)

    const realSet = h.forge.setAutoMerge.bind(h.forge)
    let outage = true
    h.forge.setAutoMerge = async (...args) => {
      if (outage) {
        outage = false
        throw new Error('forge temporarily unavailable')
      }
      return realSet(...args)
    }

    expect(await h.dispatcher.tick()).toEqual({
      ...emptyTickReport(),
      janitorFailed: 1,
      janitorDiagnostics: [`build ${slug}: janitor failed — forge temporarily unavailable`],
    })
    expect(
      (await h.store.getEvents(slug)).some(
        (e) => e.type === 'landing.native-applied' && e.payload.enabled,
      ),
    ).toBe(false)

    h.clock.advance(30_000)
    await h.dispatcher.tick()
    // Native readback repairs the receipt without another provider write.
    expect(h.forge.isAutoMergeEnabled(1)).toBe(true)
    const applied = (await h.store.getEvents(slug)).findLast(
      (e) => e.type === 'landing.native-applied',
    )
    expect(applied?.type).toBe('landing.native-applied')
    expect(applied?.payload).toMatchObject({ commandSeq: command.seq })
  })

  test('a local checkout collision is nonfatal, observed once, and retries to a guarded squash', async () => {
    const h = harness()
    const slug = await seedAwaitingPr(h)
    const command = await h.store.append(slug, {
      actor: humanActor('operator'),
      type: 'build.auto-merge-requested',
      payload: {},
    })
    h.forge.setPrState(1, { state: 'open', mergeable: true })
    h.forge.setPrHeadSha(1, PR.headSha)
    h.forge.setAutoMergeDeferral(1, {
      code: 'local-base-checkout-dirty',
      detail: "error: Entry 'autobuild.toml' not uptodate. Cannot merge.",
    })
    await h.store.claimLease(slug, 'runner-live', 60_000)

    expect(await h.dispatcher.tick()).toEqual(emptyTickReport())
    expect(await h.dispatcher.tick()).toEqual(emptyTickReport())
    const blockedEvents = await h.store.getEvents(slug)
    const observations = blockedEvents.filter((event) => event.type === 'observation.recorded')
    expect(observations).toHaveLength(1)
    expect(observations[0]?.payload.summary).toContain('uncommitted work in the base checkout')
    expect(observations[0]?.payload.summary).toContain('autobuild.toml')
    expect(observations[0]?.payload.refs).toEqual([`auto-merge-gate:pr:1:command:${command.seq}`])
    expect(pendingAutoMerge(reduceBuild(blockedEvents))).toEqual({
      enabled: true,
      commandSeq: command.seq,
    })
    expect(h.forge.squashMergeCalls).toEqual([])

    h.forge.setGatePresence(1, 'absent')
    expect(await h.dispatcher.tick()).toEqual(emptyTickReport())
    expect(h.forge.squashMergeCalls).toHaveLength(1)
    await h.store.releaseLease(slug, 'runner-live')
    expect(await h.dispatcher.tick()).toEqual({ ...emptyTickReport(), merged: 1 })
  })

  test('a moved base with requested consent resolves itself and never records an auto-merge observation', async () => {
    // The AC scenario: finalize opens a PR whose base has moved, the gate
    // defers with merge-conflicts, the pipeline reconciles and re-verifies,
    // and native auto-merge lands with no human anywhere — while the log at
    // no point carries an auto-merge-gate observation.
    const h = harness()
    const slug = await seedAwaitingPr(h)
    const command = await h.store.append(slug, {
      actor: humanActor('operator'),
      type: 'build.auto-merge-requested',
      payload: {},
    })
    h.forge.setPrState(1, { state: 'open', mergeable: false })
    h.forge.setAutoMergeDeferral(1, {
      code: 'merge-conflicts',
      detail:
        "GitHub reports mergeable_state 'DIRTY' — the head branch has merge conflicts with 'main'; " +
        'update the branch or resolve the conflicts and the pending consent will be re-examined',
    })
    await h.store.claimLease(slug, 'runner-live', 60_000)
    const gateObservations = async (): Promise<number> =>
      (await h.store.getEvents(slug)).filter(
        (event) =>
          event.type === 'observation.recorded' &&
          event.payload.refs?.some((ref) => ref.startsWith('auto-merge-gate:')),
      ).length

    // The conflicted gate deferral re-enters reconcile and records nothing.
    expect(await h.dispatcher.tick()).toEqual({ ...emptyTickReport(), conflicted: 1 })
    expect(await gateObservations()).toBe(0)

    // The reconcile epilogue merges the base and verify re-runs in full.
    await h.store.append(slug, {
      actor: KERNEL,
      type: 'reconcile.started',
      payload: { attempt: 1, baseSha: 'base-2' },
    })
    await h.store.append(slug, {
      actor: agentActor('reconcile', 's_reconcile'),
      type: 'reconcile.completed',
      payload: { mergeCommit: 'sha-merge', artifact: { kind: 'reconcile-notes', rev: 0 } },
    })
    await h.store.append(slug, {
      actor: KERNEL,
      type: 'verify.started',
      payload: { step: 'unit', attempt: 2 },
    })
    await h.store.append(slug, {
      actor: KERNEL,
      type: 'verify.completed',
      payload: { step: 'unit', attempt: 2, pass: true },
    })
    expect(await gateObservations()).toBe(0)

    // Clean again: the pending consent is re-examined and native auto-merge
    // is applied without any human action.
    h.forge.setPrState(1, { state: 'open', mergeable: true })
    h.forge.setGatePresence(1, 'present')
    expect(await h.dispatcher.tick()).toEqual(emptyTickReport())
    expect(h.forge.isAutoMergeEnabled(1)).toBe(true)
    const applied = (await h.store.getEvents(slug)).find(
      (event) => event.type === 'landing.native-applied' && event.payload.enabled,
    )
    expect(applied?.payload).toMatchObject({ commandSeq: command.seq })
    expect(await gateObservations()).toBe(0)

    // The forge merges, the janitor observes it, and still nothing is ever
    // recorded — including between the merge fact and build.completed.
    h.forge.setPrState(1, { state: 'merged', sha: 'squash-1' })
    expect(await h.dispatcher.tick()).toEqual(emptyTickReport())
    // The held runner lease keeps the workspace until the runner lets go.
    expect(h.workspaces.releases).toEqual([])
    await h.store.releaseLease(slug, 'runner-live')
    expect(await h.dispatcher.tick()).toEqual({ ...emptyTickReport(), merged: 1 })
    expect((await h.store.getEvents(slug)).map((event) => event.type).slice(-3)).toEqual([
      'pr.merged',
      'build.completed',
      'workspace.released',
    ])
    expect(await gateObservations()).toBe(0)
  })

  test('ungated CLEAN uses guarded squash only while awaiting-pr, then settles by observation', async () => {
    const h = harness()
    const slug = await seedAwaitingPr(h)
    await h.store.append(slug, {
      actor: humanActor('operator'),
      type: 'build.auto-merge-requested',
      payload: {},
    })
    h.forge.setPrState(1, { state: 'open', mergeable: true })
    h.forge.setPrHeadSha(1, PR.headSha)
    h.forge.setGatePresence(1, 'absent')
    await h.store.claimLease(slug, 'runner-live', 60_000)

    expect(await h.dispatcher.tick()).toEqual(emptyTickReport())
    expect(h.forge.isAutoMergeEnabled(1)).toBe(false)
    expect(h.forge.squashMergeCalls).toEqual([
      {
        workspacePath: `/ws/ab/${slug}`,
        number: 1,
        expectedHeadSha: PR.headSha,
        buildSlug: slug,
      },
    ])
    const afterMergeCall = await h.store.getEvents(slug)
    expect(
      afterMergeCall.some((e) => e.type === 'landing.native-applied' && e.payload.enabled),
    ).toBe(false)
    expect(afterMergeCall.some((e) => e.type === 'pr.merged')).toBe(false)

    // The forge call is not a speculative event. Completion waits until the
    // supervising execution releases its process-tree lease.
    expect(await h.dispatcher.tick()).toEqual(emptyTickReport())
    expect(h.workspaces.releases).toEqual([])
    await h.store.releaseLease(slug, 'runner-live')
    expect(await h.dispatcher.tick()).toEqual({ ...emptyTickReport(), merged: 1 })
    const final = await h.store.getEvents(slug)
    expect(final.map((e) => e.type).slice(-3)).toEqual([
      'pr.merged',
      'build.completed',
      'workspace.released',
    ])
    expect(final.at(-2)?.payload).toEqual({ outcome: 'merged' })
  })

  test('ungated UNSTABLE and BEHIND are safe candidates, but positive mergeability is still required', async () => {
    for (const [index, mergeState] of ['UNSTABLE', 'BEHIND'].entries()) {
      const h = harness()
      const slug = await seedAwaitingPr(h, `ungated-${index}`)
      await h.store.append(slug, {
        actor: humanActor('operator'),
        type: 'build.auto-merge-requested',
        payload: {},
      })
      h.forge.setPrState(1, { state: 'open', mergeable: index === 0 ? null : true })
      h.forge.setMergeStateStatus(1, mergeState as 'UNSTABLE' | 'BEHIND')
      h.forge.setGatePresence(1, 'absent')
      await h.store.claimLease(slug, 'runner-live', 60_000)

      await h.dispatcher.tick()
      expect(h.forge.squashMergeCalls).toHaveLength(index === 0 ? 0 : 1)
    }
  })

  test('no intent or cancelled intent never invokes the direct merge', async () => {
    const noIntent = harness()
    const noIntentSlug = await seedAwaitingPr(noIntent)
    noIntent.forge.setPrState(1, { state: 'open', mergeable: true })
    noIntent.forge.setGatePresence(1, 'absent')
    await noIntent.store.claimLease(noIntentSlug, 'runner-live', 60_000)
    await noIntent.dispatcher.tick()
    expect(noIntent.forge.autoMergeCalls.every((call) => !call.enabled)).toBe(true)
    expect(noIntent.forge.squashMergeCalls).toEqual([])

    const cancelled = harness()
    const cancelledSlug = await seedAwaitingPr(cancelled)
    await cancelled.store.append(cancelledSlug, {
      actor: humanActor('operator'),
      type: 'build.auto-merge-requested',
      payload: {},
    })
    await cancelled.store.append(cancelledSlug, {
      actor: humanActor('operator'),
      type: 'build.auto-merge-cancelled',
      payload: {},
    })
    cancelled.forge.setPrState(1, { state: 'open', mergeable: true })
    cancelled.forge.setGatePresence(1, 'absent')
    await cancelled.store.claimLease(cancelledSlug, 'runner-live', 60_000)
    await cancelled.dispatcher.tick()
    expect(cancelled.forge.squashMergeCalls).toEqual([])
    const writes = await cancelled.store.getEvents(cancelledSlug)
    const applied = writes.findLast((event) => event.type === 'landing.native-applied')
    expect(writes.at(-1)?.type).toBe('landing.command-acknowledged')
    expect(applied?.type).toBe('landing.native-applied')
    expect(applied?.payload).toEqual({ enabled: false })
  })

  test('a cancellation merge after classification is caught by the last-moment event reload', async () => {
    const h = harness()
    const slug = await seedAwaitingPr(h)
    await h.store.append(slug, {
      actor: humanActor('operator'),
      type: 'build.auto-merge-requested',
      payload: {},
    })
    h.forge.setPrState(1, { state: 'open', mergeable: true })
    h.forge.setGatePresence(1, 'absent')
    await h.store.claimLease(slug, 'runner-live', 60_000)
    const realSet = h.forge.setAutoMerge.bind(h.forge)
    h.forge.setAutoMerge = async (...args) => {
      const result = await realSet(...args)
      await h.store.append(slug, {
        actor: humanActor('operator'),
        type: 'build.auto-merge-cancelled',
        payload: {},
      })
      return result
    }

    await h.dispatcher.tick()
    expect(h.forge.squashMergeCalls).toEqual([])
    expect((await h.forge.getPrState('/repo', 1)).state).toBe('open')
  })

  test('a head race or direct command failure surfaces and writes no speculative merge fact', async () => {
    const h = harness()
    const slug = await seedAwaitingPr(h)
    await h.store.append(slug, {
      actor: humanActor('operator'),
      type: 'build.auto-merge-requested',
      payload: {},
    })
    h.forge.setPrState(1, { state: 'open', mergeable: true })
    h.forge.setGatePresence(1, 'absent')
    await h.store.claimLease(slug, 'runner-live', 60_000)
    const realSet = h.forge.setAutoMerge.bind(h.forge)
    h.forge.setAutoMerge = async (...args) => {
      const result = await realSet(...args)
      if (result.kind === 'ungated') h.forge.setPrHeadSha(1, 'new-head')
      return result
    }

    expect(await h.dispatcher.tick()).toEqual({
      ...emptyTickReport(),
      janitorFailed: 1,
      janitorDiagnostics: [expect.stringContaining(`build ${slug}: janitor failed —`)],
    })
    expect(h.forge.squashMergeCalls).toEqual([])
    expect((await h.store.getEvents(slug)).some((e) => e.type === 'pr.merged')).toBe(false)
  })

  test('BLOCKED/probe failures are observed once; HAS_HOOKS delegates to native and never falls back', async () => {
    const blocked = harness()
    const blockedSlug = await seedAwaitingPr(blocked)
    await blocked.store.append(blockedSlug, {
      actor: humanActor('operator'),
      type: 'build.auto-merge-requested',
      payload: {},
    })
    blocked.forge.setPrState(1, { state: 'open', mergeable: true })
    blocked.forge.setMergeStateStatus(1, 'BLOCKED')
    blocked.forge.setGatePresence(1, 'absent')
    await blocked.store.claimLease(blockedSlug, 'runner-live', 60_000)
    await blocked.dispatcher.tick()
    await blocked.dispatcher.tick()
    const blockedObservations = (await blocked.store.getEvents(blockedSlug)).filter(
      (event) => event.type === 'observation.recorded',
    )
    expect(blockedObservations).toHaveLength(1)
    expect(blockedObservations[0]?.payload.summary).toContain('Auto-merge gate')
    expect(blockedObservations[0]?.payload.summary).toContain('BLOCKED')
    expect(blocked.forge.squashMergeCalls).toEqual([])

    const probe = harness()
    const probeSlug = await seedAwaitingPr(probe)
    await probe.store.append(probeSlug, {
      actor: humanActor('operator'),
      type: 'build.auto-merge-requested',
      payload: {},
    })
    probe.forge.setPrState(1, { state: 'open', mergeable: true })
    probe.forge.setGateProbeError(1, 'ruleset probe forbidden')
    await probe.store.claimLease(probeSlug, 'runner-live', 60_000)
    await probe.dispatcher.tick()
    await probe.dispatcher.tick()
    const probeEvents = await probe.store.getEvents(probeSlug)
    expect(probeEvents.filter((event) => event.type === 'observation.recorded')).toHaveLength(1)
    expect(
      probeEvents.find((event) => event.type === 'observation.recorded')?.payload.summary,
    ).toContain('ruleset probe forbidden')
    expect(probe.forge.squashMergeCalls).toEqual([])

    // Pending consent is retried and can apply once the condition clears.
    probe.forge.setGatePresence(1, 'present')
    await probe.dispatcher.tick()
    expect(probe.forge.isAutoMergeEnabled(1)).toBe(true)
    expect(
      (await probe.store.getEvents(probeSlug)).some(
        (event) => event.type === 'landing.native-applied' && event.payload.enabled,
      ),
    ).toBe(true)

    const hooks = harness()
    const hooksSlug = await seedAwaitingPr(hooks)
    await hooks.store.append(hooksSlug, {
      actor: humanActor('operator'),
      type: 'build.auto-merge-requested',
      payload: {},
    })
    hooks.forge.setPrState(1, { state: 'open', mergeable: true })
    hooks.forge.setMergeStateStatus(1, 'HAS_HOOKS')
    hooks.forge.setGatePresence(1, 'absent')
    await hooks.store.claimLease(hooksSlug, 'runner-live', 60_000)
    await hooks.dispatcher.tick()
    expect(hooks.forge.isAutoMergeEnabled(1)).toBe(true)
    expect(hooks.forge.squashMergeCalls).toEqual([])
  })

  test('fallback waits for finalize post-steps before merge', async () => {
    const h = harness({
      toml:
        '[finalize]\nsteps = ["release-notes"]\n' +
        '[finalize.release-notes]\nkind = "agent"\nskill = "ab-release-notes"\n',
    })
    const slug = await seedAwaitingPr(h)
    await h.store.append(slug, {
      actor: humanActor('operator'),
      type: 'build.auto-merge-requested',
      payload: {},
    })
    h.forge.setPrState(1, { state: 'open', mergeable: true })
    h.forge.setGatePresence(1, 'absent')
    await h.store.claimLease(slug, 'runner-live', 60_000)

    await h.dispatcher.tick()
    expect(h.forge.squashMergeCalls).toEqual([])
    await h.store.append(slug, {
      actor: agentActor('release-notes', 's_9'),
      type: 'finalize.step-completed',
      payload: { step: 'release-notes', ok: true },
    })
    await h.dispatcher.tick()
    expect(h.forge.squashMergeCalls).toHaveLength(1)
  })

  test.each([false, true])(
    'merge and native maintenance wait for post-reconcile verify (maintenance=%s)',
    async (maintenance) => {
      const toml = [
        '[commands]',
        'test = "bun test"',
        '[verify]',
        'steps = ["unit"]',
        '[verify.unit]',
        'kind = "check"',
        'command = "test"',
      ].join('\n')
      const h = harness({ toml })
      h.tickets.add(readyTicket('T-verify', { state: 'Done', labels: [] }))
      const slug = await seedBuild(h, { ticketId: 'T-verify' })
      await seedLoopsApproved(h, slug)
      await h.store.append(slug, {
        actor: KERNEL,
        type: 'verify.started',
        payload: { step: 'unit', attempt: 1 },
      })
      await h.store.append(slug, {
        actor: KERNEL,
        type: 'verify.completed',
        payload: { step: 'unit', attempt: 1, pass: true },
      })
      await h.store.append(slug, {
        actor: KERNEL,
        type: 'finalize.completed',
        payload: { pr: PR },
      })
      await h.store.append(slug, {
        actor: DISPATCHER,
        type: 'pr.conflicted',
        payload: { baseSha: 'base-old' },
      })
      await h.store.append(slug, {
        actor: KERNEL,
        type: 'reconcile.started',
        payload: { attempt: 1, baseSha: 'base-old' },
      })
      await h.store.append(slug, {
        actor: agentActor('reconcile', 's_9'),
        type: 'reconcile.completed',
        payload: {
          mergeCommit: 'merge-1',
          artifact: { kind: 'reconcile-notes', rev: 0 },
        },
      })
      const command = await h.store.append(slug, {
        actor: humanActor('operator'),
        type: 'build.auto-merge-requested',
        payload: {},
      })
      if (maintenance) {
        await h.store.append(slug, {
          actor: DISPATCHER,
          type: 'pr.auto-merge-enabled',
          payload: { commandSeq: command.seq },
        })
      }
      h.forge.setPrState(1, { state: 'open', mergeable: true })
      if (maintenance) h.forge.setAutoMergeState(1, true)
      h.forge.setGatePresence(1, maintenance ? 'present' : 'absent')
      await h.store.claimLease(slug, 'runner-live', 60_000)

      await h.dispatcher.tick()
      expect(h.forge.squashMergeCalls).toEqual([])
      expect(h.forge.autoMergeCalls.every((call) => !call.enabled)).toBe(true)
      await h.store.append(slug, {
        actor: KERNEL,
        type: 'verify.started',
        payload: { step: 'unit', attempt: 2 },
      })
      await h.store.append(slug, {
        actor: KERNEL,
        type: 'verify.completed',
        payload: { step: 'unit', attempt: 2, pass: true },
      })
      await h.dispatcher.tick()
      expect(h.forge.squashMergeCalls).toHaveLength(maintenance ? 0 : 1)
      expect(h.forge.autoMergeCalls.filter((call) => call.enabled)).toHaveLength(1)
      expect(h.forge.buildSlugs.get(1)).toBe(slug)
      if (maintenance)
        expect(
          (await h.store.getEvents(slug)).filter(
            (e) => e.type === 'landing.native-applied' && e.payload.enabled,
          ),
        ).toHaveLength(1)
    },
  )

  test('a pending cancellation disables native auto-merge before recording a new conflict', async () => {
    const h = harness()
    const slug = await seedAwaitingPr(h)
    const enable = await h.store.append(slug, {
      actor: humanActor('operator'),
      type: 'build.auto-merge-requested',
      payload: {},
    })
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'pr.auto-merge-enabled',
      payload: { commandSeq: enable.seq },
    })
    h.forge.setPrState(1, { state: 'open', mergeable: true })
    h.forge.setAutoMergeState(1, true)
    await h.store.append(slug, {
      actor: humanActor('operator'),
      type: 'build.auto-merge-cancelled',
      payload: {},
    })
    h.forge.setPrState(1, { state: 'open', mergeable: false })

    expect(await h.dispatcher.tick()).toEqual({
      ...emptyTickReport(),
      conflicted: 1,
    })
    expect(h.forge.isAutoMergeEnabled(1)).toBe(false)
    expect(h.forge.autoMergeCalls).toEqual([
      {
        workspacePath: `/ws/ab/${slug}`,
        number: 1,
        enabled: false,
        changed: true,
      },
    ])
    const events = await h.store.getEvents(slug)
    expect(events.map((event) => event.type).slice(-3)).toEqual([
      'landing.native-applied',
      'landing.command-acknowledged',
      'pr.conflicted',
    ])
    expect(events.at(-3)?.payload).toEqual({ enabled: false })
  })

  test('a cancellation arriving during an existing conflict is applied without waiting for reconcile', async () => {
    const h = harness()
    const slug = await seedAwaitingPr(h)
    const enable = await h.store.append(slug, {
      actor: humanActor('operator'),
      type: 'build.auto-merge-requested',
      payload: {},
    })
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'pr.auto-merge-enabled',
      payload: { commandSeq: enable.seq },
    })
    h.forge.setPrState(1, { state: 'open', mergeable: false })
    h.forge.setAutoMergeState(1, true)
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'pr.conflicted',
      payload: { baseSha: 'base-old' },
    })
    await h.store.append(slug, {
      actor: humanActor('operator'),
      type: 'build.auto-merge-cancelled',
      payload: {},
    })
    await h.store.claimLease(slug, 'runner-live', 60_000)

    expect(await h.dispatcher.tick()).toEqual(emptyTickReport())
    expect(h.forge.isAutoMergeEnabled(1)).toBe(false)
    const events = await h.store.getEvents(slug)
    expect(events.at(-1)?.type).toBe('landing.command-acknowledged')
    expect(events.at(-2)?.type).toBe('landing.native-applied')
    expect(events.at(-2)?.payload).toEqual({ enabled: false })
    expect(events.filter((event) => event.type === 'pr.conflicted')).toHaveLength(1)
  })

  test('a conflict is routed to reconcile before any native or direct auto-merge attempt', async () => {
    const h = harness()
    const slug = await seedAwaitingPr(h)
    await h.store.append(slug, {
      actor: humanActor('operator'),
      type: 'build.auto-merge-requested',
      payload: {},
    })
    h.forge.setPrState(1, { state: 'open', mergeable: false })
    h.forge.setGatePresence(1, 'absent')

    expect(await h.dispatcher.tick()).toEqual({
      ...emptyTickReport(),
      conflicted: 1,
    })
    expect(h.forge.autoMergeCalls.every((call) => !call.enabled)).toBe(true)
    expect(h.forge.squashMergeCalls).toEqual([])
  })

  test('conflicted PR: pr.conflicted{baseSha} from the forge + runner re-attach, deduped while pending', async () => {
    const h = harness({ tickets: [readyTicket('T-1', { labels: [] })] })
    const slug = await seedBuild(h, { ticketId: 'T-1', pr: PR })
    h.forge.setPrState(1, { state: 'open', mergeable: false })

    const report = await h.dispatcher.tick()
    expect(report).toEqual({ ...emptyTickReport(), conflicted: 1 })

    // The authoritative fake forge supplies the destination SHA.
    expect(h.execCalls).toEqual([
      ['git', 'rev-parse', '--verify', `refs/heads/ab/${slug}^{commit}`],
    ])
    const events = await h.store.getEvents(slug)
    expect(events.at(-1)?.type).toBe('pr.conflicted')
    expect(events.at(-1)?.payload).toEqual({ baseSha: BASE_SHA })
    // The dispatcher never runs agents (§15.7): it re-attached a runner.
    expect(h.launches).toEqual([slug])
    // The workspace stays provisioned — reconcile needs it.
    expect(h.workspaces.releases).toEqual([])

    // Next tick, still conflicted on the forge, reconcile pending (the
    // re-attached runner holds the lease): no duplicate event, no relaunch.
    await h.store.claimLease(slug, 'runner-2', 60_000)
    expect(await h.dispatcher.tick()).toEqual(emptyTickReport())
    const after = await h.store.getEvents(slug)
    expect(after.filter((e) => e.type === 'pr.conflicted')).toHaveLength(1)
    expect(h.launches).toEqual([slug])

    // The forge is authoritative even when a physical checkout exists: an
    // origin-URL identity never reads the checkout for baseSha.
    const url = harness({
      tickets: [readyTicket('T-1', { labels: [] })],
      repo: 'https://github.com/acme/app',
      checkout: '/repos/checkout',
    })
    const urlSlug = await seedBuild(url, {
      ticketId: 'T-1',
      pr: PR,
      repo: 'https://github.com/acme/app',
    })
    url.forge.setPrState(1, { state: 'open', mergeable: false })
    expect(await url.dispatcher.tick()).toEqual({ ...emptyTickReport(), conflicted: 1 })
    expect(url.execCalls).toEqual([
      ['git', 'rev-parse', '--verify', `refs/heads/ab/${urlSlug}^{commit}`],
    ])
  })

  test('conflicted re-entry records replacement provisioning failures durably', async () => {
    const workspaceProvider: WorkspaceProvider = {
      name: 'remote-test',
      preservation: async () => ({ outcome: 'preserved', heads: [] }),
      recovery: {
        fence: async () => ({ outcome: 'confirmed' }),
        reap: async () => ({
          outcome: 'absent',
          snapshots: { outcome: 'confirmed', deleted: 0 },
        }),
      },
      provision: async () => {
        throw new Error('remote environment no longer exists')
      },
      release: async () => undefined,
    }
    const h = harness({ workspaceProvider })
    const slug = await seedBuild(h, {
      pr: PR,
      workspaceRef: 'sandbox-g0',
      workspaceProvider: 'remote-test',
    })
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'workspace.released',
      payload: { ref: 'sandbox-g0', reason: 'replacement' },
    })
    h.forge.setPrState(1, { state: 'open', mergeable: false })

    // The janitor kicks the background replacement provisioning and returns;
    // the provision failure is recorded durably inside the continuation.
    expect((await h.dispatcher.tick()).janitorFailed).toBe(0)
    await h.dispatcher.drainProvisioning()

    const failures = (await h.store.getEvents(slug)).filter(
      (event) => event.type === 'infrastructure.failed' && event.payload.operation === 'provision',
    )
    expect(failures.length).toBeGreaterThan(0)
    expect(failures[0]?.payload).toMatchObject({
      provider: 'remote-test',
      workspaceRef: 'sandbox-g0',
      cause: 'missing',
      error: 'remote environment no longer exists',
    })
  })

  test('conflict resolved upstream (mergeable true after reconcile.completed): no event', async () => {
    const h = harness()
    const slug = await seedBuild(h, { pr: PR })
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'pr.conflicted',
      payload: { baseSha: 'old-base' },
    })
    await h.store.append(slug, {
      actor: agentActor('reconcile', 's_9'),
      type: 'reconcile.completed',
      payload: { mergeCommit: 'merge-1', artifact: { kind: 'reconcile-notes', rev: 0 } },
    })
    h.forge.setPrState(1, { state: 'open', mergeable: true })
    // The reconcile runner is still alive re-running verify (§15.7); a
    // healthy lease keeps the sweep out, isolating the janitor's dedupe.
    await h.store.claimLease(slug, 'runner-2', 60_000)
    const before = (await h.store.getEvents(slug)).length

    expect(await h.dispatcher.tick()).toEqual(emptyTickReport())
    expect((await h.store.getEvents(slug)).slice(before).map((event) => event.type)).toEqual([
      'target.distance',
      'landing.native-applied',
    ])
    expect(h.launches).toEqual([])
  })

  test('baseSha routes through the forge remoteBranchSha capability when present (no exec)', async () => {
    // Origin mode: the dispatcher's repo is the normalized origin — there is
    // no checkout for `git ls-remote` to read, so the forge answers.
    const forgeWithCapability = new Proxy(harness().forge, {}) as FakeForge & {
      remoteBranchSha?: (branch: string) => Promise<string>
    }
    forgeWithCapability.remoteBranchSha = async (branch) =>
      branch === 'main' ? 'b'.repeat(40) : Promise.reject(new Error('absent'))

    const h = harness({
      forge: forgeWithCapability,
      exec: async () => {
        throw new Error('host exec must not run when the forge answers')
      },
    })
    const slug = await seedBuild(h, { pr: PR })
    h.forge.setPrState(1, { state: 'open', mergeable: false })

    await h.dispatcher.tick()
    const events = await h.store.getEvents(slug)
    expect(events.at(-1)?.type).toBe('pr.conflicted')
    expect(events.at(-1)?.payload).toEqual({ baseSha: 'b'.repeat(40) })
  })

  // AUT-520/AUT-527: isRemoteWorkspace decides both the local-branch git
  // steps (remote workspaces never create a local branch) and the closePr path
  // forgeWorkspacePath picks (remote forges close against the store identity,
  // local forges against the physical checkout). These cross-cases pin
  // marker-over-name precedence for both: the marker decides when present,
  // overriding a suggestive provider name in either direction; the name
  // reading is only the legacy fallback for journals written before the marker
  // existed. The closePr call precedes any PR-settlement branch, so an open PR
  // pins the path decision for every settlement case.
  test.each([
    ['a legacy vercel-sandbox journal without a marker', 'vercel-sandbox', undefined],
    ['a provisioned payload carrying the remote marker over a local-suggestive name', 'fake', true],
    [
      'a provisioned payload carrying the local marker over a remote-suggestive name',
      'vercel-sandbox',
      false,
    ],
  ])(
    'abort cleanup follows isRemoteWorkspace for the local-branch git step and closePr: %s',
    async (_name, provider, remote) => {
      // Harness wiring follows the provider name only: the dispatcher routes
      // release and reap by the name on the provisioned fact, so the fake
      // provider must present under that name. Outcome expectations below
      // derive from the marker (with the legacy fallback), mirroring
      // isRemoteWorkspace — not from the name.
      const nameSuggestsRemote = provider === 'vercel-sandbox'
      const expectRemote = remote ?? nameSuggestsRemote
      const h = harness({
        workspaceName: nameSuggestsRemote ? 'vercel-sandbox' : undefined,
        tickets: [readyTicket('T-1', { labels: [] })],
      })
      const slug = await seedBuild(h, {
        ticketId: 'T-1',
        pr: PR,
        workspaceProvider: provider,
        ...(remote !== undefined ? { workspaceRemote: remote } : {}),
      })
      h.forge.setPrState(PR.number, { state: 'open', mergeable: true })
      await h.store.append(slug, { actor: KERNEL, type: 'build.aborted', payload: {} })

      expect(await h.dispatcher.tick()).toEqual({ ...emptyTickReport(), abandoned: 1 })
      const events = await h.store.getEvents(slug)
      expect(events.some((event) => event.type === 'abort.remote-branch-deleted')).toBe(true)
      expect(events.some((event) => event.type === 'abort.local-branch-deleted')).toBe(
        !expectRemote,
      )
      if (expectRemote) {
        expect(h.execCalls).toEqual([])
      } else {
        expect(h.execCalls).toContainEqual(['git', 'check-ref-format', `refs/heads/ab/${slug}`])
      }
      expect(h.forge.closePrCalls).toEqual([
        { workspacePath: expectRemote ? REPO : `/ws/ab/${slug}`, number: PR.number },
      ])
      expect(events.some((event) => event.type === 'pr.closed')).toBe(true)
      // The workspace (a sandbox when remote) is released after the PR closes.
      expect(h.workspaces.releases).toHaveLength(1)
      expect(events.at(-1)?.payload).toEqual({ outcome: 'abandoned' })
    },
  )

  test('abort cleanup records an unknown remote delete and retries it durably', async () => {
    let fail = true
    const remote: WorkspaceProvider = {
      name: 'remote-test',
      preservation: async () => ({ outcome: 'preserved', heads: [] }),
      recovery: {
        fence: async () => ({ outcome: 'confirmed' }),
        async reap() {
          if (fail) throw new Error('delete acknowledgement timed out')
          return { outcome: 'confirmed', snapshots: { outcome: 'confirmed', deleted: 2 } }
        },
      },
      async provision() {
        throw new Error('not used')
      },
      async release() {},
    }
    const h = harness({ workspaceProvider: remote })
    const slug = await seedBuild(h, {
      workspaceRef: 'sandbox-g0',
      workspaceProvider: 'remote-test',
    })
    await h.store.append(slug, { actor: KERNEL, type: 'build.aborted', payload: {} })

    expect((await h.dispatcher.tick({ acceptNewWork: false })).janitorFailed).toBe(1)
    let events = await h.store.getEvents(slug)
    expect(events.filter((event) => event.type === 'infrastructure.failed')).toHaveLength(1)
    expect(
      events.filter((event) => event.type === 'infrastructure.cleanup-attempted').at(-1)?.payload,
    ).toMatchObject({ operation: 'delete', outcome: 'unknown', attempt: 1 })
    expect(events.some((event) => event.type === 'workspace.released')).toBe(false)

    h.clock.advance(30_000)
    fail = false
    expect((await h.dispatcher.tick({ acceptNewWork: false })).abandoned).toBe(1)
    events = await h.store.getEvents(slug)
    const confirmed = events
      .filter((event) => event.type === 'infrastructure.cleanup-attempted')
      .at(-1)
    expect(confirmed?.payload).toMatchObject({
      provider: 'remote-test',
      workspaceRef: 'sandbox-g0',
      operation: 'delete',
      outcome: 'confirmed',
      attempt: 2,
      snapshots: { outcome: 'confirmed', deleted: 2 },
    })
    // Snapshot purge evidence lands immediately before the durable release fact.
    const releasedIndex = events.findIndex((event) => event.type === 'workspace.released')
    expect(releasedIndex).toBe(events.indexOf(confirmed!) + 1)
  })

  test('aborted build: releases everything, preserves labels, returns to Triage, and second tick no-ops', async () => {
    const h = harness({ tickets: [readyTicket('T-1', { labels: ['autobuild', 'priority:high'] })] })
    const slug = await seedBuild(h, { ticketId: 'T-1' })
    await h.store.append(slug, { actor: KERNEL, type: 'build.aborted', payload: {} })

    const report = await h.dispatcher.tick()
    expect(report).toEqual({ ...emptyTickReport(), abandoned: 1 })

    const events = await h.store.getEvents(slug)
    expect(events.map((e) => e.type).slice(-5)).toEqual([
      'workspace.released',
      'abort.remote-branch-deleted',
      'abort.local-branch-deleted',
      'abort.ticket-returned',
      'build.completed',
    ])
    expect(events.at(-1)?.payload).toEqual({ outcome: 'abandoned' })
    expect(h.workspaces.releases.map((r) => r.ref)).toEqual([`/ws/ab/${slug}`])
    // Aborted work goes back to a human (D1 discipline), never to Done.
    expect(h.tickets.transitions).toEqual([{ id: 'T-1', state: 'Triage' }])
    expect(h.tickets.updates).toEqual([
      {
        id: 'T-1',
        patch: { labels: ['autobuild', 'priority:high', 'autobuild:aborted'] },
      },
    ])
    expect(h.forge.deleteBranchCalls).toEqual([{ workspacePath: REPO, branch: `ab/${slug}` }])
    expect(h.execCalls.slice(-2)).toEqual([
      ['git', 'check-ref-format', `refs/heads/ab/${slug}`],
      ['git', 'update-ref', '-d', `refs/heads/ab/${slug}`],
    ])
    expect(h.tickets.comments).toEqual([
      { id: 'T-1', body: `build ${slug} aborted — returned to Triage` },
    ])
    // The default hand-back is reported once and settled.
    const handback = (await h.store.getRepoEvents(REPO)).filter(
      (event) => event.type === 'ticket.handed-back' || event.type === 'ticket.handback-settled',
    )
    expect(handback.map((event) => event.type)).toEqual([
      'ticket.handed-back',
      'ticket.handback-settled',
    ])
    expect(handback[0]?.payload).toMatchObject({ cause: 'abort', state: 'Triage', role: 'triage' })

    expect(await h.dispatcher.tick()).toEqual(emptyTickReport())
    expect(await h.store.getEvents(slug)).toHaveLength(events.length)
  })

  describe('ticket hand-back reports', () => {
    const handbacks = async (h: Harness) =>
      (await h.store.getRepoEvents(REPO)).filter(
        (event) => event.type === 'ticket.handed-back' || event.type === 'ticket.handback-settled',
      )
    const requestAbort = async (
      h: Harness,
      slug: string,
      payload: { to?: 'triage' | 'ready'; reason?: string } = {},
    ) => {
      await h.store.append(slug, {
        actor: humanActor('operator'),
        type: 'build.abort-requested',
        payload,
      })
      await h.store.append(slug, { actor: KERNEL, type: 'build.aborted', payload: {} })
    }

    test('abort --to ready moves a conforming ticket straight to Ready with blockers kept, then reports once', async () => {
      const h = harness({ tickets: [readyTicket('T-1', { blockedBy: ['T-9'] })] })
      const slug = await seedBuild(h, { ticketId: 'T-1' })
      await requestAbort(h, slug, { to: 'ready', reason: 'waiting on T-9' })

      expect((await h.dispatcher.tick({ acceptNewWork: false })).abandoned).toBe(1)
      expect(h.tickets.transitions).toEqual([{ id: 'T-1', state: 'Ready' }])
      expect(h.tickets.comments).toEqual([
        { id: 'T-1', body: `build ${slug} aborted — returned to Ready\nReason: waiting on T-9` },
      ])
      expect((await h.tickets.get('T-1'))?.blockedBy).toEqual(['T-9'])
      const events = await h.store.getEvents(slug)
      expect(events.map((event) => event.type).slice(-2)).toEqual([
        'abort.ticket-returned',
        'build.completed',
      ])
      const journal = await handbacks(h)
      expect(journal.map((event) => event.type)).toEqual([
        'ticket.handed-back',
        'ticket.handback-settled',
      ])
      expect(journal[0]?.payload).toEqual({
        ticket: { source: 'fake', id: 'T-1', title: slug },
        build: slug,
        cause: 'abort',
        state: 'Ready',
        role: 'ready',
        reason: 'waiting on T-9',
      })
      // The completion fact follows the report, which follows the move.
      const completed = events.find((event) => event.type === 'build.completed')!
      expect(Date.parse(completed.ts)).toBeGreaterThanOrEqual(Date.parse(journal[0]!.ts))

      await h.dispatcher.tick({ acceptNewWork: false })
      expect(await handbacks(h)).toHaveLength(2)
      expect(h.tickets.transitions).toHaveLength(1)
    })

    test('abort --to ready falls back to Triage for a nonconforming ticket and lists what is missing', async () => {
      const h = harness({ tickets: [readyTicket('T-1', { body: 'make it faster' })] })
      const slug = await seedBuild(h, { ticketId: 'T-1' })
      await requestAbort(h, slug, { to: 'ready' })

      await h.dispatcher.tick({ acceptNewWork: false })
      expect(h.tickets.transitions).toEqual([{ id: 'T-1', state: 'Triage' }])
      const comment = h.tickets.comments[0]!.body
      expect(comment).toContain(`build ${slug} aborted — returned to Triage instead of Ready`)
      expect(comment).toContain("an '## Out of scope' heading")
      const [report] = await handbacks(h)
      expect(report?.payload).toMatchObject({
        cause: 'abort',
        state: 'Triage',
        role: 'triage',
        requested: 'ready',
        missing: expect.arrayContaining(["an '## Out of scope' heading"]),
      })
    })

    test('a completion that fails after the report committed retries without a second move or report', async () => {
      const h = harness({ tickets: [readyTicket('T-1')] })
      const slug = await seedBuild(h, { ticketId: 'T-1' })
      await requestAbort(h, slug, { to: 'ready' })
      const append = h.store.append.bind(h.store)
      let fail = true
      h.store.append = (async (target, event) => {
        if (event.type === 'build.completed' && fail) {
          fail = false
          throw new Error('completion append lost')
        }
        return append(target, event)
      }) as typeof h.store.append

      expect((await h.dispatcher.tick({ acceptNewWork: false })).janitorFailed).toBe(1)
      expect((await handbacks(h)).map((event) => event.type)).toEqual(['ticket.handed-back'])
      h.clock.advance(30_000)
      await h.dispatcher.tick({ acceptNewWork: false })
      expect(reduceBuild(await h.store.getEvents(slug)).status).toBe('done')
      expect((await handbacks(h)).map((event) => event.type)).toEqual([
        'ticket.handed-back',
        'ticket.handback-settled',
      ])
      expect(h.tickets.transitions).toEqual([{ id: 'T-1', state: 'Ready' }])
    })

    test('a report whose acknowledgement is lost is never appended twice', async () => {
      const h = harness({ tickets: [readyTicket('T-1')] })
      const slug = await seedBuild(h, { ticketId: 'T-1' })
      await requestAbort(h, slug)
      const appendRepo = h.store.appendRepo.bind(h.store)
      let fail = true
      h.store.appendRepo = (async (repo, event) => {
        const committed = await appendRepo(repo, event)
        if (event.type === 'ticket.handed-back' && fail) {
          fail = false
          throw new Error('acknowledgement lost')
        }
        return committed
      }) as typeof h.store.appendRepo

      expect((await h.dispatcher.tick({ acceptNewWork: false })).janitorFailed).toBe(1)
      h.clock.advance(30_000)
      await h.dispatcher.tick({ acceptNewWork: false })
      expect(reduceBuild(await h.store.getEvents(slug)).status).toBe('done')
      expect(
        (await handbacks(h)).filter((event) => event.type === 'ticket.handed-back'),
      ).toHaveLength(1)
      expect(h.tickets.transitions).toHaveLength(1)
    })

    test('a failed settlement is completed by a later tick', async () => {
      const h = harness({ tickets: [readyTicket('T-1')] })
      const slug = await seedBuild(h, { ticketId: 'T-1' })
      await requestAbort(h, slug)
      const appendRepo = h.store.appendRepo.bind(h.store)
      // Both the inline settle and this tick's settlement pass fail.
      let failures = 2
      h.store.appendRepo = (async (repo, event) => {
        if (event.type === 'ticket.handback-settled' && failures > 0) {
          failures--
          throw new Error('settle append failed')
        }
        return appendRepo(repo, event)
      }) as typeof h.store.appendRepo

      expect((await h.dispatcher.tick({ acceptNewWork: false })).abandoned).toBe(1)
      expect(reduceBuild(await h.store.getEvents(slug)).status).toBe('done')
      expect((await handbacks(h)).map((event) => event.type)).toEqual(['ticket.handed-back'])
      await h.dispatcher.tick({ acceptNewWork: false })
      expect((await handbacks(h)).map((event) => event.type)).toEqual([
        'ticket.handed-back',
        'ticket.handback-settled',
      ])
      const { readRepositoryFacts } = await import('../store/reduced-reads')
      expect((await readRepositoryFacts(h.store, REPO, true)).value.handbacks).toEqual({})
    })

    test('a discard reports its Ready hand-back once, after its checkpoint', async () => {
      const h = harness({ tickets: [readyTicket('T-recover', { state: 'Doing' })] })
      await seedInterrupted(h, 'discard-me')
      await h.store.append('discard-me', {
        actor: humanActor('operator'),
        type: 'build.discard-requested',
        payload: {},
      })
      const append = h.store.append.bind(h.store)
      let fail = true
      h.store.append = (async (target, event) => {
        if (event.type === 'build.completed' && fail) {
          fail = false
          throw new Error('completion append lost')
        }
        return append(target, event)
      }) as typeof h.store.append

      await h.dispatcher.tick({ acceptNewWork: false })
      h.clock.advance(30_000)
      await h.dispatcher.tick({ acceptNewWork: false })
      const events = await h.store.getEvents('discard-me')
      expect(
        events
          .map((event) => event.type)
          .filter((type) => type === 'build.ticket-returned' || type === 'build.completed'),
      ).toEqual(['build.ticket-returned', 'build.completed'])
      expect(h.tickets.transitions.filter((entry) => entry.id === 'T-recover')).toEqual([
        { id: 'T-recover', state: 'Ready' },
      ])
      const journal = await handbacks(h)
      expect(journal.map((event) => event.type)).toEqual([
        'ticket.handed-back',
        'ticket.handback-settled',
      ])
      expect(journal[0]?.payload).toMatchObject({
        build: 'discard-me',
        cause: 'discard',
        state: 'Ready',
        role: 'ready',
      })
    })

    test('a closed PR reports its Triage hand-back once', async () => {
      const h = harness({ tickets: [readyTicket('T-1', { labels: [] })] })
      const slug = await seedBuild(h, { ticketId: 'T-1', pr: PR })
      h.forge.setPrState(1, { state: 'closed' })
      const append = h.store.append.bind(h.store)
      let fail = true
      h.store.append = (async (target, event) => {
        if (event.type === 'build.completed' && fail) {
          fail = false
          throw new Error('completion append lost')
        }
        return append(target, event)
      }) as typeof h.store.append

      await h.dispatcher.tick()
      h.clock.advance(30_000)
      await h.dispatcher.tick()
      expect(reduceBuild(await h.store.getEvents(slug)).status).toBe('done')
      expect(h.tickets.transitions).toEqual([{ id: 'T-1', state: 'Triage' }])
      const journal = await handbacks(h)
      expect(journal.map((event) => event.type)).toEqual([
        'ticket.handed-back',
        'ticket.handback-settled',
      ])
      expect(journal[0]?.payload).toMatchObject({ build: slug, cause: 'pr-closed', role: 'triage' })
    })
  })

  test('abort local-branch cleanup runs git in the physical checkout, not the origin-URL identity', async () => {
    // The saga's git steps cwd into the checkout — with cwd = the store
    // identity (an origin URL) check-ref-format/update-ref fail and strand
    // the abort (f_8061f912).
    const h = harness({
      tickets: [readyTicket('T-1', { labels: [] })],
      repo: 'https://github.com/acme/app',
      checkout: '/repos/checkout',
    })
    const slug = await seedBuild(h, { ticketId: 'T-1', repo: 'https://github.com/acme/app' })
    await h.store.append(slug, { actor: KERNEL, type: 'build.aborted', payload: {} })

    await h.dispatcher.tick()
    expect(h.execCwds.slice(-2)).toEqual(['/repos/checkout', '/repos/checkout'])
  })

  test('queued vercel-sandbox abort with no open workspace skips the local-branch git step entirely', async () => {
    // A never-provisioned remote build has no open workspace fact; the
    // local-branch git step must not run on the strength of `open === null`
    // implying a local workspace (f_f94f113a). Origin mode has no checkout:
    // any host exec would cwd into a scratch directory and fail the saga.
    const h = harness({
      workspaceName: 'vercel-sandbox',
      tickets: [readyTicket('T-1', { labels: [] })],
      repo: 'https://github.com/acme/app',
      exec: async () => {
        throw new Error('host exec must not run for a never-provisioned remote abort')
      },
    })
    const slug = await seedBuild(h, {
      ticketId: 'T-1',
      repo: 'https://github.com/acme/app',
      workspace: false,
      attached: false,
    })
    await h.store.append(slug, { actor: KERNEL, type: 'build.aborted', payload: {} })

    const report = await h.dispatcher.tick({ acceptNewWork: false })
    expect(report.janitorFailed).toBe(0)
    expect(report.abandoned).toBe(1)
    const events = await h.store.getEvents(slug)
    expect(events.some((event) => event.type === 'abort.remote-branch-deleted')).toBe(true)
    expect(events.some((event) => event.type === 'abort.local-branch-deleted')).toBe(false)
    expect(h.execCalls).toEqual([])
    expect(events.at(-1)?.payload).toEqual({ outcome: 'abandoned' })
  })

  test('abort cleanup hands local forges the physical checkout, never the origin-URL identity', async () => {
    // LocalGitForge treats workspacePath as a git cwd; the store identity is
    // an origin URL in checkout mode (f_c0437741). The remote-branch delete,
    // the PR close fallback with no open workspace, and PR-attachment
    // reclamation all carry the checkout instead.
    const h = harness({
      tickets: [readyTicket('T-1', { labels: [] })],
      repo: 'https://github.com/acme/app',
      checkout: '/repos/checkout',
    })
    const slug = await seedBuild(h, {
      ticketId: 'T-1',
      repo: 'https://github.com/acme/app',
      pr: PR,
      workspace: false,
    })
    await h.store.append(slug, { actor: KERNEL, type: 'build.aborted', payload: {} })
    h.forge.setPrState(PR.number, { state: 'open', mergeable: null })

    const report = await h.dispatcher.tick({ acceptNewWork: false })
    expect(report.janitorFailed).toBe(0)
    expect(report.abandoned).toBe(1)
    const branch = `ab/${slug}`
    // PR close ran with no open workspace → the checkout fallback.
    expect(h.forge.closePrCalls).toEqual([{ workspacePath: '/repos/checkout', number: PR.number }])
    expect(h.forge.deleteBranchCalls).toEqual([{ workspacePath: '/repos/checkout', branch }])
  })

  test('PR-attachment reclamation runs from the physical checkout, not the origin-URL identity', async () => {
    const h = harness({
      prAttachments: true,
      repo: 'https://github.com/acme/app',
      checkout: '/repos/checkout',
    })
    const slug = await seedBuild(h, {
      slug: 'reclaim-checkout',
      repo: 'https://github.com/acme/app',
      workspace: false,
    })
    const hosted = await seedHostedPrAttachment(h, slug)
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'build.completed',
      payload: { outcome: 'abandoned' },
    })

    expect(await h.dispatcher.tick()).toEqual(emptyTickReport())
    expect(h.forge.prAttachmentReclaims).toEqual([
      { workspacePath: '/repos/checkout', asset: hosted.payload.asset },
    ])
  })

  test('queued abort is dispatcher-acknowledged before the complete cleanup saga', async () => {
    const h = harness({ tickets: [readyTicket('T-queued-abort', { labels: [] })] })
    const slug = await seedBuild(h, {
      slug: 'queued-abort',
      ticketId: 'T-queued-abort',
      attached: false,
    })
    await h.store.append(slug, {
      actor: humanActor('operator'),
      type: 'build.abort-requested',
      payload: { reason: 'cancel queued work' },
    })

    expect(await h.dispatcher.tick()).toEqual({ ...emptyTickReport(), abandoned: 1 })
    const events = await h.store.getEvents(slug)
    const acknowledged = events.find((event) => event.type === 'build.aborted')
    expect(acknowledged?.actor).toEqual(DISPATCHER)
    expect(events.at(-1)).toMatchObject({
      type: 'build.completed',
      payload: { outcome: 'abandoned' },
    })
  })

  // AUT-527 audit: the parameterized dimension here is the PR's forge state at
  // abort time (open / closed / merged), orthogonal to the marker-vs-name
  // decision of isRemoteWorkspace. But the closePr workspacePath asserted below
  // comes from forgeWorkspacePath, which branches on isRemoteWorkspace — a
  // marker-sensitive decision this site's default seed (legacy local, no
  // remote marker) cannot discriminate: under a name-keyed revert every case
  // still reads local and still passes. The 'abort cleanup follows
  // isRemoteWorkspace' test.each above pins that precedence for the saga's
  // closePr step with marker-over-name cross-cases.
  test.each([
    ['open', { state: 'open', mergeable: true } as const, 'pr.closed'],
    ['already closed', { state: 'closed' } as const, 'pr.closed'],
    ['merged before close', { state: 'merged', sha: 'landing-sha' } as const, 'pr.merged'],
  ])(
    'aborted build with %s PR records the authoritative settlement',
    async (_name, prState, fact) => {
      const h = harness()
      const slug = await seedBuild(h, { pr: PR })
      h.forge.setPrState(PR.number, prState)
      await h.store.append(slug, { actor: KERNEL, type: 'build.aborted', payload: {} })

      expect(await h.dispatcher.tick()).toEqual({ ...emptyTickReport(), abandoned: 1 })
      const events = await h.store.getEvents(slug)
      expect(events.some((event) => event.type === fact)).toBe(true)
      expect(h.forge.closePrCalls).toEqual([{ workspacePath: `/ws/ab/${slug}`, number: PR.number }])
      if (fact === 'pr.merged') {
        expect(events.find((event) => event.type === 'pr.merged')?.payload).toEqual({
          sha: 'landing-sha',
          buildTrailerPresent: false,
        })
      }
    },
  )

  test('a later-step outage resumes from durable checkpoints without repeating settled effects', async () => {
    const h = harness({ tickets: [readyTicket('T-checkpoint', { labels: ['keep-me'] })] })
    const slug = await seedBuild(h, { slug: 'checkpoint', ticketId: 'T-checkpoint', pr: PR })
    h.forge.setPrState(PR.number, { state: 'open', mergeable: true })
    h.forge.failNextDeleteBranch('remote unavailable')
    await h.store.claimLease(slug, 'runner-live', 60_000)
    await h.store.append(slug, { actor: KERNEL, type: 'build.aborted', payload: {} })

    expect(await h.dispatcher.tick({ acceptNewWork: false })).toEqual(emptyTickReport())
    expect(h.workspaces.releases).toEqual([])
    expect((await h.store.getBuild(slug))?.lease?.holder).toBe('runner-live')
    await h.store.releaseLease(slug, 'runner-live')

    const failed = await h.dispatcher.tick()
    expect(failed.janitorFailed).toBe(1)
    expect(failed.janitorDiagnostics[0]).toContain('remote branch deletion')
    expect((await h.store.getBuild(slug))?.lease).toBeUndefined()
    let events = await h.store.getEvents(slug)
    expect(events.some((event) => event.type === 'pr.closed')).toBe(true)
    expect(events.some((event) => event.type === 'workspace.released')).toBe(true)
    expect(events.some((event) => event.type === 'build.completed')).toBe(false)
    expect(h.forge.closePrCalls).toHaveLength(1)
    expect(h.workspaces.releases).toHaveLength(1)

    h.clock.advance(30_000)
    expect(await h.dispatcher.tick()).toEqual({
      ...emptyTickReport(),
      recovered: 1,
      abandoned: 1,
    })
    events = await h.store.getEvents(slug)
    expect(h.forge.closePrCalls).toHaveLength(1)
    expect(h.workspaces.releases).toHaveLength(1)
    expect(h.forge.deleteBranchCalls).toHaveLength(2) // failed side effect is safely retried
    expect(h.tickets.updates).toEqual([
      { id: 'T-checkpoint', patch: { labels: ['keep-me', 'autobuild:aborted'] } },
    ])
    expect(events.at(-1)?.type).toBe('build.janitor-recovered')
  })

  // AUT-527 audit: the parameterized dimension here is how many abort-cleanup
  // saga steps have already settled (checkpoint prefix 0..5). The assertions
  // include execCalls (the local-branch git steps, settled < 4), so the case is
  // sensitive to the remote-vs-local outcome — but only through the default
  // seed (legacy local, no remote marker), which marker-keyed and name-keyed
  // readings of isRemoteWorkspace agree on by construction; the settled count
  // cannot change the marker reading. Marker-over-name precedence for this
  // saga is already pinned in both directions by the AUT-520 cross-cases at
  // the 'abort cleanup follows isRemoteWorkspace' test.each above.
  test.each([0, 1, 2, 3, 4, 5])(
    'a crash after cleanup checkpoint prefix %i resumes only the remaining external effects',
    async (settled) => {
      const ticketId = `T-prefix-${settled}`
      const h = harness({
        tickets: [
          readyTicket(ticketId, {
            labels: ['keep', 'autobuild:aborted'],
            state: 'In Progress',
          }),
        ],
      })
      const slug = await seedBuild(h, {
        slug: `checkpoint-prefix-${settled}`,
        ticketId,
        pr: PR,
      })
      h.forge.setPrState(PR.number, { state: 'open', mergeable: true })
      await h.store.append(slug, { actor: KERNEL, type: 'build.aborted', payload: {} })
      if (settled >= 1) {
        await h.store.append(slug, { actor: DISPATCHER, type: 'pr.closed', payload: {} })
      }
      if (settled >= 2) {
        await h.store.append(slug, { actor: DISPATCHER, type: 'workspace.released', payload: {} })
      }
      if (settled >= 3) {
        await h.store.append(slug, {
          actor: DISPATCHER,
          type: 'abort.remote-branch-deleted',
          payload: { branch: `ab/${slug}` },
        })
      }
      if (settled >= 4) {
        await h.store.append(slug, {
          actor: DISPATCHER,
          type: 'abort.local-branch-deleted',
          payload: { branch: `ab/${slug}` },
        })
      }
      if (settled >= 5) {
        await h.store.append(slug, {
          actor: DISPATCHER,
          type: 'abort.ticket-returned',
          payload: {
            ticket: { source: 'fake', id: ticketId, title: slug },
            state: 'Triage',
            label: 'autobuild:aborted',
          },
        })
      }

      expect(await h.dispatcher.tick()).toEqual({ ...emptyTickReport(), abandoned: 1 })
      expect(h.forge.closePrCalls).toHaveLength(settled >= 1 ? 0 : 1)
      expect(h.workspaces.releases).toHaveLength(settled >= 2 ? 0 : 1)
      expect(h.forge.deleteBranchCalls).toHaveLength(settled >= 3 ? 0 : 1)
      expect(h.execCalls).toHaveLength(settled >= 4 ? 0 : 2)
      expect(h.tickets.updates).toEqual([]) // marker was already present
      expect(h.tickets.transitions).toHaveLength(settled >= 5 ? 0 : 1)
      expect((await h.store.getEvents(slug)).at(-1)?.type).toBe('build.completed')
    },
  )

  // AUT-527 audit: the parameterized dimension here is which Forge capability
  // is absent (closePr / deleteBranch). The assertions (janitorFailed, the
  // diagnostic, absence of build.completed) are insensitive to the
  // remote-vs-local outcome, and every case runs on the default seed (legacy
  // local, no remote marker), so marker-keyed and name-keyed readings of
  // isRemoteWorkspace agree by construction. Marker-over-name precedence for
  // the abort-cleanup saga is pinned by the AUT-520 cross-cases at the
  // 'abort cleanup follows isRemoteWorkspace' test.each above.
  test.each(['closePr', 'deleteBranch'] as const)(
    'missing Forge %s capability leaves cleanup pending with an actionable diagnostic',
    async (capability) => {
      const forge = new FakeForge()
      Object.defineProperty(forge, capability, { value: undefined })
      const h = harness({ forge })
      const slug = await seedBuild(h, {
        slug: `missing-${capability.toLowerCase()}`,
        ...(capability === 'closePr' ? { pr: PR } : {}),
      })
      if (capability === 'closePr') {
        forge.setPrState(PR.number, { state: 'open', mergeable: true })
      }
      await h.store.append(slug, { actor: KERNEL, type: 'build.aborted', payload: {} })

      const report = await h.dispatcher.tick()
      expect(report.janitorFailed).toBe(1)
      expect(report.janitorDiagnostics[0]).toContain(`does not implement ${capability}`)
      expect(report.janitorDiagnostics[0]).toContain('retry on next dispatcher tick')
      expect(
        (await h.store.getEvents(slug)).some((event) => event.type === 'build.completed'),
      ).toBe(false)
    },
  )

  test('aborted build: a ticket-source outage leaves the Triage handback retryable (§3.3)', async () => {
    // Regression: build.completed used to land BEFORE the ticket transition,
    // so a crash/outage between the two reduced to status 'done' and the
    // janitor skipped the build forever — the aborted ticket silently never
    // returned to Triage (D1). Ticket ops must precede the terminal event,
    // exactly as the merged/closed paths order them.
    const h = harness({
      tickets: [readyTicket('T-1', { labels: [], state: 'In Progress' })],
    })
    const slug = await seedBuild(h, { ticketId: 'T-1' })
    await h.store.append(slug, { actor: KERNEL, type: 'build.aborted', payload: {} })

    const realTransition = h.tickets.transition.bind(h.tickets)
    let outage = true
    h.tickets.transition = async (id, state) => {
      if (outage) {
        outage = false
        throw new Error('ticket source outage')
      }
      return realTransition(id, state)
    }

    expect(await h.dispatcher.tick()).toEqual({
      ...emptyTickReport(),
      janitorFailed: 1,
      janitorDiagnostics: [
        `build ${slug}: janitor failed — abort cleanup ticket handback failed for fake ticket T-1; remaining cleanup will retry on next dispatcher tick — ticket source outage`,
      ],
    })
    // The terminal event did NOT land: the build still reduces to 'aborted',
    // so the next tick re-runs the whole cleanup (workspace release is
    // log-deduped) instead of stranding the ticket.
    const types = (await h.store.getEvents(slug)).map((e) => e.type)
    expect(types).not.toContain('build.completed')
    expect(h.tickets.transitions).toEqual([])

    h.clock.advance(30_000)
    expect(await h.dispatcher.tick()).toEqual({ ...emptyTickReport(), abandoned: 1 })
    expect(h.tickets.transitions).toEqual([{ id: 'T-1', state: 'Triage' }])
    // The first tick already applied the idempotent label union before the
    // transition failed; retry reads it back and does not replace labels again.
    expect(h.tickets.updates).toEqual([{ id: 'T-1', patch: { labels: ['autobuild:aborted'] } }])
    expect(h.tickets.comments).toEqual([
      { id: 'T-1', body: `build ${slug} aborted — returned to Triage` },
    ])
    const events = await h.store.getEvents(slug)
    expect(events.at(-1)?.type).toBe('build.janitor-recovered')
    expect(events.findLast((e) => e.type === 'build.completed')?.payload).toEqual({
      outcome: 'abandoned',
    })
    expect(h.workspaces.releases).toHaveLength(1) // released once, tick 1
  })

  test('hosted PR attachment copies are reclaimed after merged, closed, and abandoned completion facts', async () => {
    for (const scenario of ['merged', 'closed', 'abandoned'] as const) {
      const h = harness({ prAttachments: true })
      const slug = await seedBuild(h, {
        slug: `cleanup-${scenario}`,
        ...(scenario !== 'abandoned' ? { pr: PR } : {}),
      })
      const hosted = await seedHostedPrAttachment(h, slug)
      if (scenario === 'merged') {
        h.forge.setPrState(1, { state: 'merged', sha: 'squash-cleanup' })
      } else if (scenario === 'closed') {
        h.forge.setPrState(1, { state: 'closed' })
      } else {
        await h.store.append(slug, {
          actor: KERNEL,
          type: 'build.aborted',
          payload: {},
        })
      }

      const report = await h.dispatcher.tick()
      expect(report).toEqual({
        ...emptyTickReport(),
        ...(scenario === 'merged'
          ? { merged: 1 }
          : scenario === 'closed'
            ? { closed: 1 }
            : { abandoned: 1 }),
      })
      const events = await h.store.getEvents(slug)
      const completed = events.find((event) => event.type === 'build.completed')!
      const reclaimed = events.find((event) => event.type === 'pr-attachment.reclaimed')!
      expect(reclaimed.seq).toBeGreaterThan(completed.seq)
      expect(reclaimed.payload).toEqual({ hostedSeq: hosted.seq })
      expect(h.forge.prAttachmentReclaims).toEqual([
        {
          workspacePath: REPO,
          asset: hosted.payload.asset,
        },
      ])
      expect(reduceBuild(events).status).toBe('done')
    }
  })

  test.each(['merged', 'closed'] as const)(
    'a %s replacement PR retries reclamation without repeating completion',
    async (outcome) => {
      const h = harness({ prAttachments: true })
      const slug = await seedBuild(h, { slug: `replacement-${outcome}`, pr: PR })
      await seedHostedPrAttachment(h, slug)
      await h.store.append(slug, {
        actor: KERNEL,
        type: 'landing.native-applied',
        payload: { enabled: false, operation: 'replacement' },
      })
      h.forge.setPrState(
        1,
        outcome === 'merged' ? { state: 'merged', sha: 'landed' } : { state: 'closed' },
      )
      h.forge.failNextPrAttachmentReclaim('temporary delete outage')
      await h.dispatcher.tick()
      const transitions = [...h.tickets.transitions]
      const comments = [...h.tickets.comments]
      expect(
        (await h.store.getEvents(slug)).filter((e) => e.type === 'build.completed'),
      ).toHaveLength(1)
      expect(await h.dispatcher.tick()).toEqual(emptyTickReport())
      expect(await h.dispatcher.tick()).toEqual(emptyTickReport())
      const events = await h.store.getEvents(slug)
      expect(events.filter((e) => e.type === 'build.completed')).toHaveLength(1)
      expect(events.filter((e) => e.type === 'pr-attachment.reclaimed')).toHaveLength(1)
      expect(h.forge.prAttachmentReclaims).toHaveLength(2)
      expect(h.tickets.transitions).toEqual(transitions)
      expect(h.tickets.comments).toEqual(comments)
    },
  )

  test('pending attachment reclamation waits through cooldown without failure receipts', async () => {
    const h = harness({ prAttachments: true })
    const slug = await seedBuild(h, { slug: 'cleanup-cooldown', workspace: false })
    await seedHostedPrAttachment(h, slug)
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'build.completed',
      payload: { outcome: 'abandoned' },
    })
    await h.store.ensureRepo(REPO)
    await h.store.appendRepo(REPO, {
      actor: DISPATCHER,
      type: 'dispatcher.forge-degraded',
      payload: {
        forge: h.forge.name,
        message: 'limit',
        resetAt: new Date(h.clock().getTime() + 60_000).toISOString(),
        firstFailureAt: h.clock().toISOString(),
      },
    })
    for (let tick = 0; tick < 3; tick++) await h.dispatcher.tick()
    expect(h.forge.prAttachmentReclaims).toHaveLength(0)
    const events = await h.store.getEvents(slug)
    expect(
      events.filter(
        (e) =>
          e.type === 'pr-attachment.reclaim-failed' || e.type === 'build.janitor-attempt-failed',
      ),
    ).toEqual([])
    h.clock.advance(60_000)
    await h.dispatcher.tick()
    expect(h.forge.prAttachmentReclaims).toHaveLength(1)
    expect(
      (await h.store.getEvents(slug)).filter((e) => e.type === 'pr-attachment.reclaimed'),
    ).toHaveLength(1)
  })

  test('a done build retries transient reclamation, records attempts, and becomes idempotent', async () => {
    const h = harness({ prAttachments: true })
    const slug = await seedBuild(h, {
      slug: 'cleanup-retry',
      workspace: false,
    })
    const hosted = await seedHostedPrAttachment(h, slug)
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'build.completed',
      payload: { outcome: 'abandoned' },
    })
    h.forge.failNextPrAttachmentReclaim('temporary delete outage')

    expect(await h.dispatcher.tick()).toEqual(emptyTickReport())
    let events = await h.store.getEvents(slug)
    const failed = events.find((event) => event.type === 'pr-attachment.reclaim-failed')
    expect(failed?.payload).toEqual({
      hostedSeq: hosted.seq,
      attempt: 1,
      error: 'temporary delete outage',
    })
    expect(reduceBuild(events).status).toBe('done')

    expect(await h.dispatcher.tick()).toEqual(emptyTickReport())
    events = await h.store.getEvents(slug)
    expect(events.filter((event) => event.type === 'pr-attachment.reclaimed')).toHaveLength(1)
    expect(h.forge.prAttachmentReclaims).toHaveLength(2)

    expect(await h.dispatcher.tick()).toEqual(emptyTickReport())
    expect(h.forge.prAttachmentReclaims).toHaveLength(2)
  })
})

// ── Dispatch-command startup resume (§2.2, §15.6-C) ─────────────────────────

describe('durable forge failure scheduling', () => {
  test('janitor backoff and attention survive dispatcher reconstruction and quiet polls', async () => {
    const h = harness()
    const slug = await seedAwaitingPr(h)
    let calls = 0
    let failing = true
    const poll = h.forge.getPrState.bind(h.forge)
    h.forge.setPrState(1, { state: 'open', mergeable: null })
    h.forge.getPrState = async (...args) => {
      calls++
      if (failing) throw new Error(`provider unavailable ${calls}`)
      return poll(...args)
    }
    let dispatcher = h.dispatcher
    for (const delay of [30, 60, 120, 240, 300, 300]) {
      expect((await dispatcher.tick({ acceptNewWork: false })).janitorFailed).toBe(1)
      const state = reduceBuild(await h.store.getEvents(slug))
      expect(Date.parse(state.janitor!.nextAttemptAt) - h.clock().getTime()).toBe(delay * 1000)
      const events = await h.store.getEvents(slug)
      const count = calls
      await dispatcher.tick({ acceptNewWork: false })
      expect(calls).toBe(count)
      expect(await h.store.getEvents(slug)).toEqual(events)
      const restarted = harness({ store: h.store, forge: h.forge, wrapTickets: () => h.tickets })
      restarted.clock.set(h.clock().toISOString())
      await restarted.dispatcher.tick({ acceptNewWork: false })
      expect(calls).toBe(count)
      h.clock.advance(delay * 1000)
      restarted.clock.set(h.clock().toISOString())
      dispatcher = restarted.dispatcher
    }
    expect(
      (await h.store.getEvents(slug)).filter((e) => e.type === 'build.janitor-failing'),
    ).toHaveLength(1)
    failing = false
    await dispatcher.tick({ acceptNewWork: false })
    expect(reduceBuild(await h.store.getEvents(slug)).janitor).toBeUndefined()
  })

  test('a limit prevents sibling forge calls and survives restart while cleanup without forge continues', async () => {
    const h = harness()
    const first = await seedAwaitingPr(h, 'a-first')
    const second = await seedAwaitingPr(h, 'b-second')
    await h.tickets.create(
      { title: 'cleanup', body: CONFORMING_BODY, labels: [] },
      { requestedId: 'T-z-cleanup' },
    )
    const cleanup = await seedBuild(h, { slug: 'z-cleanup', ticketId: 'T-z-cleanup' })
    await h.store.append(cleanup, { actor: KERNEL, type: 'build.aborted', payload: {} })
    let calls = 0
    const resetAt = new Date(h.clock().getTime() + 60_000).toISOString()
    h.forge.getPrState = async () => {
      calls++
      throw {
        forgeFailure: 'autobuild.forge-failure.v1',
        message: 'secondary limit',
        details: { kind: 'rate-limited', resetAt },
      }
    }
    const report = await h.dispatcher.tick({ acceptNewWork: false })
    expect(calls).toBe(1)
    expect(report.janitorFailed, report.janitorDiagnostics.join('\n')).toBe(0)
    expect(reduceBuild(await h.store.getEvents(first)).janitor).toBeUndefined()
    expect(
      (await h.store.getEvents(first)).some((e) => e.type === 'build.janitor-attempt-failed'),
    ).toBe(false)
    expect(
      (await h.store.getRepoEvents(REPO)).some((e) => e.type === 'dispatcher.forge-degraded'),
    ).toBe(true)
    expect(reduceBuild(await h.store.getEvents(second)).janitor).toBeUndefined()
    expect((await h.store.getEvents(cleanup)).some((e) => e.type === 'workspace.released')).toBe(
      true,
    )
    const restarted = harness({ store: h.store, forge: h.forge, wrapTickets: () => h.tickets })
    await restarted.dispatcher.tick({ acceptNewWork: false })
    expect(calls).toBe(1)
    expect(reduceBuild(await h.store.getEvents(second)).janitor).toBeUndefined()
  })

  const rateLimit = (resetAt: string) => ({
    forgeFailure: 'autobuild.forge-failure.v1',
    message: 'secondary limit',
    details: { kind: 'rate-limited', resetAt },
  })
  const ofType = async (h: ReturnType<typeof harness>, slug: string, type: string) =>
    (await h.store.getEvents(slug)).filter((e) => e.type === type)

  test('a first classified rate limit defers like cooldown, then a genuine post-reset failure starts a fresh episode', async () => {
    const h = harness()
    const slug = await seedAwaitingPr(h)
    let calls = 0
    // Longer than the default 600-second attention threshold.
    const resetAt = new Date(h.clock().getTime() + 15 * 60_000).toISOString()
    let failure: unknown = rateLimit(resetAt)
    h.forge.getPrState = async () => {
      calls++
      throw failure
    }
    const limited = await h.dispatcher.tick({ acceptNewWork: false })
    expect(calls).toBe(1)
    expect(limited.janitorFailed, limited.janitorDiagnostics.join('\n')).toBe(0)
    expect(await ofType(h, slug, 'build.janitor-attempt-failed')).toEqual([])
    expect(await ofType(h, slug, 'build.janitor-failing')).toEqual([])
    expect(reduceBuild(await h.store.getEvents(slug)).janitor).toBeUndefined()
    const degraded = (await h.store.getRepoEvents(REPO)).filter(
      (e) => e.type === 'dispatcher.forge-degraded',
    )
    expect(degraded).toHaveLength(1)
    expect((degraded[0]!.payload as { resetAt: string }).resetAt).toBe(resetAt)

    const events = await h.store.getEvents(slug)
    for (let tick = 0; tick < 4; tick++) {
      h.clock.advance(3 * 60_000)
      expect((await h.dispatcher.tick({ acceptNewWork: false })).janitorFailed).toBe(0)
    }
    expect(calls).toBe(1)
    expect(await h.store.getEvents(slug)).toEqual(events)

    h.clock.set(new Date(Date.parse(resetAt) + 1000).toISOString())
    failure = new Error('provider unavailable')
    const postReset = h.clock().toISOString()
    expect((await h.dispatcher.tick({ acceptNewWork: false })).janitorFailed).toBe(1)
    const attempts = await ofType(h, slug, 'build.janitor-attempt-failed')
    expect(attempts).toHaveLength(1)
    expect(attempts[0]!.payload).toMatchObject({ attempt: 1, firstFailureAt: postReset })
    expect(Date.parse((attempts[0]!.payload as { nextAttemptAt: string }).nextAttemptAt)).toBe(
      h.clock().getTime() + 30_000,
    )
    expect(await ofType(h, slug, 'build.janitor-failing')).toEqual([])
    expect(
      (await h.store.getRepoEvents(REPO)).some((e) => e.type === 'dispatcher.forge-degraded'),
    ).toBe(true)

    // Genuine failures still back off and raise attention after the threshold.
    for (;;) {
      const state = reduceBuild(await h.store.getEvents(slug))
      h.clock.set(state.janitor!.nextAttemptAt)
      const crossed = h.clock().getTime() - Date.parse(postReset) >= 600_000
      expect((await h.dispatcher.tick({ acceptNewWork: false })).janitorFailed).toBe(1)
      expect(await ofType(h, slug, 'build.janitor-failing')).toHaveLength(crossed ? 1 : 0)
      if (crossed) break
    }
  })

  test('successful recovery after a rate limit leaves no janitor episode', async () => {
    const h = harness()
    const slug = await seedAwaitingPr(h)
    const resetAt = new Date(h.clock().getTime() + 15 * 60_000).toISOString()
    const poll = h.forge.getPrState.bind(h.forge)
    h.forge.setPrState(1, { state: 'open', mergeable: null })
    let limited = true
    let calls = 0
    h.forge.getPrState = async (...args) => {
      calls++
      if (limited) throw rateLimit(resetAt)
      return poll(...args)
    }
    expect((await h.dispatcher.tick({ acceptNewWork: false })).janitorFailed).toBe(0)
    h.clock.advance(60_000)
    expect((await h.dispatcher.tick({ acceptNewWork: false })).janitorFailed).toBe(0)
    expect(calls).toBe(1)
    h.clock.set(new Date(Date.parse(resetAt) + 1000).toISOString())
    limited = false
    expect((await h.dispatcher.tick({ acceptNewWork: false })).janitorFailed).toBe(0)
    expect(calls).toBe(2)
    expect(
      (await h.store.getRepoEvents(REPO)).some((e) => e.type === 'dispatcher.forge-recovered'),
    ).toBe(true)
    for (const type of [
      'build.janitor-attempt-failed',
      'build.janitor-failing',
      'build.janitor-recovered',
    ])
      expect(await ofType(h, slug, type)).toEqual([])
    expect(reduceBuild(await h.store.getEvents(slug)).janitor).toBeUndefined()
  })

  test('a rate limit during an existing genuine episode preserves the episode unchanged', async () => {
    const h = harness()
    const slug = await seedAwaitingPr(h)
    let failure: unknown = new Error('provider unavailable')
    h.forge.getPrState = async () => {
      throw failure
    }
    expect((await h.dispatcher.tick({ acceptNewWork: false })).janitorFailed).toBe(1)
    const episode = reduceBuild(await h.store.getEvents(slug)).janitor!
    expect(episode.attempt).toBe(1)
    h.clock.set(episode.nextAttemptAt)
    failure = rateLimit(new Date(h.clock().getTime() + 15 * 60_000).toISOString())
    expect((await h.dispatcher.tick({ acceptNewWork: false })).janitorFailed).toBe(0)
    expect(await ofType(h, slug, 'build.janitor-attempt-failed')).toHaveLength(1)
    expect(await ofType(h, slug, 'build.janitor-recovered')).toEqual([])
    const after = reduceBuild(await h.store.getEvents(slug)).janitor!
    expect(after.attempt).toBe(1)
    expect(after.firstFailureAt).toBe(episode.firstFailureAt)
  })

  /** Fail every due attempt until one escalates; returns the escalating tick's time. */
  async function failUntilEscalated(h: ReturnType<typeof harness>, slug: string) {
    for (let n = 0; n < 40; n++) {
      expect((await h.dispatcher.tick({ acceptNewWork: false })).janitorFailed).toBe(1)
      if ((await ofType(h, slug, 'build.janitor-escalated')).length) return
      h.clock.set(reduceBuild(await h.store.getEvents(slug)).janitor!.nextAttemptAt)
    }
    throw new Error('janitor never escalated')
  }

  test('an episode past the escalation limit raises one escalation, keeps retrying and closes on recovery', async () => {
    const h = harness()
    const slug = await seedAwaitingPr(h)
    const poll = h.forge.getPrState.bind(h.forge)
    h.forge.setPrState(1, { state: 'open', mergeable: null })
    let failing = true
    let calls = 0
    h.forge.getPrState = async (...args) => {
      calls++
      if (failing) throw new Error(`provider unavailable\nattempt ${calls}`)
      return poll(...args)
    }
    const start = h.clock().getTime()
    await failUntilEscalated(h, slug)
    expect(h.clock().getTime() - start).toBe(3_750_000)
    const [raised] = await ofType(h, slug, 'build.janitor-escalated')
    const firstFailureAt = new Date(start).toISOString()
    expect(raised!.payload).toMatchObject({
      id: `janitor:${firstFailureAt}`,
      operation: 'PR check',
      attempt: 16,
      firstFailureAt,
    })
    expect((raised!.payload as { question: string }).question).toContain(
      'Last error: provider unavailable attempt',
    )
    let state = reduceBuild(await h.store.getEvents(slug))
    expect(state.status).toBe('blocked')
    expect(state.openEscalations.map((e) => e.id)).toEqual([`janitor:${firstFailureAt}`])

    // Retries continue at the cap underneath the open escalation.
    for (let n = 0; n < 3; n++) {
      h.clock.set(state.janitor!.nextAttemptAt)
      const count = calls
      expect((await h.dispatcher.tick({ acceptNewWork: false })).janitorFailed).toBe(1)
      expect(calls).toBeGreaterThan(count)
      state = reduceBuild(await h.store.getEvents(slug))
      expect(Date.parse(state.janitor!.nextAttemptAt) - h.clock().getTime()).toBe(300_000)
    }
    expect(await ofType(h, slug, 'build.janitor-escalated')).toHaveLength(1)
    expect(await ofType(h, slug, 'build.janitor-failing')).toHaveLength(1)

    failing = false
    h.clock.set(state.janitor!.nextAttemptAt)
    expect((await h.dispatcher.tick({ acceptNewWork: false })).janitorFailed).toBe(0)
    state = reduceBuild(await h.store.getEvents(slug))
    expect(state.janitor).toBeUndefined()
    expect(state.openEscalations).toEqual([])
    expect(state.status).not.toBe('blocked')
    expect(await ofType(h, slug, 'escalation.answered')).toEqual([])
  })

  test('an abort closes the janitor escalation and a failing cleanup escalates afresh (#1387)', async () => {
    const h = harness()
    const slug = await seedAwaitingPr(h)
    h.forge.setPrState(1, { state: 'open', mergeable: null })
    h.forge.getPrState = async () => {
      throw new Error('provider unavailable')
    }
    await failUntilEscalated(h, slug)
    const before = reduceBuild(await h.store.getEvents(slug))
    expect(before.status).toBe('blocked')
    const closed = before.janitor!.escalation!

    await controlBuild({ store: h.store, repo: REPO, slug, user: 'op', action: { kind: 'abort' } })
    const closePr = h.forge.closePr!.bind(h.forge)
    let failing = true
    h.forge.closePr = async (...args) => {
      if (failing) throw new Error('close unavailable')
      return closePr(...args)
    }
    // The dispatcher acknowledges the abort and its cleanup fails in one tick.
    expect((await h.dispatcher.tick({ acceptNewWork: false })).janitorFailed).toBe(1)
    let state = reduceBuild(await h.store.getEvents(slug))
    expect(state.status).toBe('aborted')
    expect(state.openEscalations).toEqual([])
    expect(state.janitor).toMatchObject({ attempt: 1, firstFailureAt: h.clock().toISOString() })

    // Until abort cleanup's own episode escalates.
    while ((await ofType(h, slug, 'build.janitor-escalated')).length < 2) {
      h.clock.set(reduceBuild(await h.store.getEvents(slug)).janitor!.nextAttemptAt)
      expect((await h.dispatcher.tick({ acceptNewWork: false })).janitorFailed).toBe(1)
    }
    const raised = (await ofType(h, slug, 'build.janitor-escalated')).map(
      (event) => event.payload as { id: string; operation: string },
    )
    expect(raised).toHaveLength(2)
    expect(raised[1]!.id).not.toBe(closed)
    expect(raised[1]!.operation).toBe('abort cleanup')
    state = reduceBuild(await h.store.getEvents(slug))
    expect(state.openEscalations.map((e) => e.id)).toEqual([raised[1]!.id])

    failing = false
    h.clock.set(state.janitor!.nextAttemptAt)
    expect((await h.dispatcher.tick({ acceptNewWork: false })).janitorFailed).toBe(0)
    state = reduceBuild(await h.store.getEvents(slug))
    expect(state.outcome).toBe('abandoned')
    expect(state.openEscalations).toEqual([])
    expect(await ofType(h, slug, 'build.janitor-recovered')).toHaveLength(1)
    expect(await ofType(h, slug, 'escalation.answered')).toEqual([])
  })

  test('a bare retry answer attempts on the next tick without waiting out backoff', async () => {
    const h = harness()
    const slug = await seedAwaitingPr(h)
    let calls = 0
    h.forge.getPrState = async () => {
      calls++
      throw new Error('provider unavailable')
    }
    await failUntilEscalated(h, slug)
    const pending = reduceBuild(await h.store.getEvents(slug)).janitor!
    h.clock.advance(1000)
    const count = calls
    await h.dispatcher.tick({ acceptNewWork: false })
    expect(calls).toBe(count)

    await controlBuild({
      store: h.store,
      repo: REPO,
      slug,
      user: 'operator',
      action: { kind: 'answer' },
    })
    const answered = reduceBuild(await h.store.getEvents(slug))
    expect(answered.answeredEscalations.at(-1)).toMatchObject({
      janitor: true,
      resolution: 'retry',
    })
    expect(answered.janitor?.retryRequested).toBe(true)
    expect(h.clock().getTime()).toBeLessThan(Date.parse(pending.nextAttemptAt))
    expect((await h.dispatcher.tick({ acceptNewWork: false })).janitorFailed).toBe(1)
    expect(calls).toBe(count + 1)
    const after = reduceBuild(await h.store.getEvents(slug))
    expect(after.janitor).toMatchObject({
      attempt: pending.attempt + 1,
      escalation: pending.escalation,
    })
    expect(after.janitor?.retryRequested).toBeUndefined()
    // Answered within the episode: no second escalation, and backoff resumes.
    expect(await ofType(h, slug, 'build.janitor-escalated')).toHaveLength(1)
    const count2 = calls
    h.clock.advance(1000)
    await h.dispatcher.tick({ acceptNewWork: false })
    expect(calls).toBe(count2)
  })

  test('a queued discard whose cleanup keeps failing still runs it while escalated', async () => {
    const h = harness({ tickets: [readyTicket('T-recover')] })
    const slug = 'discard-failing'
    await seedInterrupted(h, slug)
    await h.store.append(slug, {
      actor: humanActor('operator'),
      type: 'build.discard-requested',
      payload: {},
    })
    const transition = h.tickets.transition.bind(h.tickets)
    let failing = true
    let calls = 0
    h.tickets.transition = async (...args) => {
      calls++
      if (failing) throw new Error('ticket source unavailable')
      return transition(...args)
    }
    await failUntilEscalated(h, slug)
    const escalated = reduceBuild(await h.store.getEvents(slug))
    expect(escalated.status).toBe('blocked')
    expect(escalated.statusWithoutJanitorEscalation).toBe('queued')
    expect((await ofType(h, slug, 'build.janitor-escalated'))[0]!.payload).toMatchObject({
      operation: 'discard cleanup',
    })
    // The janitor's own escalation does not skip the failing cleanup.
    h.clock.set(escalated.janitor!.nextAttemptAt)
    const count = calls
    expect((await h.dispatcher.tick({ acceptNewWork: false })).janitorFailed).toBe(1)
    expect(calls).toBeGreaterThan(count)
    expect(await ofType(h, slug, 'build.janitor-recovered')).toEqual([])
    failing = false
    h.clock.set(reduceBuild(await h.store.getEvents(slug)).janitor!.nextAttemptAt)
    await h.dispatcher.tick({ acceptNewWork: false })
    const done = reduceBuild(await h.store.getEvents(slug))
    expect(done.openEscalations).toEqual([])
    expect(done.outcome).toBe('discarded')
  })

  test('a node without a PR blocked only by its janitor escalation still runs its failing cascade', async () => {
    const h = harness({ tickets: [readyTicket('N', { kind: 'node' })] })
    const slug = 'empty-node'
    const ticket = { source: 'fake', id: 'N' }
    await h.store.createBuild({
      slug,
      repo: REPO,
      branch: `ab-node/${slug}`,
      ticket,
      created: {
        actor: DISPATCHER,
        type: 'build.created',
        payload: { ticket, repo: REPO, baseBranch: 'main', kind: 'node' },
      },
    })
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'node.opened',
      payload: { sha: BASE_SHA },
    })
    let compares = 0
    h.forge.compareBranches = async () => {
      compares++
      throw new Error('comparison unavailable')
    }
    await failUntilEscalated(h, slug)
    expect((await ofType(h, slug, 'build.janitor-escalated'))[0]!.payload).toMatchObject({
      operation: 'node cascade',
    })
    let state = reduceBuild(await h.store.getEvents(slug))
    expect(state.status).toBe('blocked')
    expect(state.statusWithoutJanitorEscalation).toBe('collecting')
    h.clock.set(state.janitor!.nextAttemptAt)
    let count = compares
    expect((await h.dispatcher.tick({ acceptNewWork: false })).janitorFailed).toBe(1)
    expect(compares).toBeGreaterThan(count)
    expect(await ofType(h, slug, 'build.janitor-recovered')).toEqual([])

    // An ordinary escalation still gates the node exactly as before.
    await h.store.append(slug, {
      actor: KERNEL,
      type: 'escalation.raised',
      payload: {
        id: 'esc-human',
        phase: 'setup',
        source: 'policy',
        policyCause: 'setup-failure-limit',
        question: 'decide',
      },
    })
    state = reduceBuild(await h.store.getEvents(slug))
    expect(state.statusWithoutJanitorEscalation).toBe('blocked')
    h.clock.set(state.janitor!.nextAttemptAt)
    count = compares
    await h.dispatcher.tick({ acceptNewWork: false })
    expect(compares).toBe(count)
  })

  test('a build that only waits out forge cooldowns past the limit never escalates', async () => {
    const h = harness()
    const slug = await seedAwaitingPr(h)
    let calls = 0
    h.forge.getPrState = async () => {
      calls++
      throw rateLimit(new Date(h.clock().getTime() + 15 * 60_000).toISOString())
    }
    for (let elapsed = 0; elapsed <= 2 * 3600; elapsed += 300) {
      expect((await h.dispatcher.tick({ acceptNewWork: false })).janitorFailed).toBe(0)
      h.clock.advance(300_000)
    }
    expect(calls).toBeGreaterThan(1)
    for (const type of [
      'build.janitor-attempt-failed',
      'build.janitor-failing',
      'build.janitor-escalated',
    ])
      expect(await ofType(h, slug, type)).toEqual([])
    expect(reduceBuild(await h.store.getEvents(slug)).openEscalations).toEqual([])
  })
})

describe('Dispatcher startup resume', () => {
  test('attempts every actionable current build even while its old lease is healthy', async () => {
    const h = harness()
    const slug = await seedBuild(h)
    await h.store.claimLease(slug, 'old-runner', 60_000)

    const report = await h.dispatcher.tick({ resumeCurrent: true })

    expect(report).toEqual({ ...emptyTickReport(), resumed: 1 })
    expect(h.launches).toEqual([slug])
  })

  test('does not count a startup or sweep request suppressed by a known active runner', async () => {
    const h = harness({ launchResult: 'already-active' })
    const slug = await seedBuild(h)
    await h.store.claimLease(slug, 'runner-1', 1000)
    h.clock.advance(2000)

    // Startup owns this tick's launch attempt, so its per-tick slug set also
    // prevents the stale-lease stage from asking twice.
    expect(await h.dispatcher.tick({ resumeCurrent: true })).toEqual(emptyTickReport())
    // A later stale-lease poll asks again, but the launcher still knows the
    // process-local run is live. Neither no-op is observable as resumed/swept.
    expect(await h.dispatcher.tick()).toEqual(emptyTickReport())
    expect(h.launches).toEqual([slug, slug])
  })

  test('repeated startup passes preserve every policy escalation cause and report the parked build', async () => {
    const h = harness()
    const slug = await seedBuild(h, { slug: 'policy-blocked' })
    const escalations = [
      {
        id: 'esc_phase_attempt',
        phase: 'plan',
        round: 1,
        policyCause: 'phase-attempt-limit',
      },
      {
        id: 'esc_non_retryable',
        phase: 'implement',
        round: 1,
        policyCause: 'non-retryable-phase-failure',
      },
      {
        id: 'esc_review_round',
        phase: 'plan-review',
        round: 6,
        policyCause: 'review-round-limit',
      },
      {
        id: 'esc_verify',
        phase: 'verify:unit',
        policyCause: 'verify-failure-limit',
      },
      {
        id: 'esc_reconcile',
        phase: 'reconcile',
        policyCause: 'reconcile-no-progress',
      },
      {
        id: 'esc_setup',
        phase: 'setup',
        policyCause: 'setup-failure-limit',
      },
    ] as const
    for (const escalation of escalations) {
      await h.store.append(slug, {
        actor: KERNEL,
        type: 'escalation.raised',
        payload: {
          ...escalation,
          source: 'policy',
          question: `${escalation.policyCause} remains unresolved`,
        },
      })
    }
    const before = await h.store.getEvents(slug)
    const diagnostic = `build ${slug} skipped: open escalations ${escalations
      .map(({ id }) => id)
      .join(', ')}`

    expect(reduceBuild(before).status).toBe('blocked')
    for (let pass = 0; pass < 3; pass += 1) {
      expect(await h.dispatcher.tick({ resumeCurrent: true })).toEqual({
        ...emptyTickReport(),
        blockedDiagnostics: [diagnostic],
      })
      expect(
        (await h.store.getEvents(slug)).filter((e): boolean => e.type !== 'target.distance'),
      ).toEqual(before.filter((e): boolean => e.type !== 'target.distance'))
      expect(
        reduceBuild(await h.store.getEvents(slug)).openEscalations.map(({ id }) => id),
      ).toEqual(escalations.map(({ id }) => id))
    }
    expect(h.launches).toEqual([])
  })

  test('an already-recorded human answer is actionable on startup without another answer', async () => {
    const h = harness()
    const slug = await seedBuild(h)
    await firstRunEnded(h, slug)
    await h.store.append(slug, {
      actor: KERNEL,
      type: 'escalation.raised',
      payload: {
        id: 'esc_policy',
        phase: 'plan',
        round: 1,
        source: 'policy',
        policyCause: 'phase-attempt-limit',
        question: 'plan failed twice',
      },
    })
    await h.store.append(slug, {
      actor: humanActor('operator'),
      type: 'escalation.answered',
      payload: { id: 'esc_policy', answer: 'retry', resolution: 'retry' },
    })
    const before = await h.store.getEvents(slug)

    // The answered build holds no slot: it is admitted as a resume request
    // once this tick has evaluated urgent claims, then launched.
    expect(await reportedSlot(h, slug)).toEqual({ state: 'requested', request: 'resume' })
    expect(await h.dispatcher.tick({ resumeCurrent: true })).toEqual({
      ...emptyTickReport(),
      swept: 1,
    })
    expect(h.launches).toEqual([slug])
    expect(await reportedSlot(h, slug)).toEqual({ state: 'held' })
    const after = (await h.store.getEvents(slug)).filter(
      (e): boolean => e.type !== 'target.distance',
    )
    expect(after.filter((e) => e.type === 'slot.admitted').map((e) => e.payload)).toEqual([
      { request: 'resume' },
    ])
    expect(after.filter((e): boolean => e.type !== 'slot.admitted')).toEqual(
      before.filter((e): boolean => e.type !== 'target.distance'),
    )
  })

  test('startup launches blocked builds with pending pause or resume commands, and never for abort', async () => {
    for (const command of ['abort', 'pause', 'resume'] as const) {
      const h = harness()
      const slug = await seedBuild(h, { slug: `blocked-${command}` })
      await h.store.append(slug, {
        actor: KERNEL,
        type: 'escalation.raised',
        payload: {
          id: `esc_${command}`,
          phase: 'plan',
          source: 'agent',
          question: 'operator command must still be acknowledged',
        },
      })
      if (command === 'resume') {
        await h.store.append(slug, {
          actor: humanActor('operator'),
          type: 'build.pause-requested',
          payload: {},
        })
        await h.store.append(slug, { actor: KERNEL, type: 'build.paused', payload: {} })
      }
      await h.store.append(
        slug,
        command === 'abort'
          ? {
              actor: humanActor('operator'),
              type: 'build.abort-requested',
              payload: { reason: 'stop this build' },
            }
          : command === 'pause'
            ? {
                actor: humanActor('operator'),
                type: 'build.pause-requested',
                payload: {},
              }
            : {
                actor: humanActor('operator'),
                type: 'build.resume-requested',
                payload: {},
              },
      )

      // A blocked build holds no slot, and its acknowledgements need none.
      // The dispatcher acknowledges a blocked build's abort itself and
      // cleans up: no runner is started to hear it.
      expect(await h.dispatcher.tick({ resumeCurrent: true })).toEqual({
        ...emptyTickReport(),
        ...(command === 'abort' ? { abandoned: 1 } : { resumed: 1 }),
      })
      expect(h.launches).toEqual(command === 'abort' ? [] : [slug])
      if (command === 'abort')
        expect(
          (await h.store.getEvents(slug)).find((event) => event.type === 'build.aborted')?.actor,
        ).toEqual(DISPATCHER)
    }
  })

  test('does not override human pauses or agent judgment escalations', async () => {
    const paused = harness()
    await seedBuild(paused, { slug: 'paused' })
    await paused.store.append('paused', { actor: KERNEL, type: 'build.paused', payload: {} })
    expect(await paused.dispatcher.tick({ resumeCurrent: true })).toEqual(emptyTickReport())
    expect(paused.launches).toEqual([])

    const blocked = harness()
    await seedBuild(blocked, { slug: 'blocked' })
    await blocked.store.append('blocked', {
      actor: KERNEL,
      type: 'escalation.raised',
      payload: {
        id: 'esc_agent',
        phase: 'plan',
        source: 'agent',
        question: 'Which compatibility policy should we use?',
      },
    })
    expect(await blocked.dispatcher.tick({ resumeCurrent: true })).toEqual({
      ...emptyTickReport(),
      blockedDiagnostics: ['build blocked skipped: open escalations esc_agent'],
    })
    expect(blocked.launches).toEqual([])
    expect(
      (await blocked.store.getEvents('blocked'))
        .filter((e): boolean => e.type !== 'target.distance')
        .at(-1)?.type,
    ).toBe('escalation.raised')
  })
})

// ── Lease sweep (§15.6-C) ────────────────────────────────────────────────────

describe('Dispatcher lease sweep', () => {
  for (const guard of [
    'paused',
    'blocked',
    'repository-paused',
    'suspended',
    'terminal',
    'none',
    'start-failure',
  ] as const)
    test(`orphan cleanup respects ${guard}`, async () => {
      const h = harness({
        toml: '[policy]\nmaxInfrastructureAttempts = 1\n',
        onLaunch: () => {
          throw new Error('sandbox start failed')
        },
      })
      const slug = await seedAwaitingPr(h)
      await h.store.ensureRepo(REPO)
      if (guard !== 'none')
        await h.store.append(slug, {
          actor: KERNEL,
          type: 'session.started',
          payload: {
            session: 'orphan',
            role: 'verify',
            runner: 'scripted',
            phase: 'verify:e2e',
            round: 1,
          },
        })
      // An ended execution's sessions are settled in place; orphan relaunch,
      // and so its start failure, applies only with no recorded execution.
      if (guard !== 'start-failure') {
        await h.store.append(slug, {
          actor: DISPATCHER,
          type: 'execution.started',
          payload: { provider: 'fake', workspaceRef: 'old', instance: 'old' },
        })
        await h.store.append(slug, {
          actor: DISPATCHER,
          type: 'execution.ended',
          payload: { workspaceRef: 'old', instance: 'old', outcome: 'completed', exitCode: 0 },
        })
      }
      if (guard === 'paused')
        await h.store.append(slug, { actor: KERNEL, type: 'build.paused', payload: {} })
      if (guard === 'blocked')
        await h.store.append(slug, {
          actor: KERNEL,
          type: 'escalation.raised',
          payload: {
            id: 'hold',
            phase: 'verify:e2e',
            source: 'agent',
            question: 'Hold this build',
          },
        })
      if (guard === 'repository-paused')
        await h.store.appendRepo(REPO, {
          actor: humanActor('operator'),
          type: 'dispatcher.pause-set',
          payload: { enabled: true },
        })
      if (guard === 'suspended')
        await h.store.append(slug, {
          actor: KERNEL,
          type: 'session.suspended',
          payload: {
            session: 'orphan',
            phase: 'verify:e2e',
            round: 1,
            cause: 'pause',
            activeMs: 1,
            transcript: { kind: 'transcript', rev: 0 },
          },
        })
      if (guard === 'terminal')
        await h.store.append(slug, {
          actor: DISPATCHER,
          type: 'build.completed',
          payload: { outcome: 'closed-unmerged' },
        })
      if (guard === 'start-failure') {
        // Contained per build: the start failure is durable and the tick
        // still completes.
        const report = await h.dispatcher.tick({ acceptNewWork: false })
        expect(report.janitorDiagnostics).toContainEqual(
          expect.stringContaining('sandbox start failed'),
        )
        const events = await h.store.getEvents(slug)
        expect(events.filter((e) => e.type === 'infrastructure.failed')).toHaveLength(1)
        expect(
          events.some(
            (e) =>
              e.type === 'escalation.raised' &&
              e.payload.policyCause === 'infrastructure-failure-limit',
          ),
        ).toBe(true)
        expect(buildNeedsAttention(events, reduceBuild(events))).toBe(true)
        await h.dispatcher.tick({ acceptNewWork: false })
        expect(
          (await h.store.getEvents(slug)).filter((e) => e.type === 'infrastructure.failed'),
        ).toHaveLength(1)
      } else {
        expect((await h.dispatcher.tick({ acceptNewWork: false })).swept).toBe(0)
      }
      expect(h.launches).toEqual([])
    })

  for (const lease of ['absent', 'expired', 'live'] as const)
    for (const outcome of ['completed', 'relaunch'] as const)
      test(`orphaned parked session after ${outcome} with ${lease} lease is settled in place once`, async () => {
        const toml = '[roles.default]\nruntime = "scripted"\n'
        const h = harness({ toml, opts: { leaseTtlMs: 60_000 } })
        const slug = await seedAwaitingPr(h)
        await h.store.append(slug, {
          actor: KERNEL,
          type: 'session.started',
          payload: {
            session: 'orphan',
            role: 'verify-e2e',
            runner: 'scripted',
            phase: 'verify:e2e',
            round: 1,
          },
        })
        await h.store.append(slug, {
          actor: DISPATCHER,
          type: 'execution.started',
          payload: { provider: 'fake', workspaceRef: 'old', instance: 'old' },
        })
        await h.store.append(slug, {
          actor: DISPATCHER,
          type: 'execution.ended',
          payload: { instance: 'old', workspaceRef: 'old', outcome, exitCode: 0 },
        })
        if (lease !== 'absent') {
          await h.store.claimLease(slug, 'old', lease === 'live' ? 120_000 : 1)
          h.clock.advance(2)
        }
        expect(
          decideNext(await h.store.getEvents(slug), parseConfig(withReadyState(toml))),
        ).toEqual({ kind: 'wait', reason: 'awaiting-pr' })
        // No runner is launched: a live lease leaves the session alone, and
        // otherwise the ended execution's session is ended in place.
        expect((await h.dispatcher.tick({ acceptNewWork: false })).swept).toBe(0)
        expect(h.launches).toEqual([])
        const events = await h.store.getEvents(slug)
        expect(reduceBuild(events).sessions.open).toHaveLength(lease === 'live' ? 1 : 0)
        if (lease !== 'live')
          expect(
            events.filter((e) => e.type === 'session.ended').map((e) => e.payload),
          ).toMatchObject([{ session: 'orphan', outcome: 'reclaimed' }])
        await h.dispatcher.tick({ acceptNewWork: false })
        const restarted = harness({ store: h.store, clock: h.clock, toml })
        await restarted.dispatcher.tick({ acceptNewWork: false })
        expect(restarted.launches).toEqual([])
        expect(h.launches).toEqual([])
        expect(
          (await h.store.getEvents(slug)).filter((e) => e.type === 'session.ended'),
        ).toHaveLength(lease === 'live' ? 0 : 1)
      })

  // Pairwise cover of operation × retry state × command. The sweep derives the
  // retry intent from the operation and skips the publication retry gate
  // whenever a command is pending; only command × exhausted reaches the
  // acknowledged status, so no path combines operation with command kind.
  for (const [operation, exhausted, command] of [
    ['restack', false, 'abort'],
    ['reconcile', true, 'abort'],
    ['restack', true, 'pause'],
    ['reconcile', false, 'pause'],
    ['restack', false, 'resume'],
    ['reconcile', true, 'resume'],
  ] as const)
    test(`${operation} ${exhausted ? 'exhaustion' : 'backoff'} permits ${exhausted && command === 'abort' ? 'the dispatcher' : 'swept runner'} to acknowledge ${command}`, async () => {
      const runnerToml = '[roles.default]\nruntime = "scripted"\n'
      const h = harness({
        toml: runnerToml,
        onLaunch: async (slug, store) => {
          const { BuildRunner } = await import('./build-runner')
          const { ScriptedAgentRunner } = await import('../ports/runner/fake')
          const runner = new BuildRunner({
            store: store.scopeBuild(slug),
            config: parseConfig(withReadyState(runnerToml)),
            runtimes: {
              scripted: {
                runner: new ScriptedAgentRunner({
                  script: async () => {
                    throw new Error('control acknowledgement must not start an agent')
                  },
                }),
                servesModels: [],
              },
            },
            workspacePath: `/ws/ab/${slug}`,
            branch: `ab/${slug}`,
            slug,
            exec: async () => {
              throw new Error('control acknowledgement must not execute Git')
            },
            forge: h.forge,
            ids: sequentialIds(),
            clock: h.clock,
            instance: 'replacement',
            host: 'test',
          })
          expect(await runner.step()).toEqual({ kind: 'acknowledge', command })
        },
      })
      const slug = await seedBuild(h)
      const {
        trigger: _trigger,
        cycle: _cycle,
        observation: _observation,
        message: _message,
        ...rewrite
      } = {
        ...leafTransaction,
        branch: `ab/${slug}`,
      }
      if (operation === 'restack') {
        await h.store.append(slug, {
          actor: KERNEL,
          type: 'restack.prepared',
          payload: { ...leafTransaction, branch: `ab/${slug}` },
        })
        await h.store.append(slug, {
          actor: KERNEL,
          type: 'restack.publish-intended',
          payload: { ...leafTransaction, branch: `ab/${slug}`, headSha: 'e'.repeat(40) },
        })
      } else {
        const transaction = { ...rewrite, attempt: 1 }
        const artifact = { kind: 'reconcile-notes', rev: 0 }
        await h.store.append(slug, {
          actor: KERNEL,
          type: 'reconcile.started',
          payload: { attempt: 1, baseSha: transaction.targetBase },
        })
        await h.store.append(slug, {
          actor: KERNEL,
          type: 'reconcile.prepared',
          payload: transaction,
        })
        await h.store.append(slug, {
          actor: KERNEL,
          type: 'reconcile.publish-intended',
          payload: { ...transaction, headSha: 'e'.repeat(40), conflicted: true, artifact },
        })
        await h.store.append(slug, {
          actor: KERNEL,
          type: 'publication.requested',
          payload: {
            operation,
            branch: transaction.branch,
            sha: 'e'.repeat(40),
            artifact,
            rewrite: { ...transaction, conflicted: true },
          },
        })
      }
      if (command === 'resume')
        await h.store.append(slug, { actor: KERNEL, type: 'build.paused', payload: {} })
      const retry = { operation, rewriteId: rewrite.id, round: 1, anchor: 0, error: 'HTTP 503' }
      if (exhausted)
        await h.store.append(slug, {
          actor: KERNEL,
          type: 'publication.retry-exhausted',
          payload: { ...retry, failure: 7 },
        })
      else
        await h.store.append(slug, {
          actor: KERNEL,
          type: 'publication.retry-scheduled',
          payload: {
            ...retry,
            failure: 1,
            retryAt: new Date(h.clock().getTime() + 300_000).toISOString(),
          },
        })
      await h.store.claimLease(slug, 'old-runner', 1000)
      h.clock.advance(2000)
      expect((await h.dispatcher.tick({ acceptNewWork: false })).swept).toBe(0)
      expect(h.launches).toEqual([])
      await h.store.append(slug, {
        actor: humanActor('operator'),
        type: `build.${command}-requested`,
        payload: {},
      })
      // Exhaustion blocks the build: no runner is attached to hear an abort,
      // so the dispatcher acknowledges it and cleans up without a launch.
      const direct = exhausted && command === 'abort'
      const report = await h.dispatcher.tick({ acceptNewWork: false })
      expect(report.swept).toBe(direct ? 0 : 1)
      expect(h.launches).toEqual(direct ? [] : [slug])
      if (direct) expect(report.abandoned).toBe(1)
      const events = await h.store.getEvents(slug)
      const state = reduceBuild(events)
      expect(state.pendingCommands).toEqual([])
      expect(state.status).toBe(
        direct
          ? 'done'
          : command === 'abort'
            ? 'aborted'
            : command === 'pause'
              ? 'paused'
              : exhausted
                ? 'blocked'
                : 'running',
      )
      expect(
        events.some(
          (event) => event.type === 'escalation.answered' || event.type === 'phase.failed',
        ),
      ).toBe(false)
      expect(
        events.filter(
          (event) =>
            event.type === 'publication.retry-scheduled' ||
            event.type === 'publication.retry-exhausted',
        ),
      ).toHaveLength(1)
    })

  test('orphan recovery with a lost workspace records provisioning failure and exhaustion', async () => {
    const provider: WorkspaceProvider = {
      name: 'remote-test',
      recovery: {
        reap: async () => ({
          outcome: 'confirmed',
          snapshots: { outcome: 'confirmed', deleted: 0 },
        }),
      },
      provision: async () => {
        throw new Error('sandbox provisioning failed')
      },
      release: async () => {},
    }
    const h = harness({
      workspaceProvider: provider,
      toml: '[policy]\nmaxInfrastructureAttempts = 1\nmaxDispatchAttempts = 1\n',
    })
    const slug = await seedAwaitingPr(h)
    await h.store.append(slug, {
      actor: KERNEL,
      type: 'session.started',
      payload: {
        session: 'orphan',
        role: 'verify',
        runner: 'scripted',
        phase: 'verify:e2e',
        round: 1,
      },
    })
    // No recorded execution: an ended one's session would be settled in place.
    await h.store.append(slug, { actor: DISPATCHER, type: 'workspace.released', payload: {} })
    expect((await h.dispatcher.tick({ acceptNewWork: false })).provisioning).toBe(1)
    await h.dispatcher.drainProvisioning()
    const events = await h.store.getEvents(slug)
    expect(
      events.some((e) => e.type === 'infrastructure.failed' && e.payload.operation === 'provision'),
    ).toBe(true)
    expect(
      events.some(
        (e) =>
          e.type === 'escalation.raised' &&
          e.payload.policyCause === 'infrastructure-failure-limit',
      ),
    ).toBe(true)
    expect(buildNeedsAttention(events, reduceBuild(events))).toBe(true)
    expect(h.launches).toEqual([])
  })

  test('a detached replacement launch failure stays under the infrastructure budget without rejecting', async () => {
    const local = new FakeWorkspaceProvider({ root: '/ws', mode: 'logical' })
    const provider: WorkspaceProvider = {
      name: local.name,
      preservation: async () => ({ outcome: 'preserved', heads: [] }),
      recovery: {
        fence: async () => ({ outcome: 'confirmed' }),
        reap: async () => ({
          outcome: 'confirmed',
          snapshots: { outcome: 'confirmed', deleted: 0 },
        }),
      },
      provision: (input) => local.provision(input),
      release: (handle) => local.release(handle),
    }
    let starts = 0
    const h = harness({
      workspaceProvider: provider,
      toml: '[policy]\nmaxInfrastructureAttempts = 1\nmaxDispatchAttempts = 1',
      onLaunch: () => {
        starts++
        throw new Error('sandbox start failed')
      },
    })
    const slug = await seedBuild(h)
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'workspace.released',
      payload: {},
    })
    h.clock.advance(120_000)
    expect((await h.dispatcher.tick({ acceptNewWork: false })).provisioning).toBe(1)
    // Deliberately never drain: that would attach allSettled and hide the
    // detached rejection that used to terminate the real dispatcher process.
    for (let i = 0; i < 100 && h.dispatcher.provisioningInFlight(); i++) {
      await new Promise<void>((resolve) => setImmediate(resolve))
    }
    await new Promise((resolve) => setTimeout(resolve, 0))
    expect(h.dispatcher.provisioningInFlight()).toBe(false)
    expect(starts).toBe(1)
    const events = await h.store.getEvents(slug)
    expect(events.filter((e) => e.type === 'infrastructure.failed')).toHaveLength(1)
    expect(events.filter((e) => e.type === 'dispatch.failed').at(-1)?.payload).toMatchObject({
      stage: 'workspace',
      error: 'sandbox start failed',
    })
    expect(
      events.filter((e) => e.type === 'escalation.raised').map((e) => e.payload.policyCause),
    ).toEqual(['infrastructure-failure-limit'])
    await h.dispatcher.tick({ acceptNewWork: false })
    expect(starts).toBe(1)
  })

  test('a workspace from a retired provider is never handed to the configured remote provider', async () => {
    const operations: string[] = []
    const remote: WorkspaceProvider = {
      name: 'remote-test',
      preservation: async () => ({ outcome: 'preserved', heads: [] }),
      recovery: {
        fence: async () => ({ outcome: 'confirmed' }),
        async reap(handle) {
          operations.push(`reap:${handle.provider}:${handle.ref}`)
          return { outcome: 'confirmed', snapshots: { outcome: 'confirmed', deleted: 1 } }
        },
      },
      async provision(opts) {
        operations.push('provision')
        return {
          provider: 'remote-test',
          ref: 'sandbox-g1',
          path: '/remote/workspace',
          branch: opts.branch,
          base: { source: 'existing', sha: opts.revision ?? BASE_SHA },
        }
      },
      async release(handle) {
        operations.push(`release:${handle.provider}:${handle.ref}`)
      },
    }
    const retired: WorkspaceProvider = {
      name: 'git-worktree',
      preservation: async () => ({ outcome: 'preserved', heads: [] }),
      async provision() {
        throw new Error('retired providers never provision')
      },
      async release(handle) {
        operations.push(`retired-release:${handle.provider}:${handle.ref}`)
      },
    }
    const h = harness({ workspaceProvider: remote, retiredWorkspaces: [retired] })
    const slug = await seedBuild(h, {
      workspaceRef: '/repo/.autobuild/worktrees/ab-local-build',
      workspaceProvider: 'git-worktree',
    })
    await h.store.append(slug, {
      actor: KERNEL,
      type: 'escalation.raised',
      payload: { id: 'esc_local', phase: 'implement', source: 'agent', question: 'Which path?' },
    })

    // Blocked with an open local worktree: the remote provider's recovery must
    // not be asked to reap a path it cannot own, and nothing is recorded.
    await h.dispatcher.tick({ acceptNewWork: false })
    expect(operations).toEqual([])
    const events = await h.store.getEvents(slug)
    expect(events.some((event) => event.type === 'infrastructure.cleanup-attempted')).toBe(false)
    expect(events.some((event) => event.type === 'infrastructure.failed')).toBe(false)

    // Abort releases the worktree through the provider that owns it.
    await h.store.append(slug, { actor: KERNEL, type: 'build.aborted', payload: {} })
    await h.dispatcher.tick({ acceptNewWork: false })
    expect(operations).toEqual([
      'retired-release:git-worktree:/repo/.autobuild/worktrees/ab-local-build',
    ])
    expect(
      (await h.store.getEvents(slug)).some((event) => event.type === 'workspace.released'),
    ).toBe(true)
  })

  test('remote recovery fences the stale identity before provisioning from the durable checkpoint', async () => {
    const operations: string[] = []
    let recoveredRevision: string | undefined
    let recoveredGeneration: number | undefined
    const workspaceProvider: WorkspaceProvider = {
      name: 'remote-test',
      preservation: async () => {
        operations.push('preserve')
        const events = await h.store.getEvents(slug)
        expect(events.length).toBeGreaterThan(0)
        return { outcome: 'preserved', heads: [] }
      },
      recovery: {
        fence: async () => {
          operations.push('fence')
          return { outcome: 'confirmed' }
        },
        async reap(handle) {
          const receipts = await h.store.getEvents(slug)
          expect(receipts.some((event) => event.type === 'workspace.fenced')).toBe(true)
          expect(receipts.some((event) => event.type === 'workspace.commits-preserved')).toBe(true)
          operations.push(`reap:${handle.ref}`)
          return { outcome: 'confirmed', snapshots: { outcome: 'confirmed', deleted: 1 } }
        },
      },
      async provision(opts) {
        operations.push('provision')
        recoveredRevision = opts.revision
        recoveredGeneration = opts.generation
        return {
          provider: 'remote-test',
          ref: 'sandbox-g1',
          path: '/remote/workspace',
          branch: opts.branch,
          base: { source: 'existing', sha: opts.revision! },
        }
      },
      async release() {},
    }
    const h = harness({ workspaceProvider })
    const slug = await seedBuild(h, {
      workspaceRef: 'sandbox-g0',
      workspaceProvider: 'remote-test',
    })
    await h.store.append(slug, {
      actor: KERNEL,
      type: 'publication.requested',
      payload: {
        operation: 'implement',
        branch: `ab/${slug}`,
        sha: 'f'.repeat(40),
        round: 1,
        base: 'e'.repeat(40),
        artifact: { kind: 'implement-notes', rev: 0 },
      },
    })
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'execution.started',
      payload: {
        provider: 'remote-test',
        workspaceRef: 'sandbox-g0',
        instance: 'old-instance',
        environmentId: 'sandbox-g0',
        sessionId: 'old-session',
      },
    })
    expect(await h.store.claimLease(slug, 'old-instance', 100)).toBe(true)
    h.clock.advance(101)

    expect((await h.dispatcher.tick({ acceptNewWork: false })).swept).toBe(1)
    // The replacement provision runs inside the kicked background continuation,
    // whose tail re-attaches the runner once the workspace exists.
    await h.dispatcher.drainProvisioning()
    expect(operations).toEqual(['fence', 'preserve', 'reap:sandbox-g0', 'provision'])
    expect(recoveredRevision).toBe(BASE_SHA)
    expect(recoveredGeneration).toBe(1)
    expect(h.launches).toEqual([slug])
    const events = await h.store.getEvents(slug)
    expect(events.filter((event) => event.type === 'workspace.released')).toHaveLength(1)
    expect(
      events.filter((event) => event.type === 'workspace.provisioned').at(-1)?.payload.ref,
    ).toBe('sandbox-g1')
  })

  for (const completions of [1, 3]) {
    test(`parked remote publication recovery launches after ${completions} empty completions`, async () => {
      const operations: string[] = []
      const sha = 'f'.repeat(40)
      const workspaceProvider: WorkspaceProvider = {
        name: 'remote-test',
        preservation: async () => ({ outcome: 'preserved', heads: [] }),
        recovery: {
          fence: async () => ({ outcome: 'confirmed' }),
          async reap() {
            operations.push('reap')
            throw new Error('a completed execution must recover publication in place')
          },
        },
        async provision() {
          throw new Error('publication recovery must retain the existing workspace')
        },
        async release() {},
      }
      const h = harness({
        workspaceProvider,
        onLaunch: async (slug, store) => {
          operations.push('settle-publication')
          // The real launchRunner settles publication before starting a guest.
          await store.append(slug, {
            actor: KERNEL,
            type: 'finalize.completed',
            payload: { pr: { ...PR, headSha: sha } },
          })
        },
      })
      const slug = await seedBuild(h, {
        workspaceRef: 'sandbox-g0',
        workspaceProvider: 'remote-test',
        workspaceRemote: true,
      })
      await seedLoopsApproved(h, slug)
      await h.store.append(slug, { actor: KERNEL, type: 'finalize.completed', payload: { pr: PR } })
      h.forge.setPrState(PR.number, { state: 'open', mergeable: true })
      await h.store.append(slug, {
        actor: KERNEL,
        type: 'publication.requested',
        payload: {
          operation: 'finalize',
          branch: `ab/${slug}`,
          sha,
          description: { kind: 'pr-description', rev: 0 },
        },
      })
      for (let i = 0; i < completions; i++) {
        const instance = `completed-${i}`
        await h.store.append(slug, {
          actor: DISPATCHER,
          type: 'execution.started',
          payload: { provider: 'remote-test', workspaceRef: 'sandbox-g0', instance },
        })
        await h.store.append(slug, {
          actor: DISPATCHER,
          type: 'execution.ended',
          payload: { instance, workspaceRef: 'sandbox-g0', outcome: 'completed', exitCode: 0 },
        })
      }
      expect(await h.store.claimLease(slug, 'completed-0', 100)).toBe(true)
      h.clock.advance(101)
      const before = await h.store.getEvents(slug)
      expect(decideNext(before, parseConfig(withReadyState('')))).toEqual({
        kind: 'wait',
        reason: 'awaiting-pr',
      })
      expect(publicationPending(before)).toBe(true)
      expect((await h.dispatcher.tick({ acceptNewWork: false })).swept).toBe(1)
      expect(h.launches).toEqual([slug])
      expect(operations).toEqual(['settle-publication'])
      const after = await h.store.getEvents(slug)
      expect(publicationPending(after)).toBe(false)
      expect(after.some((event) => event.type === 'escalation.raised')).toBe(false)
      expect((await h.dispatcher.tick({ acceptNewWork: false })).swept).toBe(0)
      expect(h.launches).toEqual([slug])
    })
  }

  test('parked build with a reaped recovery-capable workspace: reap only — the surviving wait guard keeps it out of launch', async () => {
    // Regression for the dead duplicate of the top-level wait guard in
    // leaseSweep: the duplicate was removed, but the first guard is
    // load-bearing — a parked build (wait decision, no publication recovery
    // due) whose stale workspace was successfully reaped falls through the
    // reap block's `if (!parked)` arm and would otherwise reach the
    // unconditional `launch` below, starting a fresh runner for a paused or
    // blocked build.
    const operations: string[] = []
    const workspaceProvider: WorkspaceProvider = {
      name: 'remote-test',
      preservation: async () => ({ outcome: 'preserved', heads: [] }),
      recovery: {
        fence: async () => ({ outcome: 'confirmed' }),
        async reap(handle) {
          operations.push(`reap:${handle.ref}`)
          return { outcome: 'confirmed', snapshots: { outcome: 'confirmed', deleted: 1 } }
        },
      },
      async provision() {
        operations.push('provision')
        throw new Error('a parked build must never re-provision or launch')
      },
      async release() {},
    }
    const h = harness({ workspaceProvider })
    const slug = await seedBuild(h, {
      workspaceRef: 'sandbox-g0',
      workspaceProvider: 'remote-test',
    })
    await h.store.append(slug, {
      actor: KERNEL,
      type: 'escalation.raised',
      payload: { id: 'e_1', phase: 'implement', source: 'agent', question: 'which path?' },
    })
    expect(await h.store.claimLease(slug, 'runner-1', 1000)).toBe(true)
    h.clock.advance(2000)

    // Parked path: neither swept nor provisioning increments; the reap runs,
    // but the tick must not launch a runner for a blocked build.
    expect(await h.dispatcher.tick({ acceptNewWork: false })).toEqual(emptyTickReport())
    expect(operations).toEqual(['reap:sandbox-g0'])
    expect(h.launches).toEqual([])
    const events = await h.store.getEvents(slug)
    const released = events.find((event) => event.type === 'workspace.released')
    expect(released?.payload).toMatchObject({ reason: 'blocked' })
  })

  describe('stale-workspace recovery names the failing step', () => {
    type Behavior = {
      fence?: () => Promise<WorkspaceFenceOutcome>
      preserve?: () => Promise<never>
      reap?: () => Promise<never>
    }
    async function blockedReap(behavior: Behavior) {
      const reaps: string[] = []
      const workspaceProvider: WorkspaceProvider = {
        name: 'remote-test',
        preservation: behavior.preserve ?? (async () => ({ outcome: 'preserved', heads: [] })),
        recovery: {
          fence: behavior.fence ?? (async () => ({ outcome: 'confirmed' })),
          async reap(handle) {
            reaps.push(handle.ref)
            if (behavior.reap) return behavior.reap()
            return { outcome: 'confirmed', snapshots: { outcome: 'confirmed', deleted: 0 } }
          },
        },
        async provision() {
          throw new Error('a blocked build never re-provisions')
        },
        async release() {},
      }
      const h = harness({ workspaceProvider })
      const slug = await seedBuild(h, {
        workspaceRef: 'sandbox-g0',
        workspaceProvider: 'remote-test',
      })
      await h.store.append(slug, {
        actor: KERNEL,
        type: 'escalation.raised',
        payload: { id: 'e_1', phase: 'implement', source: 'agent', question: 'which path?' },
      })
      expect(await h.store.claimLease(slug, 'runner-1', 1000)).toBe(true)
      h.clock.advance(2000)
      return { h, slug, reaps }
    }
    const infrastructureErrors = async (h: ReturnType<typeof harness>, slug: string) =>
      (await h.store.getEvents(slug))
        .filter((event) => event.type === 'infrastructure.failed')
        .map((event) => event.payload.error)

    test.each([
      [
        'fence',
        { fence: async () => ({ outcome: 'unknown' as const, error: 'fence: stop timed out' }) },
      ],
      [
        'preserve',
        {
          preserve: async () => {
            throw new Error('checkout unreadable')
          },
        },
      ],
      [
        'resume',
        {
          preserve: async () => {
            throw new WorkspaceRecoveryStepError(
              'resume',
              new Error('resume of sandbox sandbox-g0 exceeded its 120000 ms recovery timeout'),
            )
          },
        },
      ],
      [
        'cleanup',
        {
          reap: async () => {
            throw new Error('delete denied')
          },
        },
      ],
    ] as const)('a %s failure is recorded and escalated under its step', async (step, behavior) => {
      const { h, slug } = await blockedReap(behavior as Behavior)
      for (let attempt = 0; attempt < 3; attempt++) {
        await h.dispatcher.tick({ acceptNewWork: false })
        h.clock.advance(30_000)
      }
      const errors = await infrastructureErrors(h, slug)
      expect(errors.length).toBeGreaterThan(0)
      for (const error of errors)
        expect(error).toContain(`workspace recovery step "${step}" failed`)
      if (step === 'cleanup')
        expect(
          (await h.store.getEvents(slug)).findLast(
            (event) => event.type === 'infrastructure.cleanup-attempted',
          )?.payload,
        ).toMatchObject({ outcome: 'unknown', error: expect.stringContaining('"cleanup"') })
      const escalation = (await h.store.getEvents(slug)).find(
        (event) =>
          event.type === 'escalation.raised' &&
          event.payload.policyCause === 'infrastructure-failure-limit',
      )
      expect((escalation?.payload as { question?: string } | undefined)?.question).toContain(
        `at step ${step};`,
      )
    })

    test('a deadline deferral retains the workspace and records nothing', async () => {
      const deferred = new WorkspaceRecoveryDeferred('resume', {
        remainingMs: 5,
        requiredMs: 180_000,
      })
      for (const behavior of [
        {
          preserve: async () => {
            throw deferred
          },
        },
        {
          reap: async () => {
            throw new Error('sandbox cleanup outcome is unknown', { cause: deferred })
          },
        },
      ] satisfies Behavior[]) {
        const { h, slug, reaps } = await blockedReap(behavior)
        await h.dispatcher.tick({ acceptNewWork: false })
        const types = (await h.store.getEvents(slug)).map((event) => event.type)
        expect(types).not.toContain('infrastructure.failed')
        expect(types).not.toContain('infrastructure.cleanup-attempted')
        expect(types).not.toContain('workspace.released')
        expect(reaps).toHaveLength('reap' in behavior ? 1 : 0)
      }
    })
  })

  test('running build: a healthy lease is not swept; once it expires, relaunch', async () => {
    const h = harness()
    const slug = await seedBuild(h)
    await h.store.claimLease(slug, 'runner-1', 60_000)

    expect(await h.dispatcher.tick()).toEqual(emptyTickReport())
    expect(h.launches).toEqual([])

    h.clock.advance(61_000)
    expect(await h.dispatcher.tick()).toEqual({ ...emptyTickReport(), swept: 1 })
    expect(h.launches).toEqual([slug])
  })

  test('blocked build: not swept even with an expired lease; a pending abort is acknowledged by the dispatcher (D2, §14)', async () => {
    const h = harness()
    const slug = await seedBuild(h)
    await h.store.append(slug, {
      actor: KERNEL,
      type: 'escalation.raised',
      payload: { id: 'e_1', phase: 'plan', source: 'agent', question: 'spec unclear' },
    })
    await h.store.claimLease(slug, 'runner-1', 1000)
    h.clock.advance(2000)

    expect(await h.dispatcher.tick()).toEqual(emptyTickReport())
    expect(h.launches).toEqual([])

    // A pending abort is acknowledged and cleaned up without a runner.
    await h.store.append(slug, {
      actor: humanActor('aron'),
      type: 'build.abort-requested',
      payload: { reason: 'wrong approach' },
    })
    expect(await h.dispatcher.tick()).toEqual({ ...emptyTickReport(), abandoned: 1 })
    expect(h.launches).toEqual([])
    expect(
      (await h.store.getEvents(slug)).find((event) => event.type === 'build.aborted')?.actor,
    ).toEqual(DISPATCHER)
  })

  test('a confirmed relaunch bypasses absent-lease grace, while a held execution still excludes launch', async () => {
    const h = harness({
      opts: { leaseTtlMs: 60_000 },
      onLaunch: async (slug, store) => {
        await store.claimLease(slug, 'successor', 60_000)
      },
    })
    const slug = await seedBuild(h)
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'execution.started',
      payload: { provider: 'local', workspaceRef: 'workspace', instance: 'old' },
    })
    await h.store.claimLease(slug, 'old', 60_000)
    expect((await h.dispatcher.tick()).swept).toBe(0)
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'execution.ended',
      payload: { instance: 'old', workspaceRef: 'workspace', outcome: 'relaunch', exitCode: 0 },
    })
    await h.store.releaseLease(slug, 'old')
    expect((await h.dispatcher.tick()).swept).toBe(1)
    expect(h.launches).toEqual([slug])
    await h.dispatcher.tick()
    expect(h.launches).toEqual([slug])
  })

  test('absent lease: swept only after the leaseTtlMs grace', async () => {
    const h = harness({ opts: { leaseTtlMs: 60_000 } })
    const slug = await seedBuild(h, { attached: false }) // queued, never claimed

    // Fresh build — a just-launched runner still has time to claim.
    expect(await h.dispatcher.tick()).toEqual(emptyTickReport())
    expect(h.launches).toEqual([])

    h.clock.advance(60_000)
    expect(await h.dispatcher.tick()).toEqual({ ...emptyTickReport(), swept: 1 })
    expect(h.launches).toEqual([slug])
  })

  test('paused build with a pending resume: swept — a dead runner still receives its commands (D2)', async () => {
    // Regression: the sweep gated on status ∈ {queued, running}, but a
    // *-requested event does not change status (only the kernel's
    // acknowledgement does), so an operator resume on a paused build whose
    // runner had exited was never delivered — the build stuck forever.
    const h = harness()
    const slug = await seedBuild(h)
    await h.store.append(slug, {
      actor: humanActor('aron'),
      type: 'build.pause-requested',
      payload: {},
    })
    await h.store.append(slug, { actor: KERNEL, type: 'build.paused', payload: {} })
    // The paused runner exited (§11) and its lease lapsed.
    await h.store.claimLease(slug, 'runner-1', 1000)
    h.clock.advance(2000)

    // Paused with NO pending command: correctly parked, not swept.
    expect(await h.dispatcher.tick()).toEqual(emptyTickReport())
    expect(h.launches).toEqual([])

    await h.store.append(slug, {
      actor: humanActor('aron'),
      type: 'build.resume-requested',
      payload: {},
    })
    expect(await h.dispatcher.tick()).toEqual({ ...emptyTickReport(), swept: 1 })
    expect(h.launches).toEqual([slug])
  })

  test('open PR with finalize post-steps still due: swept — the §5 steps must run (§15.6-C)', async () => {
    // Regression: the sweep skipped every build with a non-conflicted PR, so
    // a runner dying after finalize.completed silently dropped configured
    // finalize:* steps — never executed, no observation filed.
    const h = harness({
      toml:
        '[finalize]\nsteps = ["release-notes"]\n' +
        '[finalize.release-notes]\nkind = "agent"\nskill = "ab-release-notes"\n',
    })
    h.tickets.add(readyTicket('T-steps', { state: 'Done', labels: [] }))
    const slug = await seedBuild(h, { ticketId: 'T-steps' })
    await seedLoopsApproved(h, slug)
    await h.store.append(slug, {
      actor: KERNEL,
      type: 'finalize.completed',
      payload: { pr: PR },
    })
    h.forge.setPrState(1, { state: 'open', mergeable: true })
    await h.store.claimLease(slug, 'runner-1', 1000)
    h.clock.advance(2000)

    expect(await h.dispatcher.tick()).toEqual({ ...emptyTickReport(), swept: 1 })
    expect(h.launches).toEqual([slug])

    // Once the post-step is done the build is parked on the PR (janitor
    // duty): an expired lease no longer sweeps it.
    await h.store.append(slug, {
      actor: agentActor('release-notes', 's_9'),
      type: 'finalize.step-completed',
      payload: { step: 'release-notes', ok: true },
    })
    expect(await h.dispatcher.tick()).toEqual(emptyTickReport())
    expect(h.launches).toEqual([slug]) // no relaunch
  })

  test('open PR after reconcile.completed: swept for the §15.7 full verify re-run', async () => {
    // Regression: reconcile.completed flips prState back to 'open', but
    // verify:* must re-run in full; a runner dying right after the reconcile
    // left the build 'running' forever, occupying a capacity slot.
    const toml = [
      '[commands]',
      'test = "bun test"',
      '[verify]',
      'steps = ["unit"]',
      '[verify.unit]',
      'kind = "check"',
      'command = "test"',
    ].join('\n')
    const h = harness({ toml })
    const slug = await seedBuild(h)
    await seedLoopsApproved(h, slug)
    await h.store.append(slug, {
      actor: KERNEL,
      type: 'verify.started',
      payload: { step: 'unit', attempt: 1 },
    })
    await h.store.append(slug, {
      actor: KERNEL,
      type: 'verify.completed',
      payload: { step: 'unit', attempt: 1, pass: true },
    })
    await h.store.append(slug, {
      actor: KERNEL,
      type: 'finalize.completed',
      payload: { pr: PR },
    })
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'pr.conflicted',
      payload: { baseSha: 'sha-main-9' },
    })
    await h.store.append(slug, {
      actor: KERNEL,
      type: 'reconcile.started',
      payload: { attempt: 1, baseSha: 'sha-main-9' },
    })
    await h.store.append(slug, {
      actor: agentActor('reconcile', 's_9'),
      type: 'reconcile.completed',
      payload: { mergeCommit: 'sha-merge-1', artifact: { kind: 'reconcile-notes', rev: 0 } },
    })
    h.forge.setPrState(1, { state: 'open', mergeable: true })
    await h.store.claimLease(slug, 'runner-1', 1000)
    h.clock.advance(2000)

    expect(await h.dispatcher.tick()).toEqual({ ...emptyTickReport(), swept: 1 })
    expect(h.launches).toEqual([slug])
  })
})

// ── Repo scoping (§16.1, §12, §7.2) ──────────────────────────────────────────

describe('Dispatcher repo scoping', () => {
  test("another repo's builds are invisible: not janitored, not swept, not counted against capacity", async () => {
    // Regression: janitor, sweep, and the capacity count iterated every build
    // in the (shared, §7.2) store — repo B's dispatcher would count repo A's
    // builds against its capacity, re-attach ITS runner to repo A's builds,
    // and race repo A's janitor on pr.*/build.completed events.
    const h = harness({ tickets: [readyTicket('T-1')] }) // capacity 1 (default)

    // A foreign RUNNING build with an expired lease (sweep + capacity bait)…
    await seedBuild(h, { slug: 'foreign-running', repo: '/repos/other' })
    await h.store.claimLease('foreign-running', 'runner-x', 1000)
    // …and a foreign ABORTED build (janitor bait).
    await seedBuild(h, { slug: 'foreign-aborted', repo: '/repos/other' })
    await h.store.append('foreign-aborted', {
      actor: KERNEL,
      type: 'build.aborted',
      payload: {},
    })
    h.clock.advance(2000)

    const report = await h.dispatcher.tick()
    // dispatched 1 ⇒ the foreign running build did not consume the only slot;
    // swept/abandoned 0 ⇒ sweep and janitor never touched foreign builds.
    expect(report).toEqual({ ...emptyTickReport(), dispatched: 1 })
    expect(h.launches).toEqual(['add-rate-limiting'])

    // The foreign logs are untouched: no build.completed, no release.
    const abortedTypes = (await h.store.getEvents('foreign-aborted')).map((e) => e.type)
    expect(abortedTypes).not.toContain('build.completed')
    expect(h.workspaces.releases).toEqual([])
  })
})

// ── Idempotency (§3.3: cron-friendly, safe to re-run) ────────────────────────

describe('Dispatcher tick idempotency', () => {
  test('double-run over unchanged state reports all zeroes and mutates nothing', async () => {
    const h = harness({ tickets: [readyTicket('T-1', { labels: [] })] })
    // One running build with a healthy lease, one completed build.
    const running = await seedBuild(h, { slug: 'busy' })
    await h.store.claimLease(running, 'runner-1', 60_000)
    await seedBuild(h, { slug: 'settled', workspace: false, attached: false })
    await h.store.append('settled', {
      actor: DISPATCHER,
      type: 'build.completed',
      payload: { outcome: 'merged' },
    })
    const eventCounts = async () =>
      Promise.all(
        (await h.store.listBuilds()).map(
          async (b) =>
            (await h.store.getEvents(b.slug)).filter((e): boolean => e.type !== 'target.distance')
              .length,
        ),
      )
    const before = await eventCounts()

    // `queued` is a standing depth, not an action: identical on both runs.
    expect(await h.dispatcher.tick()).toEqual({ ...emptyTickReport(), queued: 1 })
    expect(await h.dispatcher.tick()).toEqual({ ...emptyTickReport(), queued: 1 })

    expect(await eventCounts()).toEqual(before)
    expect(h.launches).toEqual([])
    expect(h.workspaces.releases).toEqual([])
    expect(h.tickets.comments).toEqual([])
    expect(h.tickets.transitions).toEqual([])
  })
})

// ── Durable supervision (AUT-301) ────────────────────────────────────────────

describe('Dispatcher durable supervision', () => {
  function observingWorkspaceProvider(
    observation: () => Promise<
      { state: 'running' } | { state: 'ended'; exitCode?: number } | { state: 'lost' }
    >,
    operations: string[] = [],
  ): { execution: BuildExecution; provider: WorkspaceProvider } {
    const execution: BuildExecution = {
      async start() {
        throw new Error('not used')
      },
      async observe() {
        return observation()
      },
    }
    const provider: WorkspaceProvider = {
      name: 'remote-test',
      preservation: async () => ({ outcome: 'preserved', heads: [] }),
      recovery: {
        fence: async () => ({ outcome: 'confirmed' }),
        reap: async () => ({
          outcome: 'confirmed',
          snapshots: { outcome: 'confirmed', deleted: 0 },
        }),
      },
      buildExecution: execution,
      async provision(opts) {
        operations.push('provision')
        return {
          provider: 'remote-test',
          ref: 'sandbox-g1',
          path: '/remote/workspace',
          branch: opts.branch,
          base: { source: 'existing', sha: opts.revision ?? BASE_SHA },
        }
      },
      async release() {},
    }
    return { execution, provider }
  }

  type ProvisionOpts = Parameters<WorkspaceProvider['provision']>[0]
  /** A recovery-capable provider whose provision runs `script` per call. */
  function scriptedProvider(
    calls: ProvisionOpts[],
    script: (opts: ProvisionOpts, call: number) => Promise<void>,
    estimate?: number,
  ): WorkspaceProvider {
    return {
      name: 'remote-test',
      preservation: async () => ({ outcome: 'preserved', heads: [] }),
      recovery: {
        fence: async () => ({ outcome: 'confirmed' }),
        reap: async () => ({
          outcome: 'confirmed',
          snapshots: { outcome: 'confirmed', deleted: 0 },
        }),
      },
      ...(estimate === undefined ? {} : { provisionEstimateMs: estimate }),
      async provision(opts) {
        calls.push(opts)
        await script(opts, calls.length)
        return {
          provider: 'remote-test',
          ref: `sandbox-g${opts.generation ?? 0}`,
          path: '/remote/workspace',
          branch: opts.branch,
          base: { source: 'existing', sha: opts.revision ?? BASE_SHA },
        }
      },
      async release() {},
    }
  }
  function remoteWorkspaceProvider(operations: string[]): WorkspaceProvider {
    return {
      name: 'remote-test',
      preservation: async () => ({ outcome: 'preserved', heads: [] }),
      recovery: {
        fence: async () => ({ outcome: 'confirmed' }),
        reap: async () => ({
          outcome: 'confirmed',
          snapshots: { outcome: 'confirmed', deleted: 0 },
        }),
      },
      async provision(opts) {
        operations.push('provision')
        return {
          provider: 'remote-test',
          ref: 'sandbox-g1',
          path: '/remote/workspace',
          branch: opts.branch,
          base: { source: 'existing', sha: opts.revision ?? BASE_SHA },
        }
      },
      async release() {},
    }
  }

  test('settlement stage settles a foreign ended execution, releases its lease, and settles publication', async () => {
    const { provider } = observingWorkspaceProvider(async () => ({
      state: 'ended' as const,
      exitCode: 0,
    }))
    const workspaceProvider = provider
    const h = harness({ workspaceProvider })
    const slug = await seedBuild(h, {
      workspaceRef: 'sandbox-g0',
      workspaceProvider: 'remote-test',
    })
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'execution.started',
      payload: {
        provider: 'remote-test',
        workspaceRef: 'sandbox-g0',
        instance: 'foreign-1',
        environmentId: 'sandbox-g0',
        sessionId: 'session-1',
        commandId: 'cmd-1',
      },
    })
    expect(await h.store.claimLease(slug, 'foreign-1', 100)).toBe(true)
    h.clock.advance(101)

    const report = await h.dispatcher.tick({ acceptNewWork: false })
    expect(report.settled).toBe(1)
    const events = await h.store.getEvents(slug)
    expect(events.findLast((event) => event.type === 'execution.ended')?.payload).toMatchObject({
      instance: 'foreign-1',
      outcome: 'completed',
      exitCode: 0,
    })
    expect((await h.store.getBuild(slug))?.lease).toBeUndefined()
    expect(h.launches).toEqual([slug])
  })

  test('the sweep leaves a running foreign guest untouched — no reap, no replacement, no launch', async () => {
    const operations: string[] = []
    const { provider } = observingWorkspaceProvider(
      async () => ({ state: 'running' as const }),
      operations,
    )
    const workspaceProvider = provider
    const h = harness({ workspaceProvider })
    const slug = await seedBuild(h, {
      workspaceRef: 'sandbox-g0',
      workspaceProvider: 'remote-test',
    })
    await h.store.append(slug, {
      actor: KERNEL,
      type: 'session.started',
      payload: {
        session: 'possibly-live',
        role: 'implement',
        runner: 'scripted',
        phase: 'implement',
        round: 1,
      },
    })
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'execution.started',
      payload: {
        provider: 'remote-test',
        workspaceRef: 'sandbox-g0',
        instance: 'foreign-1',
        commandId: 'cmd-1',
      },
    })
    expect(await h.store.claimLease(slug, 'foreign-1', 100)).toBe(true)
    h.clock.advance(101)

    const report = await h.dispatcher.tick({ acceptNewWork: false })
    expect(report.swept).toBe(0)
    expect(report.settled).toBe(0)
    expect(operations).toEqual([])
    expect(h.launches).toEqual([])
    const events = await h.store.getEvents(slug)
    expect(events.some((event) => event.type === 'workspace.released')).toBe(false)
    expect(events.some((event) => event.type === 'workspace.provision-started')).toBe(false)
  })

  test('the sweep re-attaches in the same generation after a recorded end', async () => {
    const operations: string[] = []
    const workspaceProvider = remoteWorkspaceProvider(operations)
    const h = harness({ workspaceProvider })
    const slug = await seedBuild(h, {
      workspaceRef: 'sandbox-g0',
      workspaceProvider: 'remote-test',
    })
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'execution.started',
      payload: {
        provider: 'remote-test',
        workspaceRef: 'sandbox-g0',
        instance: 'foreign-1',
        commandId: 'cmd-1',
      },
    })
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'execution.ended',
      payload: {
        instance: 'foreign-1',
        workspaceRef: 'sandbox-g0',
        outcome: 'completed',
        exitCode: 0,
      },
    })
    expect(await h.store.claimLease(slug, 'foreign-1', 100)).toBe(true)
    h.clock.advance(101)

    expect((await h.dispatcher.tick({ acceptNewWork: false })).swept).toBe(1)
    await h.dispatcher.drainProvisioning()
    expect(h.launches).toEqual([slug])
    // The workspace was never reaped: the recorded end is proof enough.
    expect((await h.store.getEvents(slug)).some((e) => e.type === 'workspace.released')).toBe(false)
  })

  async function seedEndedThenMissing(h: ReturnType<typeof harness>): Promise<string> {
    const slug = await seedBuild(h, {
      workspaceRef: 'sandbox-g0',
      workspaceProvider: 'remote-test',
    })
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'execution.started',
      payload: {
        provider: 'remote-test',
        workspaceRef: 'sandbox-g0',
        instance: 'foreign-1',
        commandId: 'cmd-1',
      },
    })
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'execution.ended',
      payload: {
        instance: 'foreign-1',
        workspaceRef: 'sandbox-g0',
        outcome: 'completed',
        exitCode: 0,
      },
    })
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'infrastructure.failed',
      payload: {
        provider: 'remote-test',
        workspaceRef: 'sandbox-g0',
        instance: 'launcher-2',
        operation: 'start',
        cause: 'missing',
        attempt: 1,
        retryable: true,
        cleanupPending: true,
        error: 'sandbox sandbox-g0 no longer exists',
      },
    })
    expect(await h.store.claimLease(slug, 'launcher-2', 100)).toBe(true)
    h.clock.advance(101)
    return slug
  }

  test('a start that found the ended generation missing reaps and replaces it', async () => {
    const operations: string[] = []
    const h = harness({ workspaceProvider: remoteWorkspaceProvider(operations) })
    const slug = await seedEndedThenMissing(h)

    expect((await h.dispatcher.tick({ acceptNewWork: false })).swept).toBe(1)
    await h.dispatcher.drainProvisioning()
    const events = await h.store.getEvents(slug)
    expect(events.findLast((e) => e.type === 'workspace.released')?.payload).toMatchObject({
      ref: 'sandbox-g0',
      reason: 'replacement',
    })
    expect(operations).toEqual(['provision'])
    expect(h.launches).toEqual([slug])
  })

  test('a blocked build whose ended generation is missing is reaped without a launch', async () => {
    const operations: string[] = []
    const h = harness({ workspaceProvider: remoteWorkspaceProvider(operations) })
    const slug = await seedEndedThenMissing(h)
    await h.store.append(slug, {
      actor: KERNEL,
      type: 'escalation.raised',
      payload: {
        id: 'esc_infra',
        phase: 'setup',
        source: 'policy',
        policyCause: 'infrastructure-failure-limit',
        question: 'maxInfrastructureAttempts (3) exhausted during start',
      },
    })

    await h.dispatcher.tick({ acceptNewWork: false })
    await h.dispatcher.drainProvisioning()
    const events = await h.store.getEvents(slug)
    expect(events.findLast((e) => e.type === 'workspace.released')?.payload).toMatchObject({
      ref: 'sandbox-g0',
      reason: 'blocked',
    })
    expect(operations).toEqual([])
    expect(h.launches).toEqual([])
  })

  test('a provider-proved loss falls through to the stale replacement path', async () => {
    const operations: string[] = []
    const { provider } = observingWorkspaceProvider(
      async () => ({ state: 'lost' as const }),
      operations,
    )
    const workspaceProvider = provider
    const h = harness({ workspaceProvider })
    const slug = await seedBuild(h, {
      workspaceRef: 'sandbox-g0',
      workspaceProvider: 'remote-test',
    })
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'execution.started',
      payload: {
        provider: 'remote-test',
        workspaceRef: 'sandbox-g0',
        instance: 'foreign-1',
        commandId: 'cmd-1',
      },
    })
    expect(await h.store.claimLease(slug, 'foreign-1', 100)).toBe(true)
    h.clock.advance(101)

    expect((await h.dispatcher.tick({ acceptNewWork: false })).swept).toBe(1)
    await h.dispatcher.drainProvisioning()
    const events = await h.store.getEvents(slug)
    expect(events.findLast((event) => event.type === 'execution.ended')?.payload).toMatchObject({
      instance: 'foreign-1',
      outcome: 'lost',
    })
    expect(events.some((event) => event.type === 'workspace.released')).toBe(true)
    expect(operations).toContain('provision')
  })

  test('remote dispatch appends the durable provision marker; the continuation completes facts and launch', async () => {
    const operations: string[] = []
    // The provision resolves on a macrotask, so the tick — which never
    // awaits the continuation — returns before any provider call runs.
    const workspaceProvider = scriptedProvider([], async () => {
      await new Promise<void>((resolve) => setTimeout(resolve, 0))
      operations.push('provision')
    })
    const h = harness({
      tickets: [readyTicket('T-remote-dispatch', { title: 'remote dispatch' })],
      workspaceProvider,
    })
    const report = await h.dispatcher.tick()
    expect(report.provisioning).toBe(1)
    expect(report.dispatched).toBe(1)
    expect(operations).toEqual([])
    // The durable marker precedes any provision.
    const slug = 'remote-dispatch'
    const events = await h.store.getEvents(slug)
    expect(events.some((event) => event.type === 'workspace.provision-started')).toBe(true)
    await h.dispatcher.drainProvisioning()
    expect(operations).toEqual(['provision'])
    expect((await h.store.getEvents(slug)).some((e) => e.type === 'workspace.provisioned')).toBe(
      true,
    )
    expect(h.launches).toEqual([slug])
  })

  test('a foreign provision marker with a live lease defers; an expired lease adopts immediately', async () => {
    const operations: string[] = []
    const workspaceProvider = remoteWorkspaceProvider(operations)
    const h = harness({ workspaceProvider })
    const slug = 'adopted-provision'
    const ticket = { source: 'fake' as const, id: 'T-adopt', title: slug }
    await h.store.createBuild({ slug, repo: REPO, ticket, branch: `ab/${slug}` })
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'build.created',
      payload: { ticket, repo: REPO, baseBranch: 'main' },
    })
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'workspace.provision-started',
      payload: { provider: 'remote-test', branch: `ab/${slug}`, generation: 0 },
    })
    // Live heartbeat from the (foreign) provisioner: defer.
    expect(await h.store.claimLease(slug, 'foreign-provisioner', 60_000)).toBe(true)
    expect((await h.dispatcher.tick({ acceptNewWork: false })).provisioning).toBe(0)
    expect(operations).toEqual([])

    // The heartbeat stops: within one lease TTL the marker is adopted.
    h.clock.advance(61_000)
    expect((await h.dispatcher.tick({ acceptNewWork: false })).provisioning).toBe(1)
    await h.dispatcher.drainProvisioning()
    expect(operations).toEqual(['provision'])
  })

  test('teardown signals live continuations and releases their provisioning leases', async () => {
    const operations: string[] = []
    // The provision is held until the test releases it, so the continuation is
    // provably mid-flight when teardown signals it.
    let releaseProvision!: () => void
    const provisioned = new Promise<void>((resolve) => {
      releaseProvision = resolve
    })
    const calls: ProvisionOpts[] = []
    const workspaceProvider = scriptedProvider(calls, (opts) => {
      operations.push('provision')
      opts.onProgress?.({ stage: 'system provisioning step', step: 'browser-deps' })
      return provisioned
    })
    const h = harness({ workspaceProvider })
    const slug = 'torn-down-provision'
    const ticket = { source: 'fake' as const, id: 'T-teardown', title: slug }
    await h.store.createBuild({ slug, repo: REPO, ticket, branch: `ab/${slug}` })
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'build.created',
      payload: { ticket, repo: REPO, baseBranch: 'main' },
    })

    // The tick registers the continuation and its body is parked inside the
    // provision call; teardown then signals it and releases its lease.
    await h.dispatcher.tick({ acceptNewWork: false })
    h.clock.advance(180_000)
    await h.dispatcher.stopProvisioning()
    // The provider received the teardown token, now aborted.
    expect(calls[0]?.signal?.aborted).toBe(true)
    // A provision call already in flight when the signal landed may complete:
    // its fact is true and welcome, but the token check prevents the launch.
    releaseProvision()
    await h.dispatcher.drainProvisioning()
    const events = await h.store.getEvents(slug)
    // The abandonment names the reported stage and how long it ran (#1400).
    expect(events.findLast((event) => event.type === 'dispatch.failed')?.payload).toMatchObject({
      stage: 'workspace',
      error:
        'provisioning abandoned at dispatcher teardown during system provisioning step browser-deps after 180s; the next supervisor adopts the open marker',
      abandoned: 'teardown',
    })
    expect(events.some((event) => event.type === 'workspace.provisioned')).toBe(true)
    expect((await h.store.getBuild(slug))?.lease).toBeUndefined()
    expect(h.launches).toEqual([])
  })

  describe('teardown-abandoned provisioning', () => {
    const cleanupRequired = (opts: ProvisionOpts) =>
      new WorkspaceCleanupRequired(
        {
          provider: 'remote-test',
          ref: `sandbox-g${opts.generation ?? 0}`,
          path: '/remote/workspace',
          branch: opts.branch,
          base: { source: 'remote', sha: BASE_SHA },
        },
        new Error('incomplete provisioning marker'),
      )
    async function seedQueued(h: ReturnType<typeof harness>, slug: string) {
      const ticket = { source: 'fake' as const, id: `T-${slug}`, title: slug }
      await h.store.createBuild({ slug, repo: REPO, ticket, branch: `ab/${slug}` })
      await h.store.append(slug, {
        actor: DISPATCHER,
        type: 'build.created',
        payload: { ticket, repo: REPO, baseBranch: 'main' },
      })
    }
    /** Invocation 1 kicks a provision that is still blocked at teardown; the
     * blocked call then rejects late with `lateError`. */
    async function abandonAtTeardown(lateError: (opts: ProvisionOpts) => unknown) {
      const calls: ProvisionOpts[] = []
      let reject!: (error: unknown) => void
      const blocked = new Promise<void>((_, rejectBlocked) => {
        reject = rejectBlocked
      })
      const first = harness({ workspaceProvider: scriptedProvider(calls, () => blocked) })
      const slug = 'abandoned-provision'
      await seedQueued(first, slug)
      expect((await first.dispatcher.tick({ acceptNewWork: false })).provisioning).toBe(1)
      await first.dispatcher.stopProvisioning()
      reject(lateError(calls[0]!))
      await first.dispatcher.drainProvisioning()
      return { first, slug, calls }
    }
    const after = (events: AbEvent[], type: string) =>
      events
        .slice(events.findIndex((event) => event.type === 'workspace.provision-started'))
        .filter((event) => event.type === type)

    for (const [label, lateError] of [
      ['cleanup-required', cleanupRequired],
      ['plain error', () => new Error('guest command killed')],
    ] as const) {
      test(`a late ${label} after teardown records nothing; the next dispatcher finishes the same generation`, async () => {
        const { first, slug } = await abandonAtTeardown(lateError)
        const torn = await first.store.getEvents(slug)
        expect(after(torn, 'dispatch.failed').map((event) => event.payload)).toEqual([
          expect.objectContaining({ abandoned: 'teardown' }),
        ])
        expect(after(torn, 'workspace.cleanup-required')).toEqual([])
        expect(after(torn, 'infrastructure.failed')).toEqual([])

        const calls: ProvisionOpts[] = []
        const second = harness({
          store: first.store,
          clock: first.clock,
          tickets: [readyTicket(`T-${slug}`, { title: slug })],
          workspaceProvider: scriptedProvider(calls, async () => {}),
        })
        expect((await second.dispatcher.tick({ acceptNewWork: false })).provisioning).toBe(1)
        await second.dispatcher.drainProvisioning()
        expect(calls).toHaveLength(1)
        expect(calls[0]!.adoptAbandoned).toBe(true)
        expect(calls[0]!.generation ?? 0).toBe(0)
        const events = await second.store.getEvents(slug)
        expect(events.filter((event) => event.type === 'workspace.provision-started')).toHaveLength(
          2,
        )
        expect(
          events.findLast((event) => event.type === 'workspace.provisioned')?.payload,
        ).toMatchObject({ ref: 'sandbox-g0' })
        expect(events.some((event) => event.type === 'workspace.cleanup-required')).toBe(false)
        expect(events.some((event) => event.type === 'infrastructure.failed')).toBe(false)
        expect(second.launches).toEqual([slug])
      })
    }

    test('an adoption the provider cannot finish is flagged for cleanup but uncharged', async () => {
      const { first, slug } = await abandonAtTeardown(cleanupRequired)
      const calls: ProvisionOpts[] = []
      const second = harness({
        store: first.store,
        clock: first.clock,
        workspaceProvider: scriptedProvider(calls, async (opts) => {
          throw cleanupRequired(opts)
        }),
      })
      await second.dispatcher.tick({ acceptNewWork: false })
      await second.dispatcher.drainProvisioning()
      expect(calls[0]!.adoptAbandoned).toBe(true)
      const events = await second.store.getEvents(slug)
      expect(events.some((event) => event.type === 'workspace.cleanup-required')).toBe(true)
      expect(events.at(-1)?.type).toBe('dispatch.failed')
      expect(events.at(-1)?.payload).not.toHaveProperty('abandoned')
      expect(events.some((event) => event.type === 'infrastructure.failed')).toBe(false)
    })

    test('a crashed attempt without a teardown record is not adopted and stays charged', async () => {
      const calls: ProvisionOpts[] = []
      const h = harness({
        workspaceProvider: scriptedProvider(calls, async (opts) => {
          throw cleanupRequired(opts)
        }),
      })
      const slug = 'crashed-provision'
      await seedQueued(h, slug)
      await h.store.append(slug, {
        actor: DISPATCHER,
        type: 'workspace.provision-started',
        payload: { provider: 'remote-test', branch: `ab/${slug}`, generation: 0 },
      })
      expect(await h.store.claimLease(slug, 'crashed-provisioner', 100)).toBe(true)
      h.clock.advance(101)

      await h.dispatcher.tick({ acceptNewWork: false })
      await h.dispatcher.drainProvisioning()
      expect(calls).toHaveLength(1)
      expect(calls[0]!.adoptAbandoned).toBeUndefined()
      const events = await h.store.getEvents(slug)
      expect(events.some((event) => event.type === 'workspace.cleanup-required')).toBe(true)
      expect(events.some((event) => event.type === 'infrastructure.failed')).toBe(true)
    })

    test('a bounded invocation defers provisioning its remaining budget cannot cover', async () => {
      const estimate = 150_000
      const kick = async (deadlineIn: number | undefined, withEstimate = true) => {
        const calls: ProvisionOpts[] = []
        const h = harness({
          workspaceProvider: scriptedProvider(
            calls,
            async () => {},
            withEstimate ? estimate : undefined,
          ),
        })
        await seedQueued(h, 'budgeted')
        const now = h.clock().getTime()
        const report = await h.dispatcher.tick({
          acceptNewWork: false,
          ...(deadlineIn === undefined ? {} : { deadlineAt: now + deadlineIn }),
        })
        await h.dispatcher.drainProvisioning()
        const started = (await h.store.getEvents('budgeted')).filter(
          (event) => event.type === 'workspace.provision-started',
        ).length
        return { report, started, calls: calls.length }
      }

      const short = await kick(estimate - 1)
      expect(short.report.provisioningDeferred).toBe(1)
      expect(short.report.provisioning).toBe(0)
      expect(short).toMatchObject({ started: 0, calls: 0 })
      expect(await kick(estimate)).toMatchObject({
        report: { provisioning: 1, provisioningDeferred: 0 },
        started: 1,
      })
      expect(await kick(undefined)).toMatchObject({ report: { provisioning: 1 }, started: 1 })
      expect(await kick(1, false)).toMatchObject({ report: { provisioning: 1 }, started: 1 })
    })

    test('the sweep reaps a stale generation, then defers its provision to a later invocation', async () => {
      const calls: ProvisionOpts[] = []
      const h = harness({
        workspaceProvider: scriptedProvider(calls, async () => {}, 150_000),
      })
      const slug = await seedEndedThenMissing(h)

      const report = await h.dispatcher.tick({
        acceptNewWork: false,
        deadlineAt: h.clock().getTime() + 60_000,
      })
      await h.dispatcher.drainProvisioning()
      expect(report.provisioningDeferred).toBe(1)
      const events = await h.store.getEvents(slug)
      expect(events.findLast((e) => e.type === 'workspace.released')?.payload).toMatchObject({
        ref: 'sandbox-g0',
        reason: 'replacement',
      })
      expect(events.some((e) => e.type === 'workspace.provision-started')).toBe(false)
      expect(calls).toEqual([])

      expect((await h.dispatcher.tick({ acceptNewWork: false })).provisioning).toBe(1)
      await h.dispatcher.drainProvisioning()
      expect(calls).toHaveLength(1)
      expect(h.launches).toEqual([slug])
    })
  })
})

// ── Durable hosted-harvest settlement (AUT-305) ─────────────────────────────

describe('Dispatcher harvest execution settlement', () => {
  function harvestProvider(
    observe: (identity: {
      provider: string
      workspaceRef: string
      environmentId?: string
      sessionId?: string
      commandId?: string
    }) => Promise<import('../ports/workspace/build-execution').ExecutionObservation>,
  ) {
    const reapCalls: Array<{ provider: string; ref: string }> = []
    const provider = {
      name: 'fake-harvest',
      provision: async () => {
        throw new Error('not used in settlement tests')
      },
      release: async () => {},
      preservation: async () => ({ outcome: 'preserved', heads: [] }),
      recovery: {
        fence: async () => ({ outcome: 'confirmed' }),
        reap: async (handle: { provider: string; ref: string }) => {
          reapCalls.push({ provider: handle.provider, ref: handle.ref })
          return {
            outcome: 'confirmed' as const,
            snapshots: { outcome: 'confirmed' as const, deleted: 3 },
          }
        },
      },
      harvestExecution: { observe },
    }
    return { provider: provider as unknown as WorkspaceProvider, reapCalls }
  }

  async function seedExecution(h: Harness, opts: { commandId?: string | null } = {}) {
    await h.store.ensureRepo(REPO)
    await h.store.appendRepo(REPO, {
      actor: DISPATCHER,
      type: 'harvest.execution.started',
      payload: {
        execution: 'host-harvest-i1',
        provider: 'fake-harvest',
        environmentId: 'autobuild-harvest-abc1234567',
        ...(opts.commandId === null ? {} : { commandId: 'cmd-1' }),
      },
    })
  }

  test('account attention escalates the authorized harvest once while a later exit still reaps it', async () => {
    const attention =
      'Missing credentials: account "kimi" (KIMI_KEY): replace the Kimi membership key'
    let ended = false
    const { provider, reapCalls } = harvestProvider(async () =>
      ended ? { state: 'ended', exitCode: 0, attention } : { state: 'running', attention },
    )
    const h = harness({ workspaceProvider: provider })
    await seedExecution(h)
    await h.store.appendRepo(REPO, {
      actor: KERNEL,
      type: 'harvest.started',
      payload: {
        run: 'harvest-account',
        observations: [{ build: 'origin', seq: 1 }],
        scan: { kind: 'harvest-scan', rev: 0 },
      },
    })
    await h.store.appendRepo(REPO, {
      actor: DISPATCHER,
      type: 'harvest.execution.authorized',
      payload: {
        execution: 'host-harvest-i1',
        run: 'harvest-account',
        launch: 'started',
        leaseHolder: 'holder',
      },
    })
    await h.dispatcher.tick()
    await h.dispatcher.tick()
    let events = await h.store.getRepoEvents(REPO)
    expect(events.filter((event) => event.type === 'harvest.escalated')).toHaveLength(1)
    expect(events.find((event) => event.type === 'harvest.escalated')!.payload.reason).toBe(
      attention,
    )
    expect(reapCalls).toHaveLength(0)
    ended = true
    await h.dispatcher.tick()
    events = await h.store.getRepoEvents(REPO)
    expect(events.some((event) => event.type === 'harvest.execution.released')).toBe(true)
    expect(events.filter((event) => event.type === 'harvest.escalated')).toHaveLength(1)
    expect(reapCalls).toHaveLength(1)
  })

  // AUT-1017: a live foreign execution owns its run's open session, so the
  // dispatcher withholds harvest launch (and with it the runner-loss
  // judgment) until settlement journals the release.
  async function gateFixture(
    observe: Parameters<typeof harvestProvider>[0],
    opts: { commandId?: string | null; active?: ReadonlySet<string>; seed?: boolean } = {},
  ) {
    const { provider, reapCalls } = harvestProvider(observe)
    const starts: number[] = []
    const h = harness({
      workspaceProvider: provider,
      startHarvest: () => {
        starts.push(starts.length)
      },
      ...(opts.active !== undefined ? { activeHarvestExecutions: () => opts.active! } : {}),
    })
    await h.store.ensureRepo(REPO)
    if (opts.seed !== false)
      await seedExecution(h, opts.commandId !== undefined ? { commandId: opts.commandId } : {})
    await h.store.appendRepo(REPO, {
      actor: KERNEL,
      type: 'harvest.started',
      payload: {
        run: 'harvest-open',
        observations: [{ build: 'origin', seq: 1 }],
        scan: { kind: 'harvest-scan', rev: 0 },
      },
    })
    const released = async () =>
      (await h.store.getRepoEvents(REPO)).filter(
        (event) => event.type === 'harvest.execution.released',
      ).length
    return { h, starts, released, reapCalls }
  }

  for (const observation of [
    { state: 'lost' as const },
    { state: 'ended' as const, exitCode: 0 },
  ]) {
    test(`a provider-proved ${observation.state} execution is reaped and closed once, and launch proceeds the same tick`, async () => {
      const { h, starts, released, reapCalls } = await gateFixture(async () => observation)
      const report = await h.dispatcher.tick()
      expect(report.settled).toBe(0)
      expect(reapCalls).toEqual([{ provider: 'fake-harvest', ref: 'autobuild-harvest-abc1234567' }])
      const events = await h.store.getRepoEvents(REPO)
      expect(events.find((event) => event.type === 'harvest.execution.released')).toMatchObject({
        actor: DISPATCHER,
        payload: {
          execution: 'host-harvest-i1',
          environmentId: 'autobuild-harvest-abc1234567',
          snapshots: { outcome: 'confirmed', deleted: 3 },
        },
      })
      expect(starts).toHaveLength(1)
      // Settled once: a second tick finds no open execution and reaps nothing.
      await h.dispatcher.tick()
      expect(reapCalls).toHaveLength(1)
      expect(await released()).toBe(1)
    })
  }

  test('a running execution is left alone and suppresses launch across ticks', async () => {
    const { h, starts, released, reapCalls } = await gateFixture(async () => ({
      state: 'running',
    }))
    await h.dispatcher.tick()
    await h.dispatcher.tick()
    expect(reapCalls).toEqual([])
    expect(await released()).toBe(0)
    expect(starts).toHaveLength(0)
  })

  test('an execution this process supervises is skipped and left to the loop single-flight', async () => {
    const { h, starts, released, reapCalls } = await gateFixture(async () => ({ state: 'lost' }), {
      active: new Set(['host-harvest-i1']),
    })
    await h.dispatcher.tick()
    expect(reapCalls).toEqual([])
    expect(await released()).toBe(0)
    expect(starts).toHaveLength(1)
  })

  test('an execution without a recorded command id cannot be observed, stays open and never blocks launch', async () => {
    const { h, starts, released, reapCalls } = await gateFixture(async () => ({ state: 'lost' }), {
      commandId: null,
    })
    await h.dispatcher.tick()
    expect(reapCalls).toEqual([])
    // The fact remains open for a later, better-informed settlement.
    expect(await released()).toBe(0)
    expect(starts).toHaveLength(1)
  })

  test('an observation error is conservative: no launch, no release', async () => {
    const { h, starts, released } = await gateFixture(async () => {
      throw new Error('provider unavailable')
    })
    await h.dispatcher.tick()
    expect(starts).toHaveLength(0)
    expect(await released()).toBe(0)
  })

  test('no open execution launches as before', async () => {
    const { h, starts } = await gateFixture(async () => ({ state: 'running' }), {
      seed: false,
    })
    await h.dispatcher.tick()
    expect(starts).toHaveLength(1)
  })
})

// ── AUT-328: publication requests must complete or be recorded lost before a
// workspace is released ────────────────────────────────────────────────────────

describe('publication loss before workspace release', () => {
  const SHA = 'f'.repeat(40)
  const BASE = 'e'.repeat(40)

  interface LossFixture {
    h: ReturnType<typeof harness>
    slug: string
    requestSeq: number
    reapCalls: string[]
    settleCalls: string[]
  }

  /** A build whose guest requested publication and then died: the log carries
   * publication.requested → execution.started → execution.ended (outcome
   * lost), the workspace is still open, and the provider is recovery-capable
   * (its reap destroys the only copy of the un-pushed commits). */
  async function seedLostGuest(
    options: { settlePublication?: (slug: string) => Promise<void>; store?: BuildStore } = {},
  ): Promise<LossFixture> {
    const reapCalls: string[] = []
    const settleCalls: string[] = []
    const remote: WorkspaceProvider = {
      name: 'remote-test',
      preservation: async () => ({ outcome: 'preserved', heads: [] }),
      recovery: {
        fence: async () => ({ outcome: 'confirmed' }),
        async reap(handle) {
          reapCalls.push(handle.ref)
          return { outcome: 'confirmed', snapshots: { outcome: 'confirmed', deleted: 0 } }
        },
      },
      async provision(opts) {
        return {
          provider: 'remote-test',
          ref: 'sandbox-g1',
          path: '/remote/workspace',
          branch: opts.branch,
          base: { source: 'existing', sha: opts.revision ?? BASE },
        }
      },
      async release() {},
    }
    const h = harness({
      workspaceProvider: remote,
      ...(options.store !== undefined ? { store: options.store } : {}),
      ...(options.settlePublication !== undefined
        ? { settlePublication: options.settlePublication }
        : {}),
    })
    const slug = await seedBuild(h, {
      slug: 'lost-publication',
      workspaceRef: 'sandbox-g0',
      workspaceProvider: 'remote-test',
      attached: false,
    })
    await h.store.append(slug, {
      actor: KERNEL,
      type: 'publication.requested',
      payload: {
        operation: 'implement',
        branch: `ab/${slug}`,
        sha: SHA,
        round: 1,
        base: BASE,
        artifact: { kind: 'implement-notes', rev: 0 },
      },
    })
    const events = await h.store.getEvents(slug)
    const requestSeq = events.findLast((event) => event.type === 'publication.requested')!.seq
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'execution.started',
      payload: {
        provider: 'remote-test',
        workspaceRef: 'sandbox-g0',
        instance: 'guest-1',
      },
    })
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'execution.ended',
      payload: { instance: 'guest-1', workspaceRef: 'sandbox-g0', outcome: 'lost' },
    })
    return { h, slug, requestSeq, reapCalls, settleCalls }
  }

  test('forge scheduling deferrals park a reap without failing the tick or blocking sibling supervision', async () => {
    const { ForgeCooldown } = await import('../kernel/guarded-forge')
    const { ForgeRequestDeferred } = await import('../ports/forge-request-context')
    for (const signal of [new ForgeCooldown('cooldown'), new ForgeRequestDeferred('deferred')]) {
      let coolingDown = true
      const fixture = await seedLostGuest({
        settlePublication: async (slug) => {
          fixture.settleCalls.push(slug)
          if (coolingDown) throw signal
          await fixture.h.store.append(slug, {
            actor: DISPATCHER,
            type: 'implement.completed',
            payload: {
              round: 1,
              commits: { base: BASE, head: SHA },
              artifact: { kind: 'implement-notes', rev: 0 },
            },
          })
        },
      })
      const sibling = await seedBuild(fixture.h, { slug: 'sibling', attached: false })
      for (let attempt = 0; attempt < 2; attempt++) {
        await fixture.h.dispatcher.tick({ acceptNewWork: false })
        expect(fixture.reapCalls).toEqual([])
        const events = await fixture.h.store.getEvents(fixture.slug)
        expect(
          events.some((e) => e.type === 'publication.lost' || e.type === 'workspace.released'),
        ).toBe(false)
        expect(publicationPending(events)).toBe(true)
      }
      expect(fixture.h.launches).toContain(sibling)
      expect(fixture.h.launches).not.toContain(fixture.slug)
      coolingDown = false
      await fixture.h.dispatcher.tick({ acceptNewWork: false })
      await fixture.h.dispatcher.drainProvisioning()
      expect(fixture.reapCalls).toEqual(['sandbox-g0'])
      const events = await fixture.h.store.getEvents(fixture.slug)
      expect(events.some((e) => e.type === 'publication.lost')).toBe(false)
      expect(events.some((e) => e.type === 'implement.completed')).toBe(true)
    }
  })

  test('the loss shape (spec AC2): the reaped stale workspace records publication.lost first', async () => {
    const fixture = await seedLostGuest({
      settlePublication: async () => {
        fixture.settleCalls.push(fixture.slug)
        throw new Error('settlement cannot complete — the guest is gone')
      },
    })

    const report = await fixture.h.dispatcher.tick({ acceptNewWork: false })
    await fixture.h.dispatcher.drainProvisioning()
    expect(report.swept).toBe(1)

    // The trusted settlement was attempted first, while the workspace still
    // existed, and its failure did not block the durable loss record.
    expect(fixture.settleCalls).toEqual([fixture.slug])
    const events = await fixture.h.store.getEvents(fixture.slug)
    const lost = events.find((event) => event.type === 'publication.lost')
    const cleanup = events.find((event) => event.type === 'infrastructure.cleanup-attempted')
    const released = events.find((event) => event.type === 'workspace.released')
    expect(lost).toBeDefined()
    expect(released).toBeDefined()
    // Exact ordering: the loss record precedes the provider cleanup and the
    // release fact — the reaped workspace can never be the first notice.
    expect(lost!.seq).toBeGreaterThan(fixture.requestSeq)
    expect(cleanup !== undefined && lost!.seq < cleanup.seq).toBe(true)
    expect(released!.seq).toBeGreaterThan(lost!.seq)
    expect(lost!.payload).toEqual({
      request: fixture.requestSeq,
      operation: 'implement',
      branch: `ab/${fixture.slug}`,
      sha: SHA,
      reason: 'replacement',
    })
    // The reap destroyed the workspace only after the record was durable.
    expect(fixture.reapCalls).toEqual(['sandbox-g0'])
    // Recovery proceeds through the existing abandoned-publication flow: the
    // replacement environment is provisioned and the phase re-attached.
    expect(fixture.h.launches).toContain(fixture.slug)
    const provisioned = events.filter((event) => event.type === 'workspace.provisioned')
    expect(provisioned.at(-1)?.payload.ref).toBe('sandbox-g1')
  })

  test('a completed publication lets the release proceed without a loss record', async () => {
    const fixture = await seedLostGuest({
      settlePublication: async (slug) => {
        fixture.settleCalls.push(slug)
        await fixture.h.store.append(slug, {
          actor: DISPATCHER,
          type: 'implement.completed',
          payload: {
            round: 1,
            commits: { base: BASE, head: SHA },
            artifact: { kind: 'implement-notes', rev: 0 },
          },
        })
      },
    })

    await fixture.h.dispatcher.tick({ acceptNewWork: false })
    await fixture.h.dispatcher.drainProvisioning()

    expect(fixture.settleCalls).toEqual([fixture.slug])
    const events = await fixture.h.store.getEvents(fixture.slug)
    expect(events.some((event) => event.type === 'publication.lost')).toBe(false)
    expect(
      events.some(
        (event) => event.type === 'implement.completed' && event.payload.commits.head === SHA,
      ),
    ).toBe(true)
    expect(events.some((event) => event.type === 'workspace.released')).toBe(true)
  })

  test('a failed reap that retries appends no duplicate loss record', async () => {
    const fixture = await seedLostGuest({
      settlePublication: async () => {
        throw new Error('settlement cannot complete — the guest is gone')
      },
    })
    // First reap fails after the loss record is durable (a crash between the
    // record and the release); the next tick must retry the release without
    // recording the loss a second time.
    const store = fixture.h.store as MemoryBuildStore
    const originalAppend = store.append.bind(store)
    let reapFailed = false
    store.append = async (slug, event) => {
      if (event.type === 'infrastructure.cleanup-attempted' && !reapFailed) {
        reapFailed = true
        throw new Error('injected reap failure')
      }
      return originalAppend(slug, event)
    }

    await fixture.h.dispatcher.tick({ acceptNewWork: false })
    let events = await fixture.h.store.getEvents(fixture.slug)
    expect(events.some((event) => event.type === 'workspace.released')).toBe(false)
    expect(events.filter((event) => event.type === 'publication.lost')).toHaveLength(1)

    await fixture.h.dispatcher.tick({ acceptNewWork: false })
    await fixture.h.dispatcher.drainProvisioning()
    events = await fixture.h.store.getEvents(fixture.slug)
    expect(events.some((event) => event.type === 'workspace.released')).toBe(true)
    expect(events.filter((event) => event.type === 'publication.lost')).toHaveLength(1)
  })

  test('an abort release records the loss with the abort reason before workspace.released', async () => {
    const h = harness()
    const slug = await seedBuild(h, { slug: 'abort-loss', attached: false })
    await h.store.append(slug, {
      actor: KERNEL,
      type: 'publication.requested',
      payload: {
        operation: 'implement',
        branch: `ab/${slug}`,
        sha: SHA,
        round: 1,
        base: BASE,
        artifact: { kind: 'implement-notes', rev: 0 },
      },
    })
    await h.store.append(slug, {
      actor: humanActor('aron'),
      type: 'build.abort-requested',
      payload: { reason: 'wrong direction' },
    })

    const report = await h.dispatcher.tick({ acceptNewWork: false })
    expect(report.abandoned).toBe(1)
    const events = await h.store.getEvents(slug)
    const lost = events.find((event) => event.type === 'publication.lost')
    const released = events.find((event) => event.type === 'workspace.released')
    expect(lost).toBeDefined()
    expect(released?.payload).toMatchObject({ reason: 'abort' })
    expect(released!.seq).toBeGreaterThan(lost!.seq)
    expect(lost!.payload).toMatchObject({ operation: 'implement', sha: SHA, reason: 'abort' })
  })

  test('a failing loss record blocks the release: no reap, no workspace.released', async () => {
    class OutageStore extends MemoryBuildStore {
      constructor() {
        super({ clock: manualClock() })
      }

      override async append<T extends EventType>(
        slug: string,
        event: EventWrite<T>,
      ): Promise<EventEnvelope<T>> {
        if (event.type === 'publication.lost') {
          throw new Error('injected store outage on publication.lost')
        }
        return super.append(slug, event)
      }
    }
    const fixture = await seedLostGuest({
      store: new OutageStore(),
      settlePublication: async () => {
        throw new Error('settlement cannot complete — the guest is gone')
      },
    })

    // The guard's append failure is recorded against the build: the release
    // never proceeds past an unrecorded pending request, and the tick still
    // completes.
    await fixture.h.dispatcher.tick({ acceptNewWork: false })
    expect(fixture.reapCalls).toEqual([])
    const events = await fixture.h.store.getEvents(fixture.slug)
    expect(
      events.filter(
        (event) =>
          event.type === 'infrastructure.failed' &&
          event.payload.operation === 'reconcile' &&
          event.payload.cleanupPending &&
          /injected store outage on publication\.lost/.test(event.payload.error),
      ),
    ).toHaveLength(1)
    expect(events.some((event) => event.type === 'workspace.released')).toBe(false)
    expect(events.some((event) => event.type === 'infrastructure.cleanup-attempted')).toBe(false)
  })
})

describe('dispatcher — operator sandbox idle settlement (AUT-340)', () => {
  async function seedLiveSandbox(
    h: Harness,
    opts: { operator?: string; environmentId?: string; provider?: string } = {},
  ): Promise<void> {
    await h.store.ensureRepo(REPO)
    await h.store.appendRepo(REPO, {
      actor: humanActor('ops'),
      type: 'orchestrator.sandbox.provisioned',
      payload: {
        operator: opts.operator ?? 'ops',
        environmentId: opts.environmentId ?? 'env-1',
        provider: opts.provider ?? 'fake',
        workspacePath: '/env/path',
      },
    })
  }

  test('a live sandbox past the idle threshold is stopped with a dispatcher fact', async () => {
    const h = harness({ toml: '[orchestrator]\nenabled = true\n' })
    await seedLiveSandbox(h)
    h.clock.advance(31 * 60 * 1000)
    const report = await h.dispatcher.tick()
    const types = (await h.store.getRepoEvents(REPO)).map((event) => event.type)
    expect(types).toContain('orchestrator.sandbox.stopped')
    const stopped = (await h.store.getRepoEvents(REPO)).findLast(
      (event) =>
        event.type !== 'dispatcher.ticket-scan-completed' && event.type !== 'dispatcher.pass-state',
    )!
    expect(stopped.actor).toEqual({ kind: 'dispatcher' })
    expect(stopped.payload).toMatchObject({
      operator: 'ops',
      environmentId: 'env-1',
      reason: 'idle',
    })
    expect(report.sandboxIdleStops).toBe(1)
    expect(report.sandboxSettleFailures).toBe(0)
  })

  for (const change of ['activity', 'released', 'replaced', 'read-failed'] as const) {
    test(`idle settlement revalidates a sandbox ${change} mid-tick`, async () => {
      let hook: (() => Promise<void>) | undefined
      let rejectRead = false
      class HookStore extends MemoryBuildStore {
        override async getRepoBuildDigests(repo: string) {
          const pending = hook
          hook = undefined
          await pending?.()
          return super.getRepoBuildDigests(repo)
        }
        override async getRepo(repo: string) {
          if (rejectRead) throw new Error('decision read failed')
          return super.getRepo(repo)
        }
      }
      const storeClock = manualClock()
      const store = new HookStore({ clock: storeClock })
      const h = harness({
        store,
        toml: '[orchestrator]\nenabled = true\n',
      })
      await seedLiveSandbox(h)
      h.clock.advance(31 * 60_000)
      storeClock.advance(31 * 60_000)
      hook = async () => {
        if (change === 'read-failed') {
          rejectRead = true
          return
        }
        if (change === 'activity') {
          await store.appendRepo(REPO, {
            actor: humanActor('ops'),
            type: 'orchestrator.sandbox.activity',
            payload: { operator: 'ops', environmentId: 'env-1' },
          })
          return
        }
        await store.appendRepo(REPO, {
          actor: humanActor('ops'),
          type: 'orchestrator.sandbox.released',
          payload: {
            operator: 'ops',
            environmentId: 'env-1',
            snapshots: { outcome: 'unknown', error: 'released elsewhere' },
          },
        })
        if (change === 'replaced') await seedLiveSandbox(h, { environmentId: 'env-2' })
      }
      const report = await h.dispatcher.tick({ acceptNewWork: false })
      expect(report.sandboxIdleStops).toBe(0)
      expect(report.sandboxSettleFailures).toBe(change === 'read-failed' ? 1 : 0)
      expect(
        (await store.getRepoEvents(REPO)).some(
          (event) => event.type === 'orchestrator.sandbox.stopped',
        ),
      ).toBe(false)
    })
  }

  for (const idle of [false, true]) {
    test(`sandbox decision refresh is conditional on idleness: ${idle}`, async () => {
      const h = harness({ toml: '[orchestrator]\nenabled = true\n' })
      await seedLiveSandbox(h)
      h.clock.advance((idle ? 31 : 10) * 60_000)
      let reads = 0
      const getRepo = h.store.getRepo.bind(h.store)
      h.store.getRepo = async (repo) => {
        reads++
        return getRepo(repo)
      }
      const report = await h.dispatcher.tick({ acceptNewWork: false })
      // Initial sample, plus an impending stop and its append refresh when
      // idle, plus the first pass state's append refresh (#1493).
      expect(reads).toBe(idle ? 4 : 2)
      expect(report.sandboxIdleStops).toBe(idle ? 1 : 0)
      expect(
        (await h.store.getRepoEvents(REPO)).some(
          (event) => event.type === 'orchestrator.sandbox.stopped',
        ),
      ).toBe(idle)
    })
  }

  test('a hosted dispatcher settles an idle sandbox when [orchestrator] is unset', async () => {
    const h = harness({ orchestratorHost: 'hosted' })
    await seedLiveSandbox(h)
    h.clock.advance(31 * 60 * 1000)
    const report = await h.dispatcher.tick()
    expect(report.sandboxIdleStops).toBe(1)
  })

  // `disabled` leaves `[orchestrator]` unset on the default (local) host.
  for (const stage of ['disabled', 'capability-less'] as const) {
    test(`a ${stage} orchestrator sandbox stage is a no-op`, async () => {
      const h = harness(stage === 'disabled' ? {} : { toml: '[orchestrator]\nenabled = true\n' })
      if (stage === 'capability-less') {
        // The logical-mode fake hosts the capability; strip it to model a
        // provider without one.
        const bare = h.workspaces as unknown as Record<string, unknown>
        delete bare.orchestratorSandbox
      }
      await seedLiveSandbox(h)
      h.clock.advance(31 * 60 * 1000)
      const report = await h.dispatcher.tick()
      const types = (await h.store.getRepoEvents(REPO)).map((event) => event.type)
      expect(types).not.toContain('orchestrator.sandbox.stopped')
      expect(report.sandboxIdleStops).toBe(0)
    })
  }

  test('a stale-provider environment past the idle threshold gets its trail closed once with an unconfirmed release fact', async () => {
    const h = harness({ toml: '[orchestrator]\nenabled = true\n' })
    await seedLiveSandbox(h, { provider: 'other-provider' })
    const types = async () => (await h.store.getRepoEvents(REPO)).map((event) => event.type)
    // The idle gate still applies to stale-provider environments.
    h.clock.advance(10 * 60 * 1000)
    const inside = await h.dispatcher.tick()
    expect(await types()).not.toContain('orchestrator.sandbox.released')
    expect(inside.sandboxIdleStops).toBe(0)

    h.clock.advance(21 * 60 * 1000)
    const report = await h.dispatcher.tick()
    const last = (await h.store.getRepoEvents(REPO)).findLast(
      (event) =>
        event.type !== 'dispatcher.ticket-scan-completed' && event.type !== 'dispatcher.pass-state',
    )!
    expect(last.type).toBe('orchestrator.sandbox.released')
    expect(last.actor).toEqual({ kind: 'dispatcher' })
    expect(last.payload).toMatchObject({
      operator: 'ops',
      environmentId: 'env-1',
      snapshots: { outcome: 'unknown', error: expect.stringMatching(/provider/) },
    })
    expect(report.sandboxIdleStops).toBe(1)
    expect(report.sandboxSettleFailures).toBe(0)
    // Distinguish release from a confirmed stop: nothing was stopped through
    // a provider this dispatcher no longer owns.
    expect(await types()).not.toContain('orchestrator.sandbox.stopped')

    // Not duplicated on the next tick.
    h.clock.advance(31 * 60 * 1000)
    const second = await h.dispatcher.tick()
    expect(second.sandboxIdleStops).toBe(0)
    expect((await types()).filter((type) => type === 'orchestrator.sandbox.released')).toHaveLength(
      1,
    )
  })

  test('an absent environment closes the orphan trail with an unconfirmed release fact', async () => {
    const h = harness({ toml: '[orchestrator]\nenabled = true\n' })
    await seedLiveSandbox(h)
    const capability = h.workspaces.orchestratorSandbox!
    ;(capability as unknown as { stop: () => Promise<{ outcome: 'absent' }> }).stop = async () => ({
      outcome: 'absent',
    })
    h.clock.advance(31 * 60 * 1000)
    const report = await h.dispatcher.tick()
    const last = (await h.store.getRepoEvents(REPO)).findLast(
      (event) =>
        event.type !== 'dispatcher.ticket-scan-completed' && event.type !== 'dispatcher.pass-state',
    )!
    expect(last.type).toBe('orchestrator.sandbox.released')
    expect(last.actor).toEqual({ kind: 'dispatcher' })
    expect(last.payload).toMatchObject({
      operator: 'ops',
      environmentId: 'env-1',
      snapshots: { outcome: 'unknown', error: 'environment absent at idle settlement' },
    })
    expect(report.sandboxIdleStops).toBe(1)
  })

  test('an unsupported provider is skipped silently', async () => {
    const h = harness({ toml: '[orchestrator]\nenabled = true\n' })
    await seedLiveSandbox(h)
    const capability = h.workspaces.orchestratorSandbox!
    ;(capability as unknown as { stop: () => Promise<{ outcome: 'unsupported' }> }).stop =
      async () => ({ outcome: 'unsupported' })
    h.clock.advance(31 * 60 * 1000)
    const report = await h.dispatcher.tick()
    expect(report.sandboxIdleStops).toBe(0)
    expect((await h.store.getRepoEvents(REPO)).map((event) => event.type)).not.toContain(
      'orchestrator.sandbox.stopped',
    )
  })

  test('a contained settlement failure is reported and retried next tick', async () => {
    const h = harness({ toml: '[orchestrator]\nenabled = true\n' })
    await seedLiveSandbox(h)
    const capability = h.workspaces.orchestratorSandbox!
    let failing = true
    ;(capability as unknown as { stop: () => Promise<{ outcome: 'stopped' }> }).stop = async () => {
      if (failing) throw new Error('stop transport failed')
      return { outcome: 'stopped' }
    }
    h.clock.advance(31 * 60 * 1000)
    const failed = await h.dispatcher.tick()
    expect(failed.sandboxSettleFailures).toBe(1)
    expect(failed.sandboxIdleStops).toBe(0)
    expect(failed.janitorDiagnostics.some((line) => line.includes('idle settlement failed'))).toBe(
      true,
    )

    failing = false
    h.clock.advance(60 * 1000)
    const retried = await h.dispatcher.tick()
    expect(retried.sandboxIdleStops).toBe(1)
    expect(retried.sandboxSettleFailures).toBe(0)
  })
})

describe('dispatcher — missing-record journal reads (AUT-543)', () => {
  /** The settlement stages' journal reads must answer `[]` — not reject — on a
   * repository whose record does not yet exist: both stages route through the
   * shared missing-record helper (AUT-524), and a regression back to a raw
   * `getRepoStateEvents` (which rejects on an unknown repo) would abort the
   * tick. Pinned against the ensured-record case: both outcomes must be the
   * empty settlement a fresh store legitimately has. */
  test('a fresh store without a repository record settles nothing and reports cleanly', async () => {
    const h = harness({ toml: '[orchestrator]\nenabled = true\n' })
    // No `ensureRepo` anywhere — the store has neither a repository row nor a
    // journal, exactly the missing-record shape.
    expect(await h.store.getRepo(REPO)).toBeNull()
    h.clock.advance(31 * 60 * 1000) // past the idle threshold, nothing to settle
    const report = await h.dispatcher.tick()
    expect(report.settled).toBe(0)
    expect(report.sandboxIdleStops).toBe(0)
    expect(report.sandboxSettleFailures).toBe(0)
    expect(report.janitorFailed).toBe(0)
    expect(report.janitorDiagnostics).toEqual([])
    // And the ensured-record twin answers identically.
    await h.store.ensureRepo(REPO)
    const ensured = await h.dispatcher.tick()
    expect(ensured.sandboxIdleStops).toBe(0)
    expect(ensured.janitorFailed).toBe(0)
  })
})

describe('legacy repository defaults are inert', () => {
  test.each([true, false])(
    'legacy default %s neither fans out nor seeds claims',
    async (enabled) => {
      const h = harness({ tickets: [readyTicket('T-new')] })
      const slug = await seedAwaitingPr(h)
      h.forge.setPrState(1, { state: 'open', mergeable: true })
      await h.store.ensureRepo(REPO)
      await h.store.appendRepo(REPO, {
        actor: humanActor('old-operator'),
        type: 'dispatcher.auto-merge-default-set',
        payload: { enabled },
      })
      await h.dispatcher.tick()
      for (const record of await h.store.listBuilds()) {
        const events = await h.store.getEvents(record.slug)
        expect(
          events.some(
            (event) =>
              event.type === 'build.auto-merge-requested' ||
              event.type === 'build.auto-merge-cancelled' ||
              event.type === 'build.auto-merge-default-observed',
          ),
        ).toBe(false)
      }
      expect(h.forge.squashMergeCalls).toHaveLength(0)
      expect(reduceBuild(await h.store.getEvents(slug)).landing?.decision?.mode).toBe('consent')
    },
  )
})

describe('the dispatcher tick reads a bounded journal (AUT-489)', () => {
  /** Count the journal rows the store returns to the dispatcher. */
  function countingStore(store: BuildStore): { store: BuildStore; journalRows: () => number } {
    let rows = 0
    const target = store as unknown as Record<string, unknown>
    const proxy = new Proxy(target, {
      get(t, prop) {
        if (prop === 'getRepoStateEvents') {
          return async (repo: string) => {
            const events = await (
              t.getRepoStateEvents as (repo: string) => Promise<RepositoryEvent[]>
            ).call(t, repo)
            rows += events.length
            return events
          }
        }
        if (prop === 'getRepoEvents') {
          return async (...args: unknown[]) => {
            const events = await (
              t.getRepoEvents as (...a: unknown[]) => Promise<RepositoryEvent[]>
            ).call(t, ...args)
            rows += events.length
            return events
          }
        }
        const value = Reflect.get(t, prop, t)
        return typeof value === 'function' ? value.bind(t) : value
      },
    })
    return { store: proxy as unknown as BuildStore, journalRows: () => rows }
  }

  /** Seed `invocations` no-op dispatcher invocations (alternating
   * lease-held yields and no-ready-work completions) into the repository. */
  async function seedNoopInvocations(store: MemoryBuildStore, invocations: number): Promise<void> {
    await store.ensureRepo(REPO)
    const noopCounters = {
      merged: 0,
      closed: 0,
      conflicted: 0,
      abandoned: 0,
      discarded: 0,
      janitorFailed: 0,
      recovered: 0,
      dispatchFailed: 0,
      resumed: 0,
      swept: 0,
      dispatched: 0,
      authored: 0,
      bounced: 0,
      claimRaces: 0,
      invalidTickets: 0,
      dependencyBlocked: 0,
      harvestStarted: 0,
      harvestResumed: 0,
      harvestCompleted: 0,
      harvestEscalated: 0,
      harvestFailed: 0,
    }
    for (let index = 0; index < invocations; index += 1) {
      const run = `noop_${index}`
      await store.appendRepo(REPO, {
        actor: DISPATCHER,
        type: 'dispatcher.run-started',
        payload: {
          run,
          pid: 1,
          effectiveConfig: { kind: 'dispatcher-effective-config', rev: 0 },
          roleWarnings: [],
        },
      })
      if (index % 2 === 0) {
        await store.appendRepo(REPO, {
          actor: DISPATCHER,
          type: 'dispatcher.tick-yielded',
          payload: { run, holder: 'other' },
        })
      } else {
        await store.appendRepo(REPO, {
          actor: DISPATCHER,
          type: 'dispatcher.tick-completed',
          payload: {
            run,
            queued: 0,
            counters: noopCounters,
            janitorDiagnostics: [],
            ticketDiagnostics: [],
            dependencyDiagnostics: [],
          },
        })
      }
      await store.appendRepo(REPO, {
        actor: DISPATCHER,
        type: 'dispatcher.run-stopped',
        payload: { run, outcome: 'normal' as const },
      })
    }
  }

  test('a no-ready-work tick reads the same number of journal events at 1,000 and 2,000 invocations of history', async () => {
    const measured: number[] = []
    for (const invocations of [1_000, 2_000]) {
      const raw = new MemoryBuildStore()
      await seedNoopInvocations(raw, invocations)
      const counting = countingStore(raw)
      const h = harness({ tickets: [], store: counting.store })
      // The tick performs no claims and no launches; it only samples the
      // journal (controls, settlements, ready-scan brackets) and records its
      // own facts.
      const report = await h.dispatcher.tick()
      expect(report.dispatched).toBe(0)
      expect(report.queued).toBe(0)
      expect(h.launches).toEqual([])
      measured.push(counting.journalRows())
      // The tick still recorded its own facts under the new run.
      const tail = await raw.getRepoEvents(REPO)
      expect(tail.slice(-5).map((event) => event.type)).toEqual([
        'dispatcher.run-started',
        'dispatcher.tick-completed',
        'dispatcher.run-stopped',
        'dispatcher.ticket-scan-completed',
        // The first pass records its pass state (#1493).
        'dispatcher.pass-state',
      ])
    }
    // The bound does not depend on the invocation history length.
    expect(measured[0]).toBe(measured[1])
    expect(measured[0]).toBe(0)
  })
})

describe('Dispatcher freezes ticket assets at the claim (SPEC §6.3)', () => {
  const enc = (text: string) => new TextEncoder().encode(text)
  const file = (name: string, text: string) => ({
    kind: 'mock',
    name,
    layout: 'file' as const,
    entries: [{ type: 'file' as const, path: name, content: enc(text) }],
  })
  const pin = (name: string, revision: number, size: number) => ({
    kind: 'mock',
    name,
    revision,
    layout: 'file' as const,
    size,
    fileCount: 1,
    dirCount: 0,
  })

  test('claiming pins the exact current revisions in build.created', async () => {
    const h = harness({ tickets: [readyTicket('T-1')] })
    await h.store.putTicketAsset(REPO, 'T-1', file('a.png', 'one'))
    await h.store.putTicketAsset(REPO, 'T-1', file('a.png', 'three'))
    await h.store.putTicketAsset(REPO, 'T-1', file('b.png', 'bb'))
    await h.store.removeTicketAsset(REPO, 'T-1', 'mock', 'b.png')
    await h.store.putTicketAsset(REPO, 'T-2', file('other.png', 'x'))

    await h.dispatcher.tick()

    const events = await h.store.getEvents('add-rate-limiting')
    const created = events.find((event) => event.type === 'build.created')
    expect(created?.payload.assets).toEqual([pin('a.png', 1, 5)])
    expect(reduceBuild(events).pinnedAssets).toEqual([pin('a.png', 1, 5)])
  })

  test('edits made while a spec is being authored are not pinned', async () => {
    let store: BuildStore | undefined
    const h = harness({
      tickets: [readyTicket('T-1', { body: 'thin but groomed' })],
      authorSpec: async () => {
        await store!.putTicketAsset(REPO, 'T-1', file('a.png', 'replaced during authoring'))
        await store!.putTicketAsset(REPO, 'T-1', file('late.png', 'late'))
        return CONFORMING_BODY
      },
    })
    store = h.store
    await h.store.putTicketAsset(REPO, 'T-1', file('a.png', 'one'))

    await h.dispatcher.tick()

    const created = (await h.store.getEvents('add-rate-limiting')).find(
      (event) => event.type === 'build.created',
    )
    expect(created?.payload.assets).toEqual([pin('a.png', 0, 3)])
    const pinned = await h.store.getPinnedTicketAsset('add-rate-limiting', 'mock', 'a.png')
    const first = pinned?.entries[0]
    expect(first?.type === 'file' ? new TextDecoder().decode(first.content) : null).toBe('one')
  })

  test('hosted claim snapshots before authoring and resumes without the ticket service', async () => {
    const remote = new MemoryBuildStore()
    await remote.putTicketAsset(REPO, 'T-1', file('a.png', 'hosted'))
    let available = true
    const h = harness({
      tickets: [readyTicket('T-1', { body: 'thin' })],
      wrapTickets: (source) =>
        Object.assign(source, {
          name: 'hosted',
          assets: {
            listTicketAssets: async (...args: Parameters<BuildStore['listTicketAssets']>) => {
              if (!available) throw new Error('offline')
              return remote.listTicketAssets(...args)
            },
            getTicketAsset: remote.getTicketAsset.bind(remote),
          },
        }),
      authorSpec: async () => {
        await remote.removeTicketAsset(REPO, 'T-1', 'mock', 'a.png')
        available = false
        return CONFORMING_BODY
      },
    })
    await h.store.putTicketAsset(REPO, 'T-1', file('a.png', 'local'))
    await h.dispatcher.tick()
    const asset = await h.store.getPinnedTicketAsset('add-rate-limiting', 'mock', 'a.png')
    const entry = asset?.entries[0]
    expect(entry?.type === 'file' && new TextDecoder().decode(entry.content)).toBe('hosted')
    await h.dispatcher.tick()
    expect(await h.store.getPinnedTicketAsset('add-rate-limiting', 'mock', 'a.png')).toEqual(asset)
  })

  test('hosted snapshot failure never launches an incomplete build', async () => {
    const h = harness({
      tickets: [readyTicket('T-1')],
      wrapTickets: (source) =>
        Object.assign(source, {
          name: 'hosted',
          assets: {
            listTicketAssets: async () => {
              throw new Error('ticket assets offline')
            },
          },
        }),
    })
    await expect(h.dispatcher.tick()).rejects.toThrow('ticket assets offline')
    expect(await h.store.listBuilds()).toEqual([])
  })

  test('recovery after the record exists keeps the original pin', async () => {
    let launches = 0
    const h = harness({
      tickets: [readyTicket('T-1')],
      onLaunch: () => {
        launches += 1
        if (launches === 1) throw new Error('runner scheduler offline')
      },
    })
    await h.store.putTicketAsset(REPO, 'T-1', file('a.png', 'one'))
    await h.dispatcher.tick()
    expect(launches).toBe(1)

    await h.store.putTicketAsset(REPO, 'T-1', file('a.png', 'two'))
    await h.store.putTicketAsset(REPO, 'T-1', file('new.png', 'n'))
    await h.dispatcher.tick({ acceptNewWork: false })

    const events = await h.store.getEvents('add-rate-limiting')
    expect(events.filter((event) => event.type === 'build.created')).toHaveLength(1)
    expect(reduceBuild(events).pinnedAssets).toEqual([pin('a.png', 0, 3)])
  })

  test('a legacy record with an empty stream is reconstructed with the current assets', async () => {
    const h = harness({ tickets: [readyTicket('T-recover')] })
    const ticket = (await h.tickets.get('T-recover'))!
    await h.tickets.claim(ticket.ref.id)
    await h.store.createBuild({
      slug: 'legacy-empty',
      repo: REPO,
      ticket: ticket.ref,
      branch: 'ab/legacy-empty',
    })
    await h.store.putTicketAsset(REPO, 'T-recover', file('a.png', 'one'))

    await h.dispatcher.tick({ acceptNewWork: false })

    const events = await h.store.getEvents('legacy-empty')
    expect(reduceBuild(events).pinnedAssets).toEqual([pin('a.png', 0, 3)])
  })
})

// ── Tick reads only builds that still have work ──────────────────────────────

/** A memory store that counts the event rows `getEvents` returns per build, so
 * a tick's per-build read set can be asserted. Rows, not calls: the dispatcher's
 * repository view asks every held build for its tail each tick, and an empty
 * answer is not a read of that build's history. */
class ReadCountingStore extends MemoryBuildStore {
  readonly reads = new Map<string, number>()
  override async getEvents(...args: Parameters<MemoryBuildStore['getEvents']>) {
    const events = await super.getEvents(...args)
    if (events.length > 0) this.reads.set(args[0], (this.reads.get(args[0]) ?? 0) + events.length)
    return events
  }
  /** Distinct builds with rows read since the last call, clearing the counter. */
  drain(): string[] {
    const slugs = [...this.reads.keys()].sort()
    this.reads.clear()
    return slugs
  }
}

/** Counts every event row a read returns — builds, repository journal, and
 * the bounded journal subset — so a tick's total event traffic is assertable. */
class RowCountingStore extends MemoryBuildStore {
  rows = 0
  override async getEvents(...args: Parameters<MemoryBuildStore['getEvents']>) {
    const events = await super.getEvents(...args)
    this.rows += events.length
    return events
  }
  override async getRepoEvents(...args: Parameters<MemoryBuildStore['getRepoEvents']>) {
    const events = await super.getRepoEvents(...args)
    this.rows += events.length
    return events
  }
  override async getRepoStateEvents(...args: Parameters<MemoryBuildStore['getRepoStateEvents']>) {
    const events = await super.getRepoStateEvents(...args)
    this.rows += events.length
    return events
  }
  drainRows(): number {
    const rows = this.rows
    this.rows = 0
    return rows
  }
}

describe('Dispatcher incremental view reads (AUT-647)', () => {
  function rowHarness() {
    const store = new RowCountingStore({ clock: manualClock() })
    return { store, h: harness({ store }) }
  }

  test('a first tick and ticks after foreign events read zero event rows through the incremental view', async () => {
    const { store, h } = rowHarness()
    await store.ensureRepo(REPO)
    const live = await seedBuild(h, { slug: 'live' })
    const other = await seedBuild(h, { slug: 'other' })
    const done = await seedBuild(h, { slug: 'done' })
    await h.store.append(done, {
      actor: DISPATCHER,
      type: 'build.completed',
      payload: { outcome: 'abandoned' },
    })
    await h.dispatcher.tick({ acceptNewWork: false })
    expect(store.drainRows()).toBe(0)

    await h.dispatcher.tick({ acceptNewWork: false })
    await h.dispatcher.tick({ acceptNewWork: false })
    expect(store.drainRows()).toBe(0)

    // Another process appends: two build events and one journal setting.
    await h.store.append(live, { actor: DISPATCHER, type: 'dispatch.comment-posted', payload: {} })
    await h.store.append(other, { actor: DISPATCHER, type: 'dispatch.comment-posted', payload: {} })
    await h.store.appendRepo(REPO, {
      actor: humanActor('op'),
      type: 'dispatcher.intake-set',
      payload: { enabled: true },
    })
    store.drainRows()
    await h.dispatcher.tick({ acceptNewWork: false })
    expect(store.drainRows()).toBe(0)
    await h.dispatcher.tick({ acceptNewWork: false })
    expect(store.drainRows()).toBe(0)
  })

  test('a live foreign harvest execution withholds launch with zero idle rows, one observe per tick, and no extra facts sample', async () => {
    let observes = 0
    const provider = {
      name: 'fake-harvest',
      provision: async () => {
        throw new Error('not used')
      },
      release: async () => {},
      harvestExecution: {
        observe: async () => {
          observes += 1
          return { state: 'running' as const }
        },
      },
    } as unknown as WorkspaceProvider
    // Per-tick `repositoryFacts()` calls, counted on the view the dispatcher
    // samples; the gate must reuse the sample `triggerHarvest` already takes.
    const factsPerTick = async (open: boolean) => {
      const rows = new RowCountingStore({ clock: manualClock() })
      const view = new RepoViewStore(rows, { repo: REPO })
      let samples = 0
      const sample = view.repositoryFacts.bind(view)
      view.repositoryFacts = () => {
        samples += 1
        return sample()
      }
      let starts = 0
      const h = harness({
        store: view,
        workspaceProvider: provider,
        startHarvest: () => {
          starts += 1
        },
      })
      await view.ensureRepo(REPO)
      if (open)
        await view.appendRepo(REPO, {
          actor: DISPATCHER,
          type: 'harvest.execution.started',
          payload: {
            execution: 'host-harvest-i1',
            provider: 'fake-harvest',
            environmentId: 'autobuild-harvest-abc1234567',
            commandId: 'cmd-1',
          },
        })
      await view.appendRepo(REPO, {
        actor: KERNEL,
        type: 'harvest.started',
        payload: {
          run: 'harvest-open',
          observations: [{ build: 'origin', seq: 1 }],
          scan: { kind: 'harvest-scan', rev: 0 },
        },
      })
      await h.dispatcher.tick({ acceptNewWork: false })
      rows.drainRows()
      observes = 0
      samples = 0
      const ticks = 3
      for (let i = 0; i < ticks; i += 1) await h.dispatcher.tick({ acceptNewWork: false })
      return { rows: rows.drainRows(), samples: samples / ticks, starts, observes, ticks }
    }
    const baseline = await factsPerTick(false)
    expect(baseline.starts).toBeGreaterThan(0)
    const live = await factsPerTick(true)
    expect(live.rows).toBe(0)
    expect(live.starts).toBe(0)
    expect(live.observes).toBe(live.ticks)
    expect(live.samples).toBe(baseline.samples)
  })
})

describe('Dispatcher tick event reads', () => {
  function countingHarness(over: Parameters<typeof harness>[0] = {}) {
    const store = new ReadCountingStore({ clock: manualClock() })
    return { store, h: harness({ ...over, store }) }
  }

  const complete = (h: Harness, slug: string, outcome: 'merged' | 'abandoned' = 'abandoned') =>
    h.store.append(slug, { actor: DISPATCHER, type: 'build.completed', payload: { outcome } })

  test('settled terminal builds cost no event reads; only nonterminal builds are read', async () => {
    const { store, h } = countingHarness()
    const terminal: string[] = []
    for (let i = 0; i < 4; i += 1) {
      const slug = await seedBuild(h, { slug: `done-${i}` })
      await complete(h, slug, 'merged')
      terminal.push(slug)
    }
    for (let i = 0; i < 3; i += 1) {
      const slug = await seedBuild(h, { slug: `aborted-${i}` })
      await h.store.append(slug, { actor: KERNEL, type: 'build.aborted', payload: {} })
      await complete(h, slug)
      terminal.push(slug)
    }
    const live = ['live-a', 'live-b']
    for (const slug of live) await seedBuild(h, { slug })
    // A lease sweep with a zero TTL never reads a terminal build either.
    expect(await h.store.claimLease(terminal[0]!, 'old', 100)).toBe(true)
    await h.store.releaseLease(terminal[0]!, 'old')
    h.clock.advance(1_000)
    store.drain()

    await h.dispatcher.tick({ acceptNewWork: false })
    const read = store.drain()
    expect(read.filter((slug) => terminal.includes(slug))).toEqual([])
    expect(read.length).toBeLessThanOrEqual(live.length)
  })

  test('an aborted build is read until cleanup records build.completed, then not again', async () => {
    const { store, h } = countingHarness()
    const slug = await seedBuild(h, { slug: 'cleaning' })
    await h.store.append(slug, { actor: KERNEL, type: 'build.aborted', payload: {} })
    store.drain()

    const first = await h.dispatcher.tick({ acceptNewWork: false })
    expect(first.abandoned).toBe(1)
    expect(store.drain()).toEqual([])
    expect(reduceBuild(await h.store.getEvents(slug)).status).toBe('done')
    store.drain()

    await h.dispatcher.tick({ acceptNewWork: false })
    expect(store.drain()).toEqual([])
  })

  test('a done build with an unreclaimed attachment is read until the reclaim is recorded', async () => {
    const { store, h } = countingHarness({ prAttachments: true })
    const slug = await seedBuild(h, { slug: 'reclaim', workspace: false })
    await seedHostedPrAttachment(h, slug)
    await complete(h, slug)
    h.forge.failNextPrAttachmentReclaim('outage')
    store.drain()

    await h.dispatcher.tick({ acceptNewWork: false })
    expect(store.drain()).toEqual([])
    // The failed attempt left the reclaim pending: the view still holds the
    // build and retries it, but its log is already in memory — no rows read.
    await h.dispatcher.tick({ acceptNewWork: false })
    expect(store.drain()).toEqual([])
    expect(
      (await h.store.getEvents(slug)).filter((event) => event.type === 'pr-attachment.reclaimed'),
    ).toHaveLength(1)
    store.drain()

    await h.dispatcher.tick({ acceptNewWork: false })
    expect(store.drain()).toEqual([])
  })

  test('a terminal build with an open execution is still settled, then costs no reads', async () => {
    let state: 'running' | 'ended' = 'running'
    const execution: BuildExecution = {
      async start() {
        throw new Error('not used')
      },
      async observe() {
        return state === 'running' ? { state: 'running' } : { state: 'ended', exitCode: 0 }
      },
    }
    const provider: WorkspaceProvider = {
      name: 'remote-test',
      preservation: async () => ({ outcome: 'preserved', heads: [] }),
      recovery: {
        fence: async () => ({ outcome: 'confirmed' }),
        reap: async () => ({
          outcome: 'confirmed',
          snapshots: { outcome: 'confirmed', deleted: 0 },
        }),
      },
      buildExecution: execution,
      async provision() {
        throw new Error('not used')
      },
      async release() {},
    }
    const { store, h } = countingHarness({ workspaceProvider: provider })
    const slug = await seedBuild(h, { slug: 'open-exec', workspace: false })
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'execution.started',
      payload: {
        provider: 'remote-test',
        workspaceRef: 'sandbox-g0',
        instance: 'foreign-1',
        environmentId: 'sandbox-g0',
        sessionId: 'session-1',
        commandId: 'cmd-1',
      },
    })
    await complete(h, slug)
    // A settled terminal build alongside it: never read.
    const settled = await seedBuild(h, { slug: 'settled', workspace: false })
    await complete(h, settled)
    store.drain()

    expect((await h.dispatcher.tick({ acceptNewWork: false })).settled).toBe(0)
    expect(store.drain()).toEqual([])

    state = 'ended'
    expect((await h.dispatcher.tick({ acceptNewWork: false })).settled).toBe(1)
    // The held log already carried the open execution; settling appends
    // through the view, so nothing is read.
    expect(store.drain()).toEqual([])
    expect((await h.store.getEvents(slug)).at(-1)?.type).toBe('execution.ended')
    store.drain()

    await h.dispatcher.tick({ acceptNewWork: false })
    expect(store.drain()).toEqual([])
  })
})

// ── Reducer snapshots: the quiet second tick (AUT-648) ───────────────────────

describe('Dispatcher over reducer snapshots', () => {
  /** One entry per provider observation of a foreign execution. */
  const observations: string[] = []

  async function seededRepository() {
    observations.length = 0
    const { provider } = (() => {
      const execution: BuildExecution = {
        async start() {
          throw new Error('not used')
        },
        async observe() {
          observations.push('observed')
          return { state: 'running' as const }
        },
      }
      const provider: WorkspaceProvider = {
        name: 'remote-test',
        buildExecution: execution,
        async provision(opts) {
          return {
            provider: 'remote-test',
            ref: 'sandbox-g1',
            path: '/remote/workspace',
            branch: opts.branch,
            base: { source: 'existing', sha: opts.revision ?? BASE_SHA },
          }
        },
        async release() {},
      }
      return { provider }
    })()
    const store = new RowCountingStore({ clock: manualClock() })
    await store.ensureRepo(REPO)
    const first = harness({ store, workspaceProvider: provider })
    // A running build holding a live lease.
    const running = await seedBuild(first, { slug: 'running-one', attached: true })
    await store.claimLease(running, 'runner-1', 10_000_000)
    // A paused build.
    const paused = await seedBuild(first, { slug: 'paused-one', attached: true })
    await store.append(paused, { actor: KERNEL, type: 'build.paused', payload: {} } as never)
    // A foreign open execution the provider reports running, with a live lease
    // (the settlement stage observes it) and with an expired one (the lease
    // sweep does too).
    for (const [slug, ttl] of [
      ['foreign-live', 10_000_000],
      ['foreign-stale', 100],
    ] as const) {
      await seedBuild(first, {
        slug,
        workspaceRef: `sandbox-${slug}`,
        workspaceProvider: 'remote-test',
      })
      await store.append(slug, {
        actor: DISPATCHER,
        type: 'execution.started',
        payload: {
          provider: 'remote-test',
          workspaceRef: `sandbox-${slug}`,
          instance: `inst-${slug}`,
          environmentId: `sandbox-${slug}`,
          sessionId: 'session-1',
          commandId: `cmd-${slug}`,
        },
      })
      await store.claimLease(slug, `inst-${slug}`, ttl)
    }
    first.clock.advance(1_000)
    return { store, provider, first }
  }

  test('cold dispatchers over reducer snapshots read zero event rows and append only tick facts, before and after foreign events', async () => {
    const { store, provider, first } = await seededRepository()
    await first.dispatcher.tick({ acceptNewWork: false })
    const slugs = ['running-one', 'paused-one', 'foreign-live', 'foreign-stale']
    const before = await Promise.all(slugs.map((slug) => store.getEvents(slug)))
    const journalBefore = await store.getRepoEvents(REPO)
    store.rows = 0
    observations.length = 0
    const second = harness({ store, workspaceProvider: provider })
    second.clock.advance(1_000)
    await second.dispatcher.tick({ acceptNewWork: false })
    expect(store.rows).toBe(0)
    // Both settlement paths — the foreign pass and the stale-lease sweep —
    // asked the provider, and the answer cost no event row.
    expect(observations.length).toBeGreaterThanOrEqual(3)
    const after = await Promise.all(slugs.map((slug) => store.getEvents(slug)))
    expect(after.map((events) => events.map((event) => event.type))).toEqual(
      before.map((events) => events.map((event) => event.type)),
    )
    // The tick's own journal facts are the only appends.
    expect((await store.getRepoEvents(REPO)).length - journalBefore.length).toBeLessThanOrEqual(4)

    // M events between ticks cost a fresh dispatcher no rows either.
    const note = (summary: string) => ({
      actor: agentActor('implement', 's_test'),
      type: 'observation.recorded' as const,
      payload: { id: `o_${summary}`, kind: 'followup' as const, summary },
    })
    await store.append('running-one', note('a'))
    await store.append('running-one', note('b'))
    await store.append('paused-one', note('c'))
    await store.appendRepo(REPO, {
      actor: humanActor('op'),
      type: 'dispatcher.intake-set',
      payload: { enabled: true },
    })
    store.rows = 0
    const third = harness({ store, workspaceProvider: provider })
    third.clock.advance(1_000)
    await third.dispatcher.tick({ acceptNewWork: false })
    expect(store.rows).toBe(0)
  })
})

describe('provider-neutral intake rate limits', () => {
  const CAPACITY_2 = 'capacity = 2\n[tickets]\nsource = "file"\nreadyState = "Ready"'
  test('a later dependency rate limit prevents all claims and recovers next tick', async () => {
    let limited = true
    const error = new TicketSourceRateLimitError('fake', 1_800_000_120_000)
    const h = harness({
      tickets: [
        readyTicket('T-1', { title: 'Resolved work', blockedBy: ['T-7'] }),
        readyTicket('T-2', { title: 'Blocked work', blockedBy: ['T-9'] }),
        readyTicket('T-3', { title: 'Limited work', blockedBy: ['T-8'] }),
      ],
      toml: CAPACITY_2,
      wrapTickets: (source) => {
        const list = source.listReady.bind(source)
        source.listReady = async (criteria) => {
          const result = await list(criteria)
          return {
            ...result,
            tickets: result.tickets.map((ticket) =>
              ticket.ref.id === 'T-1' ? { ...ticket, blockersResolved: true } : ticket,
            ),
          }
        }
        const original = source.dependencyStates.bind(source)
        source.dependencyStates = async (ids) => {
          expect(ids).not.toContain('T-7')
          if (ids.includes('T-8') && limited) throw error
          return original(ids)
        }
        return source
      },
    })
    await expect(h.dispatcher.tick()).rejects.toBe(error)
    expect(h.tickets.claims).toEqual([])
    expect(h.tickets.transitions).toEqual([])
    expect(h.tickets.comments).toEqual([])
    expect(h.launches).toEqual([])
    expect(await h.store.listBuilds()).toEqual([])
    limited = false
    const report = await h.dispatcher.tick()
    expect(report.dispatched).toBe(1)
    expect(report.dependencyBlocked).toBe(2)
  })

  for (const firstOperation of ['dependency', 'listing']) {
    test(`alternating cooldown failures retain one episode starting at ${firstOperation}`, async () => {
      const store = new MemoryBuildStore()
      let mode = firstOperation
      const make = () =>
        harness({
          store,
          tickets: [readyTicket('T-1', { blockedBy: ['T-9'] })],
          wrapTickets: (source) => {
            const list = source.listReady.bind(source)
            source.listReady = async (criteria) => {
              if (mode === 'listing')
                throw new TicketSourceRateLimitError('fake', 1_800_000_120_000)
              return list(criteria)
            }
            source.dependencyStates = async () => {
              if (mode === 'dependency')
                throw new TicketSourceRateLimitError('fake', 1_800_000_180_000)
              return [{ id: 'T-9', exists: true, resolved: false, blockedBy: [] }]
            }
            return source
          },
        })
      const first = make()
      await expect(first.dispatcher.tick()).rejects.toBeInstanceOf(TicketSourceRateLimitError)
      expect(await store.listBuilds()).toEqual([])
      for (const next of ['dependency', 'listing', 'dependency', 'listing']) {
        mode = next
        await expect(first.dispatcher.tick()).rejects.toBeInstanceOf(TicketSourceRateLimitError)
      }
      const episodes = async () =>
        (await store.getRepoEvents(REPO)).filter(
          (event) =>
            event.type === 'dispatcher.ticket-source-degraded' ||
            event.type === 'dispatcher.ticket-source-recovered',
        )
      expect((await episodes()).map((event) => event.type)).toEqual([
        'dispatcher.ticket-source-degraded',
      ])
      // Replaying the journal must retain the strictest observed recovery
      // requirement, including when the episode began at the ready listing.
      const restarted = make()
      mode = 'healthy'
      await restarted.dispatcher.observeReady()
      expect((await episodes()).map((event) => event.type)).toEqual([
        'dispatcher.ticket-source-degraded',
      ])
      await restarted.dispatcher.tick()
      await restarted.dispatcher.tick()
      expect((await episodes()).map((event) => event.type)).toEqual([
        'dispatcher.ticket-source-degraded',
        'dispatcher.ticket-source-recovered',
      ])
      expect(first.tickets.claims).toEqual([])
      expect(restarted.tickets.claims).toEqual([])
    })
  }

  test('dependency degradation deduplicates across restart and observation, then recovers once', async () => {
    let mode = 'limited'
    const store = new MemoryBuildStore()
    const make = () =>
      harness({
        store,
        tickets: [readyTicket('T-1', { blockedBy: ['T-9'] })],
        wrapTickets: (source) => {
          source.dependencyStates = async () => {
            if (mode === 'limited') throw new TicketSourceRateLimitError('fake', 1_800_000_120_000)
            if (mode === 'broken') throw new Error('provider exploded')
            return [{ id: 'T-9', exists: true, resolved: false, blockedBy: [] }]
          }
          return source
        },
      })
    const first = make()
    await expect(first.dispatcher.tick()).rejects.toBeInstanceOf(TicketSourceRateLimitError)
    await expect(first.dispatcher.tick()).rejects.toBeInstanceOf(TicketSourceRateLimitError)
    const restarted = make()
    await restarted.dispatcher.observeReady()
    await expect(restarted.dispatcher.tick()).rejects.toBeInstanceOf(TicketSourceRateLimitError)
    mode = 'broken'
    expect((await restarted.dispatcher.tick()).dependencyCheckFailed).toBe(1)
    const lifecycle = async () =>
      (await store.getRepoEvents(REPO)).filter((event) =>
        event.type.startsWith('dispatcher.ticket-source-'),
      )
    expect((await lifecycle()).map((event) => event.type)).toEqual([
      'dispatcher.ticket-source-degraded',
    ])
    mode = 'healthy'
    await restarted.dispatcher.tick()
    await restarted.dispatcher.tick()
    expect((await lifecycle()).map((event) => event.type)).toEqual([
      'dispatcher.ticket-source-degraded',
      'dispatcher.ticket-source-recovered',
    ])
    expect(restarted.tickets.claims).toEqual([])
  })

  test('a failed recovery append propagates and the next observation retries it once', async () => {
    const backing = new MemoryBuildStore()
    let rejectRecovery = true
    const store = new Proxy(backing, {
      get(target, key) {
        if (key === 'appendRepo')
          return async (...args: Parameters<MemoryBuildStore['appendRepo']>) => {
            if (args[1].type === 'dispatcher.ticket-source-recovered' && rejectRecovery)
              throw new Error('journal unavailable')
            return target.appendRepo(...args)
          }
        const value = Reflect.get(target, key, target)
        return typeof value === 'function' ? value.bind(target) : value
      },
    })
    let limited = true
    const h = harness({
      store,
      wrapTickets: (source) => {
        const original = source.listReady.bind(source)
        source.listReady = async (criteria) => {
          if (limited) throw new TicketSourceRateLimitError('fake', 1_800_000_120_000)
          return original(criteria)
        }
        return source
      },
    })
    await expect(h.dispatcher.observeReady()).rejects.toBeInstanceOf(TicketSourceRateLimitError)
    limited = false
    await expect(h.dispatcher.observeReady()).rejects.toThrow('journal unavailable')
    expect((await backing.getRepoEvents(REPO)).map((event) => event.type)).toEqual([
      'dispatcher.ticket-source-degraded',
    ])
    rejectRecovery = false
    await h.dispatcher.observeReady()
    await h.dispatcher.observeReady()
    expect((await backing.getRepoEvents(REPO)).map((event) => event.type)).toEqual([
      'dispatcher.ticket-source-degraded',
      'dispatcher.ticket-source-recovered',
      'dispatcher.ticket-scan-completed',
    ])
  })

  test('ordinary ready scan failure is durable and observation recovers it', async () => {
    let broken = true
    const h = harness({
      wrapTickets: (source) => {
        const original = source.listReady.bind(source)
        source.listReady = async (criteria) => {
          if (broken) throw new Error('source unavailable')
          return original(criteria)
        }
        return source
      },
    })
    await expect(h.dispatcher.observeReady()).rejects.toThrow('source unavailable')
    await expect(h.dispatcher.observeReady()).rejects.toThrow('source unavailable')
    broken = false
    await h.dispatcher.observeReady()
    await h.dispatcher.observeReady()
    expect((await h.store.getRepoEvents(REPO)).map((event) => event.type)).toEqual([
      'dispatcher.ticket-source-degraded',
      'dispatcher.ticket-source-recovered',
      'dispatcher.ticket-scan-completed',
    ])
  })

  test('a preflight deadline stops graph traversal and leaves all claims for next tick', async () => {
    let h!: Harness
    let reads = 0
    h = harness({
      tickets: [readyTicket('T-1'), readyTicket('T-2', { blockedBy: ['T-9'] })],
      toml: CAPACITY_2,
      wrapTickets: (source) => {
        source.dependencyStates = async () => {
          reads += 1
          h.clock.advance(60_000)
          return [{ id: 'T-9', exists: true, resolved: false, blockedBy: ['T-8'] }]
        }
        return source
      },
    })
    const report = await h.dispatcher.tick({ deadlineAt: h.clock().getTime() + 1000 })
    expect(reads).toBe(1)
    expect(report.dispatched).toBe(0)
    expect(report.dependencyBlocked).toBe(0)
    expect(h.tickets.claims).toEqual([])
    expect(await h.store.listBuilds()).toEqual([])
  })
})

describe('durable ticket scan cadence', () => {
  for (const observation of [false, true]) {
    test(`unchanged intervals survive cold dispatchers (${observation ? 'observation' : 'admission'})`, async () => {
      const tickets = observation ? [readyTicket('standing')] : []
      let h = counted({ tickets, toml: 'ticketScanIntervalSeconds = 120' })
      let scans = 0
      const invoke = () => (observation ? h.dispatcher.observeReady() : h.dispatcher.tick())
      expect((await invoke()).queued).toBe(observation ? 1 : 0)
      scans += h.scans()
      const initial = (await h.store.getRepoEvents(REPO)).filter(
        (e) => e.type === 'dispatcher.ticket-scan-completed',
      )
      expect(initial).toHaveLength(1)
      for (let interval = 0; interval < 3; interval++) {
        const store = h.store
        const time = h.clock().getTime()
        h = counted({ store, tickets, toml: 'ticketScanIntervalSeconds = 120' })
        h.clock.set(new Date(time + 60_000).toISOString())
        expect((await invoke()).queued).toBe(observation ? 1 : 0)
        expect(h.scans()).toBe(0)
        // Only the first probe falls inside the journal measurement's interval.
        expect(h.cadenceReads()).toBe(interval === 0 ? 0 : 1)
        h.clock.advance(60_000)
        expect((await invoke()).queued).toBe(observation ? 1 : 0)
        expect(h.scans()).toBe(1)
        expect(h.cadenceReads()).toBe(interval === 0 ? 1 : 2)
        scans += h.scans()
      }
      expect(scans).toBe(4)
      expect(
        (await h.store.getRepoEvents(REPO)).filter(
          (e) => e.type === 'dispatcher.ticket-scan-completed',
        ),
      ).toEqual(initial)
    })
  }

  test('each outcome field change is recorded and can change back', async () => {
    const fields = [
      ['queued', 1],
      ['invalidTickets', 1],
      ['dependencyBlocked', 1],
      ['creationWithheld', 1],
      ['ticketDiagnostics', ['changed']],
      ['dependencyDiagnostics', ['changed']],
      ['creationDiagnostics', ['changed']],
      ['readinessFingerprint', 'changed'],
      ['criteriaFingerprint', 'changed'],
      ['mode', 'admission'],
    ] as const
    const h = counted()
    await h.dispatcher.observeReady()
    const scans = async () =>
      (await h.store.getRepoEvents(REPO)).filter(
        (e) => e.type === 'dispatcher.ticket-scan-completed',
      )
    const [initial] = await scans()
    if (initial?.type !== 'dispatcher.ticket-scan-completed') throw new Error('missing scan')
    for (const [index, [field, value]] of fields.entries()) {
      const latest = (await scans()).at(-1)
      if (latest?.type !== 'dispatcher.ticket-scan-completed') throw new Error('missing scan')
      await h.store.appendRepo(REPO, {
        actor: DISPATCHER,
        type: 'dispatcher.ticket-scan-completed',
        payload: { ...latest.payload, [field]: value },
      })
      h.clock.advance(60_000)
      await h.dispatcher.observeReady()
      const events = await scans()
      expect(events, `${field} change`).toHaveLength(3 + 2 * index)
      expect(events.at(-1)?.payload, `${field} change back`).toEqual({
        ...initial.payload,
        startedAt: h.clock().toISOString(),
      })
    }
    h.clock.advance(60_000)
    await h.dispatcher.observeReady()
    expect(await scans()).toHaveLength(1 + 2 * fields.length)
  })

  test('standing diagnostics compare retained text and order, after truncation', async () => {
    let diagnostics = Array.from({ length: 1001 }, (_, i) => `diagnostic ${i}`)
    const h = harness({
      wrapTickets(source) {
        source.listReady = async () => ({ tickets: [], diagnostics })
        return source
      },
    })
    const events = async () =>
      (await h.store.getRepoEvents(REPO)).filter(
        (e) => e.type === 'dispatcher.ticket-scan-completed',
      )
    await h.dispatcher.observeReady()
    h.clock.advance(60_000)
    diagnostics[1000] = 'outside journal limit'
    await h.dispatcher.observeReady()
    expect(await events()).toHaveLength(1)
    h.clock.advance(60_000)
    diagnostics[0] = 'new text, equal totals'
    await h.dispatcher.observeReady()
    expect(await events()).toHaveLength(2)
    h.clock.advance(60_000)
    diagnostics = [diagnostics[1]!, diagnostics[0]!, ...diagnostics.slice(2)]
    await h.dispatcher.observeReady()
    expect(await events()).toHaveLength(3)
    h.clock.advance(60_000)
    const cold = harness({ store: h.store })
    cold.clock.set(h.clock().toISOString())
    const restored = await cold.dispatcher.tick({ acceptNewWork: false })
    expect(restored.invalidTickets).toBe(1001)
    expect(restored.ticketDiagnostics).toEqual(diagnostics.slice(0, 1000))
  })

  test('an appended outcome survives a cadence write failure without a duplicate on recovery', async () => {
    const h = counted()
    const put = h.store.putScanCadence.bind(h.store)
    h.store.putScanCadence = async () => {
      throw new Error('cache unavailable')
    }
    await expect(h.dispatcher.observeReady()).rejects.toThrow('cache unavailable')
    h.store.putScanCadence = put
    const cold = counted({ store: h.store })
    cold.clock.advance(60_000)
    await cold.dispatcher.observeReady()
    expect(
      (await h.store.getRepoEvents(REPO)).filter(
        (e) => e.type === 'dispatcher.ticket-scan-completed',
      ),
    ).toHaveLength(1)
    expect(await h.store.getScanCadence(REPO)).not.toBeNull()
  })

  test('stale cadence cannot hide a canonical change; cache failures retry without duplicate outcomes', async () => {
    const h = counted()
    await h.dispatcher.tick()
    const cadence = (await h.store.getScanCadence(REPO))!
    await h.store.putScanCadence(REPO, { ...cadence, scanSeq: cadence.scanSeq + 100 })
    // A missing/mismatched row falls back to the fact; it never replays history.
    h.clock.advance(60_000)
    const put = h.store.putScanCadence.bind(h.store)
    h.store.putScanCadence = async () => {
      throw new Error('cache unavailable')
    }
    await expect(h.dispatcher.tick()).rejects.toThrow('cache unavailable')
    h.store.putScanCadence = put
    await h.dispatcher.tick()
    expect(h.scans()).toBe(3)
    expect((await h.store.getScanCadence(REPO))?.scanSeq).toBe(cadence.scanSeq)
    expect(
      (await h.store.getRepoEvents(REPO)).filter(
        (e) => e.type === 'dispatcher.ticket-scan-completed',
      ),
    ).toHaveLength(1)
  })

  function counted(options: Parameters<typeof harness>[0] = {}) {
    let scans = 0
    let cadenceReads = 0
    const clock = options.clock ?? manualClock()
    const base = options.store ?? new MemoryBuildStore({ clock })
    const store = new Proxy(base, {
      get(target, key) {
        if (key === 'getScanCadence')
          return (repo: string) => {
            cadenceReads++
            return target.getScanCadence(repo)
          }
        const value = Reflect.get(target, key, target)
        return typeof value === 'function' ? value.bind(target) : value
      },
    })
    const h = harness({
      ...options,
      clock,
      store,
      wrapTickets(source) {
        const original = source.listReady.bind(source)
        source.listReady = async (...args) => {
          scans++
          return original(...args)
        }
        return source
      },
    })
    return {
      ...h,
      scans: () => scans,
      cadenceReads: () => cadenceReads,
      /** Reads the row without counting it as a dispatcher read. */
      cadence: () => base.getScanCadence(REPO),
    }
  }

  const scanEvents = async (h: { store: BuildStore }) =>
    (await h.store.getRepoEvents(REPO)).filter((e) => e.type === 'dispatcher.ticket-scan-completed')

  test('the journal measurement alone defers an observation without a cadence read', async () => {
    const h = counted()
    await h.dispatcher.observeReady()
    expect(h.scans()).toBe(1)
    const reads = h.cadenceReads()
    for (let i = 0; i < 5; i++) {
      h.clock.advance(10_000)
      await h.dispatcher.observeReady()
    }
    expect(h.cadenceReads()).toBe(reads)
    expect(h.scans()).toBe(1)
    h.clock.advance(10_000)
    await h.dispatcher.observeReady()
    expect(h.cadenceReads()).toBe(reads + 1)
    expect(h.scans()).toBe(2)
  })

  test('a missing cadence row defers inside the journal interval and scans at its end', async () => {
    const h = counted()
    h.store.putScanCadence = async () => {}
    await h.dispatcher.tick()
    h.clock.advance(30_000)
    await h.dispatcher.tick()
    expect(h.cadenceReads()).toBe(1)
    expect(h.scans()).toBe(1)
    h.clock.advance(30_000)
    await h.dispatcher.tick()
    expect(h.cadenceReads()).toBe(2)
    expect(h.scans()).toBe(2)
    expect(await h.cadence()).toBeNull()
    expect(await scanEvents(h)).toHaveLength(1)
  })

  test('an invalid row never shortens deferral; forced changes still consult and scan', async () => {
    let config = parseConfig(withReadyState(''))
    const h = counted({ getConfig: () => config })
    await seedBuild(h, { slug: 'signal' })
    await h.dispatcher.tick()
    const cadence = (await h.cadence())!
    await h.store.putScanCadence(REPO, { ...cadence, scanSeq: cadence.scanSeq + 100 })
    h.clock.advance(30_000)
    await h.dispatcher.tick()
    expect(h.cadenceReads()).toBe(1)
    expect(h.scans()).toBe(1)
    await h.store.append('signal', {
      actor: DISPATCHER,
      type: 'build.completed',
      payload: { outcome: 'merged' },
    })
    await h.dispatcher.tick()
    expect(h.cadenceReads()).toBe(2)
    expect(h.scans()).toBe(2)
    config = { ...config, tickets: { ...config.tickets, readyState: 'Other' } }
    await h.dispatcher.tick()
    expect(h.cadenceReads()).toBe(3)
    expect(h.scans()).toBe(3)
    // An observation measurement never defers the admission that follows it.
    config = parseConfig(withReadyState(''))
    await h.dispatcher.observeReady()
    expect(h.cadenceReads()).toBe(4)
    expect(h.scans()).toBe(4)
    await h.dispatcher.tick()
    expect(h.cadenceReads()).toBe(5)
    expect(h.scans()).toBe(5)
  })

  test('clock regression: a future-dated row is consulted one interval after the measurement', async () => {
    const h = counted()
    await h.dispatcher.tick()
    const anchor = h.clock().getTime()
    const cadence = (await h.cadence())!
    await h.store.putScanCadence(REPO, {
      ...cadence,
      startedAt: new Date(anchor + 300_000).toISOString(),
    })
    h.clock.set(new Date(anchor + 10_000).toISOString())
    await h.dispatcher.tick()
    h.clock.set(new Date(anchor + 59_999).toISOString())
    await h.dispatcher.tick()
    expect(h.cadenceReads()).toBe(1)
    expect(h.scans()).toBe(1)
    h.clock.set(new Date(anchor + 60_000).toISOString())
    await h.dispatcher.tick()
    expect(h.cadenceReads()).toBe(2)
    expect(h.scans()).toBe(2)
    // The rollback write was accepted, so cadence resumes from the current clock.
    expect((await h.cadence())?.startedAt).toBe(h.clock().toISOString())
    expect(await scanEvents(h)).toHaveLength(1)
  })

  test('first scan, exact boundary, full capacity, cached depth and per-tick actions', async () => {
    let harvests = 0
    const h = counted({
      tickets: [readyTicket('one'), readyTicket('two')],
      startHarvest: () => {
        harvests++
      },
    })
    expect((await h.dispatcher.tick()).queued).toBe(1)
    // The journal measurement alone defers admission without a cadence read.
    const reads = h.cadenceReads()
    for (let i = 1; i <= 5; i++) {
      h.clock.advance(10_000)
      const report = await h.dispatcher.tick()
      expect(report.queued).toBe(1)
      expect(report.dispatched).toBe(0)
    }
    expect(h.scans()).toBe(1)
    expect(h.cadenceReads()).toBe(reads)
    expect(harvests).toBeGreaterThan(0)
    h.clock.advance(10_000)
    expect((await h.dispatcher.tick()).queued).toBe(1)
    expect(h.scans()).toBe(2)
    expect(h.cadenceReads()).toBe(reads + 1)
    expect(h.tickets.claims).toEqual(['one'])
  })

  test('direct grooming waits for a fresh scheduled scan; cold reconstruction keeps depth', async () => {
    const h = counted({ tickets: [readyTicket('one', { state: 'Triage' })] })
    await h.dispatcher.tick()
    await h.tickets.transition('one', 'Ready')
    h.clock.advance(59_999)
    expect((await h.dispatcher.tick()).dispatched).toBe(0)
    expect(h.tickets.claims).toEqual([])
    h.clock.advance(1)
    expect((await h.dispatcher.tick()).dispatched).toBe(1)
    expect(h.tickets.claims).toEqual(['one'])
    const cold = counted({ store: h.store })
    cold.clock.set(h.clock().toISOString())
    expect((await cold.dispatcher.tick({ acceptNewWork: false })).queued).toBe(0)
    expect(cold.scans()).toBe(0)
  })

  for (const type of ['pr.merged', 'pr.closed', 'build.completed', 'build.aborted'] as const) {
    test(`${type} forces a scan once, even with equal timestamps`, async () => {
      const h = counted()
      await seedBuild(h, { slug: 'signal' })
      await h.dispatcher.tick()
      await h.store.append('signal', {
        actor: DISPATCHER,
        type,
        payload:
          type === 'build.completed'
            ? { outcome: 'merged' }
            : type === 'pr.merged'
              ? { sha: 'merged-sha' }
              : {},
      } as EventWrite)
      await h.dispatcher.tick()
      expect(h.scans()).toBe(2)
      await h.dispatcher.tick()
      expect(h.scans()).toBe(2)
      if (type === 'build.aborted') {
        await h.store.append('signal', {
          actor: DISPATCHER,
          type: 'build.completed',
          payload: { outcome: 'abandoned' },
        })
        await h.dispatcher.tick()
        expect(h.scans()).toBe(3)
      }
    })
  }

  test('a legacy fingerprint refreshes once and quiet writes keep the readiness head unchanged', async () => {
    const h = counted()
    await seedBuild(h, { slug: 'quiet' })
    await h.dispatcher.observeReady()
    const latest = (await scanEvents(h)).at(-1)!
    if (latest.type !== 'dispatcher.ticket-scan-completed') throw new Error('missing scan')
    await h.store.appendRepo(REPO, {
      actor: DISPATCHER,
      type: latest.type,
      payload: { ...latest.payload, readinessFingerprint: 'legacy-digest-hash' },
    })
    const cold = counted({ store: h.store, clock: h.clock })
    await cold.dispatcher.observeReady()
    expect(cold.scans()).toBe(1)
    await h.store.append('quiet', {
      actor: humanActor('operator'),
      type: 'build.priority-set',
      payload: { priority: 'urgent' },
    } as EventWrite)
    await cold.dispatcher.observeReady()
    expect(cold.scans()).toBe(1)
  })

  test('observation shares cadence but never suppresses admission; cold reads retain nonzero depth', async () => {
    const h = counted({ tickets: [readyTicket('one')] })
    expect((await h.dispatcher.observeReady()).queued).toBe(1)
    await h.dispatcher.observeReady()
    expect((await h.dispatcher.tick({ acceptNewWork: false })).queued).toBe(1)
    expect(h.scans()).toBe(1)
    const cold = counted({ store: h.store, tickets: [readyTicket('one')] })
    expect((await cold.dispatcher.observeReady()).queued).toBe(1)
    expect(cold.scans()).toBe(0)
    expect((await cold.dispatcher.tick()).dispatched).toBe(1)
    expect(cold.scans()).toBe(1)
  })

  test('config interval reload, tick floor, changed criteria and future measurement', async () => {
    let config = parseConfig(withReadyState('ticketScanIntervalSeconds = 120'))
    const h = counted({ getConfig: () => config })
    await h.dispatcher.tick()
    h.clock.advance(60_000)
    await h.dispatcher.tick()
    expect(h.scans()).toBe(1)
    config = { ...config, ticketScanIntervalSeconds: 60 }
    await h.dispatcher.tick()
    expect(h.scans()).toBe(2)
    config = { ...config, ticketScanIntervalSeconds: 1 }
    h.clock.advance(10_000)
    await h.dispatcher.tick()
    expect(h.scans()).toBe(3)
    config = { ...config, tickets: { ...config.tickets, readyState: 'Other' } }
    await h.dispatcher.tick()
    expect(h.scans()).toBe(4)
    h.clock.advance(-1_000)
    await h.dispatcher.tick()
    expect(h.scans()).toBe(5)
  })

  test('same-repository blocker resolution triggers a fresh dependency read and claim', async () => {
    const h = counted({
      toml: 'capacity = 2',
      tickets: [
        readyTicket('dependent', { blockedBy: ['blocker'] }),
        readyTicket('blocker', { state: 'Doing' }),
      ],
    })
    await seedBuild(h, { slug: 'blocker-build', ticketId: 'blocker' })
    expect((await h.dispatcher.tick()).dependencyBlocked).toBe(1)
    expect(h.tickets.dependencyQueries).toEqual([['blocker']])
    await h.tickets.transition('blocker', 'Done')
    await h.store.append('blocker-build', {
      actor: DISPATCHER,
      type: 'build.completed',
      payload: { outcome: 'merged' },
    })
    expect((await h.dispatcher.tick()).dispatched).toBe(1)
    expect(h.tickets.dependencyQueries).toEqual([['blocker'], ['blocker']])
    expect(h.tickets.claims).toEqual(['dependent'])
  })

  test('foreign and irrelevant build facts do not force scans; facts during a listing remain pending', async () => {
    const h = counted()
    await seedBuild(h, { slug: 'local-signal' })
    await seedBuild(h, { slug: 'foreign-signal', repo: '/other' })
    await h.dispatcher.tick()
    await h.store.append('foreign-signal', {
      actor: DISPATCHER,
      type: 'build.completed',
      payload: { outcome: 'merged' },
    })
    await h.store.append('local-signal', { actor: KERNEL, type: 'build.paused', payload: {} })
    await h.dispatcher.tick()
    expect(h.scans()).toBe(1)
    const list = h.tickets.listReady.bind(h.tickets)
    let changed = false
    h.tickets.listReady = async (...args) => {
      if (!changed) {
        changed = true
        await h.store.append('local-signal', {
          actor: DISPATCHER,
          type: 'build.completed',
          payload: { outcome: 'merged' },
        })
      }
      return list(...args)
    }
    h.clock.advance(60_000)
    await h.dispatcher.tick()
    expect(h.scans()).toBe(2)
    await h.dispatcher.tick()
    expect(h.scans()).toBe(3)
    await h.dispatcher.tick()
    expect(h.scans()).toBe(3)
  })

  test('a parked build frees its slot before intake; janitor merge forces a scan within the same tick', async () => {
    const h = counted({ tickets: [readyTicket('next')] })
    await seedAwaitingPr(h)
    // The sweep settles the parked build ahead of intake, so its slot is claimed at once.
    expect((await h.dispatcher.tick()).dispatched).toBe(1)
    expect(h.scans()).toBe(1)
    h.forge.setPrState(PR.number, { state: 'merged', sha: 'squash-1' })
    h.clock.advance(30_000)
    await h.dispatcher.tick()
    expect(h.scans()).toBe(2)
  })

  test('dependency rate limits and mid-scan budget truncation do not acknowledge measurements', async () => {
    const h = counted({ tickets: [readyTicket('dependent', { blockedBy: ['blocker'] })] })
    await h.store.ensureRepo(REPO)
    const dependencies = h.tickets.dependencyStates.bind(h.tickets)
    h.tickets.dependencyStates = async () => {
      throw new TicketSourceRateLimitError('fake', 1_800_000_120_000)
    }
    await expect(h.dispatcher.tick()).rejects.toThrow()
    h.tickets.dependencyStates = async (...args) => {
      h.clock.advance(2_000)
      return dependencies(...args)
    }
    await h.dispatcher.tick({ deadlineAt: h.clock().getTime() + 1000 })
    expect(
      (await h.store.getRepoEvents(REPO)).filter(
        (e) => e.type === 'dispatcher.ticket-scan-completed',
      ),
    ).toHaveLength(0)
    h.tickets.dependencyStates = dependencies
    await h.dispatcher.tick()
    expect(h.scans()).toBe(3)
  })

  test('listing failure, deadline and scan append failure remain due', async () => {
    const h = counted()
    const list = h.tickets.listReady.bind(h.tickets)
    h.tickets.listReady = async () => {
      throw new Error('offline')
    }
    await expect(h.dispatcher.tick()).rejects.toThrow('offline')
    h.tickets.listReady = list
    await h.dispatcher.tick({ deadlineAt: h.clock().getTime() })
    expect(h.scans()).toBe(0)
    const append = h.store.appendRepo.bind(h.store)
    h.store.appendRepo = async (...args) => {
      if (args[1].type === 'dispatcher.ticket-scan-completed') throw new Error('append failed')
      return append(...args)
    }
    await expect(h.dispatcher.tick()).rejects.toThrow('append failed')
    h.store.appendRepo = append
    await h.dispatcher.tick()
    expect(h.scans()).toBe(2)
  })
})

test('legacy active ticket aliases exclude canonical ready tickets from queue depth and dispatch', async () => {
  const h = harness({
    tickets: [readyTicket('ENG-1')],
    toml: 'capacity = 3\n',
    wrapTickets: (source) => {
      Object.defineProperty(source, 'name', { value: 'hosted' })
      const list = source.listReady.bind(source)
      source.listReady = async (criteria) => {
        const listing = await list(criteria)
        return {
          ...listing,
          tickets: listing.tickets.map((t) => ({ ...t, ref: { ...t.ref, source: 'hosted' } })),
        }
      }
      const get = source.get.bind(source)
      source.get = async (id) => {
        const ticket = await get(id === 'ticket-old-uuid' ? 'ENG-1' : id)
        return ticket ? { ...ticket, ref: { ...ticket.ref, source: 'hosted' } } : null
      }
      return source
    },
  })
  await seedBuild(h, {
    ticketId: 'ticket-old-uuid',
    ticketSource: 'hosted',
    workspace: false,
    attached: false,
  })
  expect((await h.dispatcher.observeReady()).queued).toBe(0)
  await h.dispatcher.tick()
  expect(h.tickets.claims).not.toContain('ENG-1')
  expect((await h.store.listBuilds()).length).toBe(1)
})

for (const provider of ['hosted', 'linear', 'file']) {
  test(`${provider} identity reads obey observation cadence and skip ids already listed`, async () => {
    let gets = 0,
      scans = 0
    const h = harness({
      tickets: [readyTicket('ENG-1')],
      wrapTickets(source) {
        Object.defineProperty(source, 'name', { value: provider })
        const list = source.listReady.bind(source)
        source.listReady = async (criteria) => {
          scans++
          const listing = await list(criteria)
          return {
            ...listing,
            tickets: listing.tickets.map((t) => ({ ...t, ref: { ...t.ref, source: provider } })),
          }
        }
        source.get = async () => {
          gets++
          return { ...readyTicket('ENG-1'), ref: { source: provider, id: 'ENG-1' } }
        }
        return source
      },
    })
    await seedBuild(h, {
      ticketId: 'legacy',
      ticketSource: provider,
      workspace: false,
      attached: false,
    })
    // A hosted dispatcher earns identity coverage in a pass (#1520): its
    // janitor projects `legacy` once in its life with one `get`.
    if (provider === 'hosted') {
      await h.dispatcher.tick({ acceptNewWork: false })
      expect(
        (await h.store.getRepoEvents(REPO)).filter((e) => e.type === 'ticket.identity-recorded'),
      ).toHaveLength(1)
    }
    const warm = gets
    for (let i = 0; i < 5; i++) {
      await h.dispatcher.observeReady()
      h.clock.advance(10_000)
    }
    expect(scans).toBe(1)
    h.clock.advance(10_000)
    await h.dispatcher.observeReady()
    expect(scans).toBe(2)
    h.clock.advance(60_000)
    await h.dispatcher.observeReady()
    expect(scans).toBe(3)
    // Scans read the projection, never the source.
    expect(gets).toBe(warm)
  })
}

for (const operation of ['observe', 'dispatch']) {
  test(`hosted alias lookup failure during ${operation} records source degradation without completing the scan`, async () => {
    const h = harness({
      tickets: [readyTicket('ENG-1')],
      wrapTickets(source) {
        Object.defineProperty(source, 'name', { value: 'hosted' })
        source.get = async () => {
          throw new TicketSourceRateLimitError('hosted', 1_800_000_120_000)
        }
        return source
      },
    })
    await seedBuild(h, {
      ticketId: 'legacy',
      ticketSource: 'hosted',
      workspace: false,
      attached: false,
    })
    // A pass earns coverage first; its janitor's rate-limited projection
    // leaves `legacy` owed and records no degradation itself (#1520).
    if (operation === 'observe') await h.dispatcher.tick({ acceptNewWork: false })
    await expect(
      operation === 'observe' ? h.dispatcher.observeReady() : h.dispatcher.tick(),
    ).rejects.toBeInstanceOf(TicketSourceRateLimitError)
    const events = await h.store.getRepoEvents(REPO)
    expect(
      events.filter((e) => e.type === 'dispatcher.ticket-source-degraded').map((e) => e.payload),
    ).toContainEqual(
      expect.objectContaining({ source: 'hosted', cause: 'rate-limited', operation: 'ready-scan' }),
    )
    expect(events.some((e) => e.type === 'dispatcher.ticket-scan-completed')).toBe(false)
    expect(h.tickets.claims).toEqual([])
  })
}

for (const resumeCurrent of [false, true]) {
  test(`no-progress guard repairs completion crash gap before ${resumeCurrent ? 'startup resume' : 'lease recovery'}, preserves pending abort`, async () => {
    const h = harness({ opts: { leaseTtlMs: 0 } })
    const slug = await seedBuild(h)
    for (const instance of ['a', 'b', 'c']) {
      await h.store.append(slug, {
        actor: DISPATCHER,
        type: 'execution.started',
        payload: { instance, provider: 'fake', workspaceRef: '/ws/ab/auth-limit' },
      })
      await h.store.append(slug, {
        actor: DISPATCHER,
        type: 'execution.ended',
        payload: { instance, workspaceRef: '/ws/ab/auth-limit', outcome: 'completed', exitCode: 0 },
      })
    }
    for (let i = 0; i < 3; i++) await h.dispatcher.tick({ resumeCurrent })
    expect(h.launches).toEqual([])
    const raised = (await h.store.getEvents(slug)).filter((e) => e.type === 'escalation.raised')
    expect(raised).toHaveLength(1)
    // The refusal ends the launch its record began: the stopped build waits
    // on a human alone, so it holds no slot, and answered it resumes (#1348).
    expect(await reportedSlot(h, slug)).toEqual({ state: 'none' })
    // A pause acknowledgement launched now reuses no refused record: its
    // execution takes no slot.
    await controlBuild({
      store: h.store,
      repo: REPO,
      slug,
      user: 'operator',
      action: { kind: 'pause' },
    })
    await h.dispatcher.tick({ resumeCurrent })
    expect(h.launches).toEqual([slug])
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'execution.started',
      payload: { instance: 'ack', provider: 'fake', workspaceRef: '/ws/ab/auth-limit' },
    })
    expect(await reportedSlot(h, slug)).toEqual({ state: 'none' })
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'execution.ended',
      payload: {
        instance: 'ack',
        workspaceRef: '/ws/ab/auth-limit',
        outcome: 'completed',
        exitCode: 0,
      },
    })
    await h.store.append(slug, {
      actor: humanActor('operator'),
      type: 'escalation.answered',
      payload: {
        id: (raised[0]!.payload as { id: string }).id,
        answer: 'retry',
        resolution: 'retry',
      },
    })
    expect(await reportedSlot(h, slug)).toEqual({ state: 'requested', request: 'resume' })
    await controlBuild({
      store: h.store,
      repo: REPO,
      slug,
      user: 'operator',
      action: { kind: 'abort' },
    })
    await h.dispatcher.tick({ resumeCurrent })
    // The pause acknowledgement, then the abort's.
    expect(h.launches).toEqual([slug, slug])
  })
}

test('recovered dispatch completion shares the guard before its first attachment', async () => {
  const h = harness({ tickets: [readyTicket('T-recovered')], opts: { leaseTtlMs: 0 } })
  const slug = await seedBuild(h, { attached: false, ticketId: 'T-recovered' })
  for (const instance of ['a', 'b', 'c']) {
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'execution.started',
      payload: { instance, provider: 'fake', workspaceRef: '/ws/ab/auth-limit' },
    })
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'execution.ended',
      payload: { instance, workspaceRef: '/ws/ab/auth-limit', outcome: 'completed', exitCode: 0 },
    })
  }
  await h.dispatcher.tick({ resumeCurrent: true })
  expect(h.launches).toEqual([])
  expect(
    (await h.store.getEvents(slug))
      .filter((e) => e.type === 'escalation.raised')
      .map((e) => e.payload.policyCause),
  ).toEqual(['execution-no-progress'])
})

// ── No-progress guard on provision continuation tails ───────────────────────

/** A recovery-capable remote provider whose provisions always succeed. */
function continuationProvider(
  operations: string[],
  options: {
    provisionEstimateMs?: number
    calls?: Array<Parameters<WorkspaceProvider['provision']>[0]>
  } = {},
): WorkspaceProvider {
  return {
    name: 'remote-test',
    ...(options.provisionEstimateMs === undefined
      ? {}
      : { provisionEstimateMs: options.provisionEstimateMs }),
    preservation: async () => ({ outcome: 'preserved', heads: [] }),
    recovery: {
      fence: async () => ({ outcome: 'confirmed' }),
      reap: async () => ({
        outcome: 'confirmed',
        snapshots: { outcome: 'confirmed', deleted: 0 },
      }),
    },
    async provision(opts) {
      operations.push('provision')
      options.calls?.push(opts)
      return {
        provider: 'remote-test',
        ref: `sandbox-g${operations.length}`,
        path: '/remote/workspace',
        branch: opts.branch,
        base: { source: 'existing', sha: opts.revision ?? BASE_SHA },
      }
    },
    async release() {},
  }
}

describe('no-progress guard on provision continuation tails', () => {
  type Tail = 'launch' | 'dispatch'

  function tailHarness(tail: Tail, operations: string[]): Harness {
    return harness({
      workspaceProvider: continuationProvider(operations),
      ...(tail === 'dispatch' ? { tickets: [readyTicket('T-continuation')] } : {}),
      opts: { leaseTtlMs: 0 },
    })
  }

  /** `launch`: an attached build whose released workspace the sweep replaces.
   * `dispatch`: a queued build whose recovered completion provisions first. */
  async function seedTail(h: Harness, tail: Tail): Promise<string> {
    const slug =
      tail === 'launch'
        ? await seedBuild(h, { workspaceRef: 'sandbox-g0', workspaceProvider: 'remote-test' })
        : await seedBuild(h, { attached: false, workspace: false, ticketId: 'T-continuation' })
    if (tail === 'launch') await releaseWorkspace(h, slug)
    return slug
  }

  async function releaseWorkspace(h: Harness, slug: string): Promise<void> {
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'workspace.released',
      payload: { ref: 'sandbox-g0', reason: 'replacement' },
    })
  }

  async function appendEmptyExecutions(h: Harness, slug: string, count: number, from = 0) {
    for (let index = from; index < from + count; index++) {
      const instance = `empty-${index}`
      await h.store.append(slug, {
        actor: DISPATCHER,
        type: 'execution.started',
        payload: { instance, provider: 'remote-test', workspaceRef: 'sandbox-g0' },
      })
      await h.store.append(slug, {
        actor: DISPATCHER,
        type: 'execution.ended',
        payload: { instance, workspaceRef: 'sandbox-g0', outcome: 'completed', exitCode: 0 },
      })
    }
  }

  /** One tick that kicks the tail's continuation, drained to completion. */
  async function runContinuation(h: Harness, slug: string, operations: string[]) {
    const provisioned = operations.length
    const before = (await h.store.getEvents(slug)).filter(
      (event) => event.type === 'workspace.provisioned',
    ).length
    await h.dispatcher.tick({ resumeCurrent: true })
    await h.dispatcher.drainProvisioning()
    // The continuation really ran: no assertion below can pass vacuously.
    expect(operations.length).toBe(provisioned + 1)
    expect(
      (await h.store.getEvents(slug)).filter((event) => event.type === 'workspace.provisioned'),
    ).toHaveLength(before + 1)
  }

  async function noProgressEscalations(h: Harness, slug: string) {
    return (await h.store.getEvents(slug)).filter(
      (event) =>
        event.type === 'escalation.raised' && event.payload.policyCause === 'execution-no-progress',
    )
  }

  for (const tail of ['launch', 'dispatch'] as const) {
    test(`the ${tail} tail escalates instead of launching at the limit`, async () => {
      const operations: string[] = []
      const h = tailHarness(tail, operations)
      const slug = await seedTail(h, tail)
      await appendEmptyExecutions(h, slug, 3)

      await runContinuation(h, slug, operations)
      expect(h.launches).toEqual([])
      const raised = await noProgressEscalations(h, slug)
      expect(raised.map((event) => event.payload)).toEqual([
        expect.objectContaining({
          source: 'policy',
          phase: 'setup',
          policyCause: 'execution-no-progress',
        }),
      ])

      // Further ticks stay parked on the one open escalation.
      await h.dispatcher.tick({ resumeCurrent: true })
      await h.dispatcher.drainProvisioning()
      expect(h.launches).toEqual([])
      expect(await noProgressEscalations(h, slug)).toHaveLength(1)
    })

    test(`the ${tail} tail still launches just below the limit (2 empty)`, async () => {
      const operations: string[] = []
      const h = tailHarness(tail, operations)
      const slug = await seedTail(h, tail)
      await appendEmptyExecutions(h, slug, 2)

      await runContinuation(h, slug, operations)
      expect(h.launches).toEqual([slug])
      expect(await noProgressEscalations(h, slug)).toHaveLength(0)
    })

    test(`the ${tail} tail launches after a progress fact resets the streak`, async () => {
      const operations: string[] = []
      const h = tailHarness(tail, operations)
      const slug = await seedTail(h, tail)
      await appendEmptyExecutions(h, slug, 3)
      await h.store.append(slug, {
        actor: agentActor('implement', 's_progress'),
        type: 'observation.recorded',
        payload: { id: 'o_progress', kind: 'followup', summary: 'progress' },
      })

      await runContinuation(h, slug, operations)
      expect(h.launches).toEqual([slug])
      expect(await noProgressEscalations(h, slug)).toHaveLength(0)
    })

    test(`the ${tail} tail re-arms after the escalation is answered`, async () => {
      const operations: string[] = []
      const h = tailHarness(tail, operations)
      const slug = await seedTail(h, tail)
      await appendEmptyExecutions(h, slug, 3)
      await runContinuation(h, slug, operations)
      expect(h.launches).toEqual([])

      await controlBuild({
        store: h.store,
        repo: REPO,
        slug,
        user: 'operator',
        action: { kind: 'answer', text: 'try again' },
      })
      await releaseWorkspace(h, slug)
      await runContinuation(h, slug, operations)
      expect(h.launches).toEqual([slug])

      // Three fresh empty executions reach the limit again on the same tail.
      await appendEmptyExecutions(h, slug, 3, 3)
      await releaseWorkspace(h, slug)
      await runContinuation(h, slug, operations)
      expect(h.launches).toEqual([slug])
      expect(await noProgressEscalations(h, slug)).toHaveLength(2)
    })

    test(`the ${tail} tail never provisions or launches to acknowledge a pending abort on a blocked build`, async () => {
      const operations: string[] = []
      const h = tailHarness(tail, operations)
      const slug = await seedTail(h, tail)
      await appendEmptyExecutions(h, slug, 3)
      await h.store.append(slug, {
        actor: DISPATCHER,
        type: 'escalation.raised',
        payload: {
          id: 'esc_no_progress',
          phase: 'setup',
          source: 'policy',
          policyCause: 'execution-no-progress',
          question: 'three consecutive executions ended without progress',
        },
      })
      await controlBuild({
        store: h.store,
        repo: REPO,
        slug,
        user: 'operator',
        action: { kind: 'abort' },
      })

      // The dispatcher acknowledges the abort itself: neither tail is reached.
      await h.dispatcher.tick({ resumeCurrent: true })
      await h.dispatcher.drainProvisioning()
      expect(operations).toEqual([])
      expect(h.launches).toEqual([])
      expect(
        (await h.store.getEvents(slug)).find((event) => event.type === 'build.aborted')?.actor,
      ).toEqual(DISPATCHER)
    })
  }
})

describe('dispatcher pipeline pins', () => {
  const pipeline = (table: 'verify' | 'finalize', name: string) =>
    parseConfig(
      withReadyState(
        name === ''
          ? ''
          : `
[commands]
run = "true"
[${table}]
steps = ["${name}"]
[${table}.${name}]
kind = "check"
command = "run"
`,
      ),
    )
  async function pin(h: Harness, slug: string, config: Config) {
    await h.store.putArtifact(slug, {
      kind: BUILD_EFFECTIVE_CONFIG_ARTIFACT,
      content: effectiveBuildConfigContent(config),
    })
  }
  test('parked sweep read budget stays bounded at 100 and 100,000 events', async () => {
    const clock = manualClock()
    const store = new MemoryBuildStore({ clock })
    const h = harness({ store, clock })
    // Isolate sweep reads from PR policy polling in this budget harness.
    h.forge.getPrState = async () => {
      throw new ForgeRequestDeferred()
    }
    const budgetConfig = pipeline('verify', '')
    budgetConfig.roles.default = { runtime: 'scripted' }
    const slugs: string[] = []
    for (let n = 0; n < 3; n++) {
      const slug = await seedAwaitingPr(h, `budget-${n}`)
      slugs.push(slug)
      await pin(h, slug, budgetConfig)
    }
    // The first sweep settles each parked build exactly once; later sweeps write nothing.
    const settled = async () =>
      (
        await Promise.all(
          slugs.map(async (slug) =>
            (await store.getEvents(slug)).filter((e) => e.type === 'pipeline.settled'),
          ),
        )
      ).map((events) => events.length)
    await harness({ store, clock, forge: h.forge }).dispatcher.tick({ acceptNewWork: false })
    expect(await settled()).toEqual([1, 1, 1])
    clock.advance(120_000)
    await harness({ store, clock, forge: h.forge }).dispatcher.tick({ acceptNewWork: false })
    expect(await settled()).toEqual([1, 1, 1])
    // One parked build was reopened and finished its re-run: it settles once
    // more, and the measured idle sweeps below include it.
    const reopened = slugs[1]!
    await store.append(reopened, {
      actor: humanActor('operator'),
      type: 'build.reopened',
      payload: { feedback: 'rename the flag' },
    })
    await store.append(reopened, {
      actor: KERNEL,
      type: 'implement.started',
      payload: { round: 2 },
    })
    await store.append(reopened, {
      actor: agentActor('implement', 's_seed'),
      type: 'implement.completed',
      payload: {
        round: 2,
        commits: { base: 'sha-head-1', head: 'sha-head-2' },
        artifact: { kind: 'implement-notes', rev: 1 },
      },
    })
    await store.append(reopened, {
      actor: agentActor('code-review', 's_seed'),
      type: 'code-review.verdict',
      payload: {
        round: 2,
        verdict: 'approve',
        findings: [],
        artifact: { kind: 'code-review', rev: 1 },
      },
    })
    await store.append(reopened, { actor: KERNEL, type: 'finalize.completed', payload: { pr: PR } })
    clock.advance(120_000)
    await harness({ store, clock, forge: h.forge }).dispatcher.tick({ acceptNewWork: false })
    expect(await settled()).toEqual([1, 2, 1])
    await parkedSweepReadBudget({
      store,
      slugs,
      dispatcher: () => harness({ store, clock, forge: h.forge }).dispatcher,
      pin: (slug) => pin(h, slug, budgetConfig),
      advance: () => clock.advance(120_000),
      repairBoundary: async () => {
        const slug = slugs[0]!
        await store.append(slug, {
          actor: KERNEL,
          type: 'session.started',
          payload: {
            session: `orphan-${clock().getTime()}`,
            role: 'verify',
            runner: 'scripted',
            phase: 'verify:e2e',
            round: 1,
          },
        })
        await store.append(slug, {
          actor: DISPATCHER,
          type: 'execution.started',
          payload: { provider: 'fake', workspaceRef: 'old', instance: 'old' },
        })
        await store.append(slug, {
          actor: DISPATCHER,
          type: 'execution.ended',
          payload: { instance: 'old', workspaceRef: 'old', outcome: 'completed', exitCode: 0 },
        })
        // The ended execution's session is settled in place, without a runner.
        const recovery = harness({ store, clock, forge: h.forge })
        await recovery.dispatcher.tick({ acceptNewWork: false })
        expect((await readBuildFacts(store, slug)).value.state.sessions.open).toEqual([])
        const seq = (await readBuildFacts(store, slug)).value.state.lastSeq
        await recovery.dispatcher.tick({ acceptNewWork: false })
        await harness({ store, clock, forge: h.forge }).dispatcher.tick({ acceptNewWork: false })
        expect((await readBuildFacts(store, slug)).value.state.lastSeq).toBe(seq)
        expect(recovery.launches).toEqual([])
      },
    })
  }, 30_000)

  test('flagged workspace sweep read budget stays bounded at 100 and 100,000 events', async () => {
    const clock = manualClock()
    const store = new MemoryBuildStore({ clock })
    let reaps = 0
    let launches = 0
    const fixture = flaggedWorkspaceFixture({
      preservation: async () => {
        throw new Error(`chdir /vercel/sandbox/workspace: no such file or directory`)
      },
    })
    const provider: WorkspaceProvider = {
      ...fixture.provider,
      recovery: {
        ...fixture.provider.recovery!,
        reap: async () => {
          reaps++
          throw new Error('a failing preservation must never reach reap')
        },
      },
    }
    const build = (): Harness =>
      harness({
        store,
        clock,
        workspaceProvider: provider,
        toml: '[policy]\nmaxInfrastructureAttempts = 1000\n',
        onLaunch: () => {
          launches++
        },
      })
    const slug = 'flagged-budget'
    await seedFlaggedWorkspace(build(), slug, { attached: true, ended: true })
    await flaggedWorkspaceSweepReadBudget({
      store,
      slug,
      dispatcher: () => build().dispatcher,
      advance: () => clock.advance(10 * 60_000),
      effects: () => ({ reaps, launches }),
    })
    expect({ reaps, launches }).toEqual({ reaps: 0, launches: 0 })
  }, 60_000)

  test('the deferred-work stage reads only carried builds and attempts at 100 and 100,000 events', async () => {
    await deferredWorkReadBudget()
  }, 60_000)

  test('pass state and targeted compatibility checks add no recurring reads', async () => {
    await passStateReadBudget()
  }, 60_000)

  test('a verified repository safety-polls on its interval with bounded reads (#1509)', async () => {
    await webhookSafetyPollReadBudget()
  }, 60_000)

  test('first-claim grace retains recovery across a fresh idle invocation', async () => {
    const h = harness({ opts: { leaseTtlMs: 120_000 } })
    await h.dispatcher.tick({ acceptNewWork: false })
    const slug = await seedBuild(h, { slug: 'grace-work', attached: false })
    await h.dispatcher.tick({ acceptNewWork: false })
    expect(h.launches).toEqual([])
    h.clock.advance(120_001)
    const fresh = harness({
      store: h.store,
      clock: h.clock,
      forge: h.forge,
      workspaceProvider: h.workspaces,
      wrapTickets: () => h.tickets,
      opts: { leaseTtlMs: 120_000 },
    })
    await fresh.dispatcher.tick({ acceptNewWork: false })
    expect(fresh.launches).toEqual([slug])
  })

  test.each(['startup', 'backstop'] as const)(
    '%s discovers runnable work behind an idle watermark',
    async (mode) => {
      const h = harness()
      await h.dispatcher.tick({ acceptNewWork: false })
      const slug = await seedBuild(h, { slug: 'silent-work', attached: false })
      h.clock.advance(120_000)
      // Simulate a lost discovery hint: no wake beyond the recorded position,
      // no pending visit, and no carried start. Startup expands regardless;
      // otherwise the owed backstop recovers it through the work index.
      await h.store.appendRepo(REPO, {
        actor: DISPATCHER,
        type: 'dispatcher.pass-state',
        payload: {
          watermark: await h.store.getRepoWakeHead(REPO),
          backstopAt: new Date(
            h.clock().getTime() - (mode === 'backstop' ? 7_200_000 : 0),
          ).toISOString(),
          pending: [],
          deferred: { builds: [] },
          cursors: {},
        },
      })
      const fresh = harness({
        store: h.store,
        clock: h.clock,
        forge: h.forge,
        workspaceProvider: h.workspaces,
        wrapTickets: () => h.tickets,
      })
      await fresh.dispatcher.tick({ acceptNewWork: false, resumeCurrent: mode === 'startup' })
      expect(fresh.launches).toEqual([slug])
    },
  )

  test('settlement, recovery, ticket waits and the lease sweep read only bounded queries (#1510)', async () => {
    await boundedDispatchStagesReadBudget()
  }, 60_000)

  test('provision continuation guard read budget stays bounded at 100 and 100,000 events', async () => {
    const clock = manualClock()
    const store = new MemoryBuildStore({ clock })
    let launches = 0
    const tickets: Ticket[] = []
    const build = (): Harness =>
      harness({
        store,
        clock,
        tickets,
        workspaceProvider: continuationProvider([]),
        opts: { leaseTtlMs: 0 },
        onLaunch: () => {
          launches++
        },
      })
    await provisionContinuationGuardReadBudget({
      store,
      async seed(tail, length) {
        const slug = `continuation-${tail}-${length}`
        const ticketId = `T-${slug}`
        tickets.push(readyTicket(ticketId))
        const h = build()
        if (tail === 'dispatch')
          return seedBuild(h, { slug, ticketId, attached: false, workspace: false })
        await seedBuild(h, { slug, workspaceRef: 'sandbox-g0', workspaceProvider: 'remote-test' })
        await store.append(slug, {
          actor: DISPATCHER,
          type: 'workspace.released',
          payload: { ref: 'sandbox-g0', reason: 'replacement' },
        })
        return slug
      },
      dispatcher: () => build().dispatcher,
      advance: () => clock.advance(60_000),
      launches: () => launches,
    })
    expect(launches).toBe(0)
  }, 60_000)

  test('teardown adoption and the provisioning budget gate stay bounded at 100 and 100,000 events', async () => {
    const clock = manualClock()
    const store = new MemoryBuildStore({ clock })
    const tickets: Ticket[] = []
    const calls: Array<Parameters<WorkspaceProvider['provision']>[0]> = []
    const estimate = 150_000
    const build = (): Harness =>
      harness({
        store,
        clock,
        tickets,
        workspaceProvider: continuationProvider([], { provisionEstimateMs: estimate, calls }),
        opts: { leaseTtlMs: 0 },
      })
    await teardownAdoptionReadBudget({
      store,
      async seed(length) {
        const slug = `adoption-${length}`
        tickets.push(readyTicket(`T-${slug}`))
        await seedBuild(build(), {
          slug,
          workspaceRef: 'sandbox-g0',
          workspaceProvider: 'remote-test',
        })
        await store.append(slug, {
          actor: DISPATCHER,
          type: 'workspace.released',
          payload: { ref: 'sandbox-g0', reason: 'replacement' },
        })
        return slug
      },
      dispatcher: () => build().dispatcher,
      advance: () => clock.advance(60_000),
      now: () => clock().getTime(),
      estimateMs: estimate,
      lastProvision: () => calls.at(-1),
    })
  }, 60_000)

  for (const table of ['verify', 'finalize'] as const) {
    for (const change of ['add', 'remove', 'rename'] as const) {
      test(`warm sweep sees artifact-only ${table} ${change}, including after restart`, async () => {
        const live = pipeline(table, 'live-only')
        const h = harness({ getConfig: () => live })
        const slug = await seedAwaitingPr(h)
        const original = change === 'add' ? '' : 'original'
        await pin(h, slug, pipeline(table, original))
        if (original !== '') {
          if (table === 'verify') {
            await h.store.append(slug, {
              actor: KERNEL,
              type: 'verify.started',
              payload: { step: original, attempt: 1 },
            })
            await h.store.append(slug, {
              actor: KERNEL,
              type: 'verify.completed',
              payload: { step: original, attempt: 1, pass: true },
            })
          } else {
            await h.store.append(slug, {
              actor: KERNEL,
              type: 'finalize.step-completed',
              payload: { step: original, ok: true },
            })
          }
        }
        h.clock.advance(120_000)
        await h.dispatcher.tick({ acceptNewWork: false })
        await h.dispatcher.tick({ acceptNewWork: false })
        expect(h.launches).toEqual([])
        await pin(h, slug, pipeline(table, change === 'remove' ? '' : 'new-step'))
        h.clock.advance(120_000)
        const restarted = harness({ store: h.store, clock: h.clock, getConfig: () => live })
        await h.dispatcher.tick({ acceptNewWork: false })
        await restarted.dispatcher.tick({ resumeCurrent: true, acceptNewWork: false })
        expect(h.launches).toEqual(change === 'remove' ? [] : [slug])
        expect(restarted.launches).toEqual(change === 'remove' ? [] : [slug])
      })
    }
  }

  test('metadata failures invalidate warm entries and retry; malformed revisions repair afresh', async () => {
    let brokenMeta = false
    let repairs = 0
    let repairWorks = false
    const clock = manualClock()
    const backing = new MemoryBuildStore({ clock })
    const store = new Proxy(backing, {
      get(target, key) {
        if (key === 'getLatestArtifactMeta')
          return async (slug: string, kind: string) => {
            if (brokenMeta) throw new Error('metadata outage')
            return target.getLatestArtifactMeta(slug, kind)
          }
        const value = Reflect.get(target, key)
        return typeof value === 'function' ? value.bind(target) : value
      },
    })
    const h = harness({
      store,
      clock,
      repairBuildConfig: async (slug) => {
        repairs++
        if (!repairWorks) throw new Error('repair outage')
        await pin(h, slug, pipeline('verify', 'repaired'))
      },
    })
    const slug = await seedAwaitingPr(h)
    await pin(h, slug, pipeline('verify', ''))
    h.clock.advance(120_000)
    await h.dispatcher.tick({ acceptNewWork: false })
    brokenMeta = true
    const failed = await h.dispatcher.tick({ acceptNewWork: false })
    expect(failed.blockedDiagnostics.join()).toContain('metadata outage')
    expect(h.launches).toEqual([])
    expect(Reflect.get(h.dispatcher, 'sweepPins').size).toBe(0)
    brokenMeta = false
    await h.store.putArtifact(slug, { kind: BUILD_EFFECTIVE_CONFIG_ARTIFACT, content: '{}' })
    h.clock.advance(120_000)
    const malformed = await h.dispatcher.tick({ acceptNewWork: false })
    expect(malformed.blockedDiagnostics.join()).toContain('repair outage')
    expect(Reflect.get(h.dispatcher, 'sweepPins').size).toBe(0)
    repairWorks = true
    await h.dispatcher.tick({ acceptNewWork: false })
    expect(repairs).toBe(2)
    expect(h.launches).toEqual([slug])
  })

  for (const work of ['abort', 'resume', 'conflict'] as const) {
    test(`warm parked sweep still delivers ${work} work`, async () => {
      const h = harness()
      const slug = await seedAwaitingPr(h)
      await pin(h, slug, pipeline('verify', ''))
      h.clock.advance(120_000)
      await h.dispatcher.tick({ acceptNewWork: false })
      expect(h.launches).toEqual([])
      if (work === 'resume') {
        await h.store.append(slug, { actor: KERNEL, type: 'build.paused', payload: {} })
        await h.store.append(slug, {
          actor: humanActor('operator'),
          type: 'build.resume-requested',
          payload: {},
        })
      } else if (work === 'abort') {
        await h.store.append(slug, {
          actor: humanActor('operator'),
          type: 'build.abort-requested',
          payload: { reason: 'stop' },
        })
      } else {
        await h.store.append(slug, {
          actor: DISPATCHER,
          type: 'pr.conflicted',
          payload: { baseSha: BASE_SHA },
        })
      }
      h.clock.advance(120_000)
      await h.dispatcher.tick({ acceptNewWork: false })
      expect(h.launches).toEqual([slug])
    })
  }

  test('a racing full read caches its actual revision and retries body failures', async () => {
    const h = harness()
    const slug = await seedAwaitingPr(h)
    await pin(h, slug, pipeline('verify', ''))
    const get = h.store.getArtifact.bind(h.store)
    let race = true
    let brokenBody = false
    h.store.getArtifact = async (...args) => {
      if (args[1] === BUILD_EFFECTIVE_CONFIG_ARTIFACT) {
        if (brokenBody) throw new Error('body outage')
        if (race) {
          race = false
          await pin(h, slug, pipeline('verify', ''))
        }
      }
      return get(...args)
    }
    h.clock.advance(120_000)
    await h.dispatcher.tick({ acceptNewWork: false })
    const cache: Map<string, { revision: number }> = Reflect.get(h.dispatcher, 'sweepPins')
    expect(cache.get(slug)?.revision).toBe(1)
    await pin(h, slug, pipeline('verify', 'new-step'))
    h.clock.advance(120_000)
    brokenBody = true
    const failed = await h.dispatcher.tick({ acceptNewWork: false })
    expect(failed.blockedDiagnostics.join()).toContain('body outage')
    expect(cache.has(slug)).toBe(false)
    expect(h.launches).toEqual([])
    brokenBody = false
    await h.dispatcher.tick({ acceptNewWork: false })
    expect(h.launches).toEqual([slug])
  })

  test('missing metadata drops a warm pin and preserves live fallback', async () => {
    const h = harness({ getConfig: () => pipeline('verify', 'live-only') })
    const slug = await seedAwaitingPr(h)
    await pin(h, slug, pipeline('verify', ''))
    h.clock.advance(120_000)
    await h.dispatcher.tick({ acceptNewWork: false })
    expect(h.launches).toEqual([])
    h.store.getLatestArtifactMeta = async () => null
    await h.dispatcher.tick({ acceptNewWork: false })
    expect(Reflect.get(h.dispatcher, 'sweepPins').size).toBe(0)
    expect(h.launches).toEqual([slug])
  })

  test('LRU retention is bounded and evicted pins reread without changing decisions', async () => {
    const h = harness()
    let reads = 0
    const get = h.store.getArtifact.bind(h.store)
    h.store.getArtifact = async (...args) => {
      if (args[1] === BUILD_EFFECTIVE_CONFIG_ARTIFACT) reads++
      return get(...args)
    }
    for (let n = 0; n <= SWEEP_PIN_CACHE_CAPACITY; n++) {
      const slug = await seedAwaitingPr(h, `pressure-${n.toString().padStart(3, '0')}`)
      await pin(h, slug, pipeline('verify', ''))
    }
    h.clock.advance(120_000)
    await h.dispatcher.tick({ acceptNewWork: false })
    const cache: Map<string, unknown> = Reflect.get(h.dispatcher, 'sweepPins')
    expect(cache.size).toBe(SWEEP_PIN_CACHE_CAPACITY)
    expect(cache.has('pressure-000')).toBe(false)
    expect(reads).toBe(SWEEP_PIN_CACHE_CAPACITY + 1)
    await h.dispatcher.tick({ acceptNewWork: false })
    expect(cache.size).toBe(SWEEP_PIN_CACHE_CAPACITY)
    expect(reads).toBe(2 * (SWEEP_PIN_CACHE_CAPACITY + 1))
    expect(h.launches).toEqual([])
  }, 30_000)

  test('missing capability preserves full reads and pinned decisions', async () => {
    const clock = manualClock()
    const backing = new MemoryBuildStore({ clock })
    let reads = 0
    const store = new Proxy(backing, {
      get(target, key) {
        if (key === 'getLatestArtifactMeta') return undefined
        if (key === 'getArtifact')
          return async (...args: Parameters<BuildStore['getArtifact']>) => {
            if (args[1] === BUILD_EFFECTIVE_CONFIG_ARTIFACT) reads++
            return target.getArtifact(...args)
          }
        const value = Reflect.get(target, key)
        return typeof value === 'function' ? value.bind(target) : value
      },
    })
    const h = harness({ store, clock, getConfig: () => pipeline('verify', 'live-only') })
    const slug = await seedAwaitingPr(h)
    await pin(h, slug, pipeline('verify', ''))
    h.clock.advance(120_000)
    // The first two passes discover this build (wake and due); a quiet
    // third pass has no pipeline decision to make. Without metadata support,
    // each selected pass still reads the full pinned artifact.
    for (let n = 0; n < 3; n++) await h.dispatcher.tick({ acceptNewWork: false })
    expect(reads).toBe(2)
    expect(h.launches).toEqual([])
  })

  for (const table of ['verify', 'finalize'] as const) {
    for (const change of ['add', 'remove', 'rename']) {
      test(`${table} ${change}: merge and replacement launches follow the pin`, async () => {
        const pinned = pipeline(table, change === 'add' ? '' : 'original')
        let live = pipeline(table, change === 'remove' ? '' : 'replacement')
        const h = harness({ getConfig: () => live })
        const slug = await seedAwaitingPr(h)
        await pin(h, slug, pinned)
        await h.store.append(slug, {
          actor: humanActor('operator'),
          type: 'build.auto-merge-requested',
          payload: {},
        })
        h.forge.setPrState(1, { state: 'open', mergeable: true })
        h.forge.setPrHeadSha(1, PR.headSha)
        h.forge.setGatePresence(1, 'absent')
        await h.dispatcher.tick({ resumeCurrent: true, acceptNewWork: false })
        expect(h.forge.squashMergeCalls.length).toBe(change === 'add' ? 1 : 0)
        expect(h.launches.length).toBe(change === 'add' ? 0 : 1)
        // A new deposit changes the very next decision without event changes.
        live = pipeline(table, '')
        await pin(h, slug, live)
        await h.dispatcher.tick({ resumeCurrent: true, acceptNewWork: false })
        expect(h.forge.squashMergeCalls.length).toBe(1)
        expect(h.launches.length).toBe(change === 'add' ? 0 : 1)
      })
    }
  }
  for (const startup of [true, false]) {
    test(`invalid pin contains failure and retries repair (startup=${startup})`, async () => {
      let repairs = 0
      let repairWorks = false
      const h = harness({
        toml: 'capacity = 3',
        tickets: [readyTicket('T-intake')],
        repairBuildConfig: async (slug) => {
          repairs++
          if (!repairWorks) throw new Error('branch config unavailable')
          await pin(h, slug, pipeline('verify', ''))
        },
      })
      const bad = await seedAwaitingPr(h, 'bad-pin')
      const good = await seedBuild(h, { slug: 'healthy-pin' })
      await h.store.putArtifact(bad, {
        kind: BUILD_EFFECTIVE_CONFIG_ARTIFACT,
        content: '{"futureSchema":true}',
      })
      h.clock.advance(120_000)
      const report = await h.dispatcher.tick({ resumeCurrent: startup })
      expect(
        report.blockedDiagnostics.some(
          (line) => line.includes('bad-pin') && line.includes('next tick retries'),
        ),
      ).toBe(true)
      expect(h.launches).toEqual(['healthy-pin', 'add-rate-limiting'])
      expect(report.dispatched).toBe(1)
      expect(repairs).toBeGreaterThan(0)
      repairWorks = true
      await h.dispatcher.tick({ resumeCurrent: startup, acceptNewWork: false })
      expect(h.launches.filter((slug) => slug === bad)).toHaveLength(0)
      expect(good).toBeDefined()
      expect(repairs).toBeGreaterThan(1)
    })
  }
  test('transient artifact read failure withholds merge and launch, then recovers without repair', async () => {
    const backing = new MemoryBuildStore()
    let unavailable = true
    let repairs = 0
    const store = new Proxy(backing, {
      get(target, key) {
        if (key === 'getArtifact')
          return async (...args: Parameters<BuildStore['getArtifact']>) => {
            if (unavailable && args[0] === 'read-failure') throw new Error('temporary blob outage')
            return target.getArtifact(...args)
          }
        const value = Reflect.get(target, key)
        return typeof value === 'function' ? value.bind(target) : value
      },
    })
    const h = harness({
      store,
      repairBuildConfig: async () => {
        repairs++
      },
    })
    const slug = await seedAwaitingPr(h, 'read-failure')
    await pin(h, slug, pipeline('verify', ''))
    await h.store.append(slug, {
      actor: humanActor('operator'),
      type: 'build.auto-merge-requested',
      payload: {},
    })
    h.forge.setPrState(1, { state: 'open', mergeable: true })
    h.forge.setPrHeadSha(1, PR.headSha)
    h.forge.setGatePresence(1, 'absent')
    const report = await h.dispatcher.tick({ resumeCurrent: true, acceptNewWork: false })
    expect(report.blockedDiagnostics.some((line) => line.includes('temporary blob outage'))).toBe(
      true,
    )
    expect(h.forge.squashMergeCalls).toHaveLength(0)
    expect(h.launches).toHaveLength(0)
    expect(repairs).toBe(0)
    unavailable = false
    await h.dispatcher.tick({ resumeCurrent: true, acceptNewWork: false })
    expect(h.forge.squashMergeCalls).toHaveLength(1)
    expect(h.launches).toHaveLength(0)
  })

  test('two builds use distinct pins under one live snapshot', async () => {
    const live = pipeline('verify', 'live-only')
    const h = harness({ getConfig: () => live })
    const parked = await seedAwaitingPr(h, 'parked')
    const due = await seedAwaitingPr(h, 'due')
    await pin(h, parked, pipeline('verify', ''))
    await pin(h, due, pipeline('verify', 'pending'))
    await h.dispatcher.tick({ resumeCurrent: true, acceptNewWork: false })
    expect(h.launches).toEqual(['due'])
  })
  test('no-progress escalation describes the pinned pipeline at the launch boundary', async () => {
    const h = harness({ getConfig: () => pipeline('verify', 'live-only') })
    const slug = await seedAwaitingPr(h)
    await pin(h, slug, pipeline('verify', 'pinned-step'))
    for (const instance of ['a', 'b', 'c']) {
      await h.store.append(slug, {
        actor: DISPATCHER,
        type: 'execution.started',
        payload: { instance, provider: 'fake', workspaceRef: '/ws/ab/auth-limit' },
      })
      await h.store.append(slug, {
        actor: DISPATCHER,
        type: 'execution.ended',
        payload: { instance, workspaceRef: '/ws/ab/auth-limit', outcome: 'completed', exitCode: 0 },
      })
    }
    await h.dispatcher.tick({ resumeCurrent: true, acceptNewWork: false })
    expect(h.launches).toEqual([])
    const escalations = (await h.store.getEvents(slug)).filter(
      (event) => event.type === 'escalation.raised',
    )
    expect(escalations).toHaveLength(1)
    expect(escalations[0]?.payload.question).toContain('pinned-step')
    expect(escalations[0]?.payload.question).not.toContain('live-only')
  })

  test('last-moment merge guard reads a newly published pin', async () => {
    const h = harness()
    const slug = await seedAwaitingPr(h)
    await pin(h, slug, pipeline('verify', ''))
    await h.store.append(slug, {
      actor: humanActor('operator'),
      type: 'build.auto-merge-requested',
      payload: {},
    })
    h.forge.setPrState(1, { state: 'open', mergeable: true })
    h.forge.setPrHeadSha(1, PR.headSha)
    h.forge.setGatePresence(1, 'absent')
    const setAutoMerge = h.forge.setAutoMerge.bind(h.forge)
    h.forge.setAutoMerge = async (...args) => {
      const result = await setAutoMerge(...args)
      await pin(h, slug, pipeline('verify', 'just-published'))
      return result
    }
    await h.dispatcher.tick({ resumeCurrent: true, acceptNewWork: false })
    expect(h.forge.squashMergeCalls).toHaveLength(0)
    expect(h.launches).toEqual([slug])
  })
})

describe('dispatcher admission journal boundary', () => {
  for (const nonempty of [false, true]) {
    test(`ready listing refreshes only for candidates: ${nonempty}`, async () => {
      const backing = new MemoryBuildStore()
      let afterListing = false
      let decisionReads = 0
      const store = new Proxy(backing, {
        get(target, key) {
          if (key === 'getReducerValue')
            return async (...args: Parameters<MemoryBuildStore['getReducerValue']>) => {
              if (afterListing && args[1].reducer === 'repositoryReadFacts') decisionReads++
              return target.getReducerValue(...args)
            }
          const value = Reflect.get(target, key, target)
          return typeof value === 'function' ? value.bind(target) : value
        },
      })
      const h = harness({
        store,
        tickets: nonempty ? [readyTicket('T-1')] : [],
        wrapTickets: (source) => {
          const list = source.listReady.bind(source)
          source.listReady = async (criteria) => {
            const result = await list(criteria)
            afterListing = true
            return result
          }
          return source
        },
      })
      await backing.ensureRepo(REPO)
      // Measure just the decision read, before scan completion/local writes.
      const append = backing.appendRepo.bind(backing)
      backing.appendRepo = async (...args) => {
        afterListing = false
        return append(...args)
      }
      await h.dispatcher.tick()
      expect(decisionReads).toBe(nonempty ? 1 : 0)
      expect(h.tickets.claims).toHaveLength(nonempty ? 1 : 0)
    })
  }

  test('a failed post-listing read prevents admission', async () => {
    let fail = false
    class OutageStore extends MemoryBuildStore {
      override async getRepo(repo: string) {
        if (fail) throw new Error('decision read failed')
        return super.getRepo(repo)
      }
    }
    const h = harness({
      store: new OutageStore(),
      tickets: [readyTicket('T-1')],
      wrapTickets: (source) => {
        const list = source.listReady.bind(source)
        source.listReady = async (criteria) => {
          const result = await list(criteria)
          fail = true
          return result
        }
        return source
      },
    })
    await expect(h.dispatcher.tick()).rejects.toThrow('decision read failed')
    expect(h.tickets.claims).toEqual([])
  })
})
describe('stable merged-build evidence and native maintenance', () => {
  test.each([
    ['Subject\n\nAutobuild-Build: auth-limit\n', true],
    ['Subject\n\nAutobuild-Build: other-build\n', false],
    ['Mention Autobuild-Build: auth-limit', false],
  ])('human merge records inspected evidence (%j)', async (message, present) => {
    const h = harness()
    const slug = await seedAwaitingPr(h)
    h.forge.commitMessages.set('human-sha', message)
    h.forge.setPrState(1, { state: 'merged', sha: 'human-sha' })
    expect(await h.dispatcher.tick()).toMatchObject({ merged: 1, janitorDiagnostics: [] })
    await h.dispatcher.tick()
    const facts = (await h.store.getEvents(slug)).filter((event) => event.type === 'pr.merged')
    expect(facts).toHaveLength(1)
    expect(facts[0]?.payload).toEqual({ sha: 'human-sha', buildTrailerPresent: present })
  })
  test.each([false, true])(
    'unreadable or unsupported evidence does not strand merged PR (unsupported=%s)',
    async (unsupported) => {
      const h = harness()
      const slug = await seedAwaitingPr(h)
      Object.defineProperty(h.forge, 'readCommitMessage', {
        value: unsupported
          ? undefined
          : async () => {
              throw new Error('provider unavailable')
            },
      })
      h.forge.setPrState(1, { state: 'merged', sha: 'human-sha' })
      expect(await h.dispatcher.tick()).toMatchObject({ merged: 1, janitorDiagnostics: [] })
      const facts = await h.store.getEvents(slug)
      expect(facts.find((e) => e.type === 'pr.merged')?.payload).toEqual({ sha: 'human-sha' })
      expect(facts.filter((e) => e.type === 'observation.recorded')).toHaveLength(
        unsupported ? 1 : 2,
      )
      expect(reduceBuild(facts).outcome).toBe('merged')
    },
  )
  test('abort close racing a trailered merge records the same evidence', async () => {
    const h = harness()
    const slug = await seedAwaitingPr(h)
    h.forge.setPrState(1, { state: 'open', mergeable: true })
    h.forge.closePr = async () => ({ state: 'merged', sha: 'raced-sha' })
    h.forge.commitMessages.set('raced-sha', 'Subject\n\nAutobuild-Build: auth-limit\n')
    await h.store.append(slug, { actor: KERNEL, type: 'build.aborted', payload: {} })
    expect((await h.dispatcher.tick()).abandoned).toBe(1)
    expect((await h.store.getEvents(slug)).find((e) => e.type === 'pr.merged')?.payload).toEqual({
      sha: 'raced-sha',
      buildTrailerPresent: true,
    })
  })
  test('acknowledged native consent is maintained without another acknowledgement or direct merge', async () => {
    const h = harness()
    const slug = await seedAwaitingPr(h)
    const command = await h.store.append(slug, {
      actor: humanActor('operator'),
      type: 'build.auto-merge-requested',
      payload: {},
    })
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'pr.auto-merge-enabled',
      payload: { commandSeq: command.seq },
    })
    h.forge.setPrState(1, { state: 'open', mergeable: true })
    let attempts = 0
    h.forge.setAutoMerge = async (_path, _number, enabled, options) => {
      if (!enabled) return { kind: 'applied' }
      expect(options?.buildSlug).toBe(slug)
      attempts++
      // The second attempt is the non-mutating identity readback: it never
      // reaches the consent check.
      if (attempts === 1) {
        expect(await options?.canApply?.()).toBe(true)
        h.forge.setPrState(1, { state: 'open', mergeable: true, nativeAutoMerge: true })
        return { kind: 'applied' }
      }
      return { kind: 'ungated', headSha: 'new-head' }
    }
    await h.dispatcher.tick()
    await h.dispatcher.tick()
    expect(attempts).toBe(2)
    expect(h.forge.squashMergeCalls).toEqual([])
    expect(
      (await h.store.getEvents(slug)).filter(
        (e) => e.type === 'landing.native-applied' && e.payload.enabled,
      ),
    ).toHaveLength(1)
  })
  test('maintenance guard refreshes cancellation between provider mutations', async () => {
    const h = harness()
    const slug = await seedAwaitingPr(h)
    const command = await h.store.append(slug, {
      actor: humanActor('operator'),
      type: 'build.auto-merge-requested',
      payload: {},
    })
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'pr.auto-merge-enabled',
      payload: { commandSeq: command.seq },
    })
    h.forge.setPrState(1, { state: 'open', mergeable: true })
    h.forge.setAutoMerge = async (_path, _number, _enabled, options) => {
      if (!_enabled) return { kind: 'applied' }
      expect(await options?.canApply?.()).toBe(true)
      await h.store.append(slug, {
        actor: humanActor('operator'),
        type: 'build.auto-merge-cancelled',
        payload: {},
      })
      expect(await options?.canApply?.()).toBe(false)
      return { kind: 'deferred' }
    }
    await h.dispatcher.tick()
    expect(reduceBuild(await h.store.getEvents(slug)).autoMerge.requested).toBe(false)
  })
})

test('native maintenance rechecks readiness without refreshing operator consent', async () => {
  const h = harness()
  const slug = await seedAwaitingPr(h)
  const command = await h.store.append(slug, {
    actor: humanActor('operator'),
    type: 'build.auto-merge-requested',
    payload: {},
  })
  await h.store.append(slug, {
    actor: DISPATCHER,
    type: 'pr.auto-merge-enabled',
    payload: { commandSeq: command.seq },
  })
  await h.store.claimLease(slug, 'runner-live', 60_000)
  h.forge.setPrState(1, { state: 'open', mergeable: true })
  let pipelineReads = 0
  const getArtifact = h.store.getArtifact.bind(h.store)
  h.store.getArtifact = async (...args) => {
    if (args[1] === BUILD_EFFECTIVE_CONFIG_ARTIFACT) pipelineReads++
    return getArtifact(...args)
  }
  let checks = 0
  h.forge.setAutoMerge = async (_path, _number, _enabled, options) => {
    if (_enabled) expect(options?.canApply).toBeDefined()
    checks++
    return { kind: 'applied' }
  }
  await h.dispatcher.tick()
  await h.dispatcher.tick()
  expect(checks).toBe(2)
  expect(pipelineReads).toBeGreaterThan(0)
  expect(
    (await h.store.getEvents(slug)).filter(
      (event) => event.type === 'landing.native-applied' && event.payload.enabled,
    ),
  ).toHaveLength(1)
})

test('target observations persist during a live implementation session without touching the branch', async () => {
  const h = harness()
  const slug = await seedBuild(h)
  await h.store.append(slug, {
    actor: KERNEL,
    type: 'session.started',
    payload: {
      session: 'live-implement',
      role: 'implement',
      runner: 'scripted',
      phase: 'implement',
      round: 1,
    },
  })
  await h.store.claimLease(slug, 'live-runner', 3_600_000)
  const branch = `ab/${slug}`
  const original = 'd'.repeat(40)
  h.forge.remoteBranches.set(branch, original)
  h.forge.seedCommit(BASE_SHA)
  h.forge.seedCommit('b'.repeat(40), [BASE_SHA])
  h.forge.seedCommit('c'.repeat(40), ['b'.repeat(40)])
  for (const sha of ['b'.repeat(40), 'c'.repeat(40), BASE_SHA]) {
    h.forge.remoteBranches.set('main', sha)
    await h.dispatcher.tick()
  }
  await h.dispatcher.tick()
  const facts = await h.store.getEvents(slug)
  expect(facts.filter((e) => e.type === 'target.moved').map((e) => e.payload.sha)).toEqual([
    BASE_SHA,
    'b'.repeat(40),
    'c'.repeat(40),
  ])
  expect(facts.filter((e) => e.type === 'target.rewritten')).toHaveLength(1)
  expect(h.forge.rewrites).toEqual([])
  expect(h.forge.remoteBranches.get(branch)).toBe(original)
  expect(h.launches).toEqual([])
})

test('failed target observation does not prevent merged PR settlement', async () => {
  const h = harness({
    exec: async () => ({ stdout: '', stderr: 'target unavailable', exitCode: 1 }),
  })
  const slug = await seedAwaitingPr(h)
  h.forge.remoteBranchSha = async () => {
    throw new Error('forge unavailable')
  }
  h.forge.setPrState(1, { state: 'merged', sha: 'landed' })
  const report = await h.dispatcher.tick()
  expect((await h.store.getEvents(slug)).some((e) => e.type === 'pr.merged')).toBe(true)
  expect(
    report.janitorDiagnostics.some((message) => message.includes('target observation failed')),
  ).toBe(true)
  expect(report.janitorFailed).toBe(0)
})

test('failed initial target observation does not spend dispatch budget and retries later', async () => {
  let unavailable = true
  const h = harness({
    exec: async () =>
      unavailable
        ? { stdout: '', stderr: 'target unavailable', exitCode: 1 }
        : { stdout: `${BASE_SHA}\trefs/heads/main\n`, stderr: '', exitCode: 0 },
  })
  const slug = await seedBuild(h, { attached: false, targetObserved: false })
  h.forge.remoteBranchSha = async () => {
    if (unavailable) throw new Error('forge unavailable')
    return BASE_SHA
  }
  const report = await h.dispatcher.tick()
  expect(h.launches).toEqual([slug])
  expect(report.dispatchFailed).toBe(0)
  expect((await h.store.getEvents(slug)).filter((e) => e.type === 'dispatch.failed')).toEqual([])
  expect(
    report.janitorDiagnostics.some((message) => message.includes('target observation failed')),
  ).toBe(true)
  unavailable = false
  await h.dispatcher.tick()
  expect((await h.store.getEvents(slug)).filter((e) => e.type === 'target.moved')).toHaveLength(1)
})
describe('integration node dispatch', () => {
  test('empty node opens without workspace, runner, lease or PR and accepts nested targets', async () => {
    const h = harness({
      tickets: [
        readyTicket('N', { kind: 'node', title: 'Root node' }),
        readyTicket('CHILD', { target: 'N', title: 'Child work' }),
        readyTicket('NESTED', { kind: 'node', target: 'N', title: 'Nested node' }),
      ],
    })
    h.forge.remoteBranches.set('main', BASE_SHA)
    await h.dispatcher.tick()
    let records = await h.store.listBuilds()
    const root = records.find((r) => r.ticket?.id === 'N')!
    expect(root.branch).toStartWith('ab-node/')
    expect(root.lease).toBeUndefined()
    const state = reduceBuild(await h.store.getEvents(root.slug))
    expect(state.status).toBe('collecting')
    expect(state.nodeOpened?.sha).toBe(BASE_SHA)
    expect(h.launches).not.toContain(root.slug)
    expect(
      (await h.store.getEvents(root.slug)).some((e) => e.type === 'workspace.provisioned'),
    ).toBe(false)
    expect(h.forge.opened).toHaveLength(0)
    h.clock.advance(60_000)
    await h.dispatcher.tick()
    records = await h.store.listBuilds()
    for (const id of ['CHILD', 'NESTED']) {
      const record = records.find((r) => r.ticket?.id === id)!
      const child = reduceBuild(await h.store.getEvents(record.slug))
      expect(child.target?.build).toBe(root.slug)
      expect(child.baseBranch).toBe(root.branch)
    }
    const nested = records.find((r) => r.ticket?.id === 'NESTED')!
    expect(h.launches).not.toContain(nested.slug)
    expect(h.forge.opened).toHaveLength(0)
  })

  test('node PR opens lazily, never auto-merges, and human merge completes ticket', async () => {
    const h = harness({ tickets: [readyTicket('N', { kind: 'node' })] })
    h.forge.remoteBranches.set('main', BASE_SHA)
    await h.dispatcher.tick()
    const node = (await h.store.listBuilds())[0]!
    await h.dispatcher.tick()
    expect(h.forge.opened).toHaveLength(0)
    h.forge.remoteBranches.set(node.branch!, 'child-commit')
    h.forge.nodeComparisons.set(`main...${node.branch}`, 1)
    await h.store.append(node.slug, {
      actor: KERNEL,
      type: 'node.inventory',
      payload: {
        head: h.forge.remoteBranches.get(node.branch!)!,
        builds: ['child'],
        contributions: ['child'],
        foreign: [],
      },
    })
    await h.dispatcher.tick()
    expect(h.forge.opened).toHaveLength(1)
    expect(h.forge.opened[0]?.base).toBe('main')
    const state = reduceBuild(await h.store.getEvents(node.slug))
    expect(state.pr).toBeDefined()
    await h.dispatcher.tick()
    expect(h.forge.autoMergeCalls.every((call) => !call.enabled)).toBe(true)
    expect(h.forge.squashMergeCalls).toHaveLength(0)
    expect(h.launches).toHaveLength(0)
    h.forge.setPrState(state.pr!.number, { state: 'merged', sha: 'merged-node' })
    await h.dispatcher.tick()
    expect(reduceBuild(await h.store.getEvents(node.slug)).status).toBe('done')
  })

  test('unclaimed and aborted target nodes stay queued with a diagnostic', async () => {
    const h = harness({
      tickets: [
        readyTicket('N', { kind: 'node', title: 'Root node' }),
        readyTicket('CHILD', { target: 'MISSING', title: 'Child work' }),
      ],
    })
    h.forge.remoteBranches.set('main', BASE_SHA)
    const first = await h.dispatcher.tick()
    expect(first.dependencyDiagnostics.join(' ')).toContain('MISSING')
    const node = (await h.store.listBuilds())[0]!
    await h.store.append(node.slug, {
      actor: humanActor('test'),
      type: 'build.abort-requested',
      payload: {},
    })
    await h.dispatcher.tick()
    expect(h.launches).toHaveLength(0)
    expect(reduceBuild(await h.store.getEvents(node.slug)).status).toBe('done')
  })
  describe('target nodes built by another store (AUT-1106)', () => {
    /** Exposes the fake's comment journal on `get`, as GitHub/Linear do. */
    class CommentingTicketSource extends FakeTicketSource {
      readonly getCalls: string[] = []
      failGet = false
      override async get(id: string): Promise<Ticket | null> {
        this.getCalls.push(id)
        if (this.failGet) throw new Error('ticket source offline')
        const ticket = await super.get(id)
        if (ticket === null) return null
        const comments = this.comments
          .filter((comment) => comment.id === id)
          .map((comment) => ({ body: comment.body, createdAt: '2026-11-05T00:00:00.000Z' }))
        return { ...ticket, comments, revision: `${ticket.revision}:${comments.length}` }
      }
    }
    function countedForge() {
      const forge = new FakeForge()
      forge.seedBranch('main', BASE_SHA)
      const probes: string[] = []
      const exists = forge.remoteBranchExists.bind(forge)
      forge.remoteBranchExists = async (branch) => {
        probes.push(branch)
        return exists(branch)
      }
      return { forge, nodeProbes: () => probes.filter((b) => b.startsWith('ab-node/')) }
    }
    const foreignText = 'is being built by another store'
    async function claimedElsewhere(shared: FakeTicketSource) {
      const { forge, nodeProbes } = countedForge()
      const a = harness({ forge, wrapTickets: () => shared })
      const b = harness({ forge, wrapTickets: () => shared })
      shared.add(readyTicket('N', { kind: 'node', title: 'Root node' }))
      await a.dispatcher.tick()
      const node = (await a.store.listBuilds())[0]!
      expect(node.branch).toStartWith('ab-node/')
      shared.add(readyTicket('CHILD', { target: 'N', title: 'Child work' }))
      return { a, b, node, nodeProbes }
    }

    test('a claimed target ticket with no local build names the other store', async () => {
      const shared = new CommentingTicketSource()
      const { b, nodeProbes } = await claimedElsewhere(shared)
      const before = nodeProbes().length
      const report = await b.dispatcher.tick()
      expect(report.dependencyDiagnostics).toContainEqual(
        expect.stringContaining(
          `ticket CHILD: target node N ${foreignText}: its ticket is claimed (Doing)`,
        ),
      )
      expect(shared.claims).not.toContain('CHILD')
      expect(await b.store.listBuilds()).toEqual([])
      expect(nodeProbes().length).toBe(before)
    })

    test('a node another store claims between scans is recognized on the next scan', async () => {
      const shared = new CommentingTicketSource()
      const { forge } = countedForge()
      const a = harness({ forge, wrapTickets: () => shared })
      const b = harness({ forge, wrapTickets: () => shared })
      shared.add(readyTicket('N', { kind: 'node', state: 'Triage' }))
      shared.add(readyTicket('CHILD', { target: 'N', title: 'Child work' }))
      const first = await b.dispatcher.tick()
      expect(first.dependencyDiagnostics).toContain(
        'ticket CHILD: target node N is not yet claimed',
      )
      await shared.transition('N', 'Ready')
      await a.dispatcher.tick()
      expect(shared.claims).toContain('N')
      b.clock.advance(60_000)
      const second = await b.dispatcher.tick()
      expect(second.dependencyDiagnostics.join('\n')).toContain(`target node N ${foreignText}`)
      expect(shared.claims).not.toContain('CHILD')
    })

    test('a dispatch-comment branch arm is bounded per scan and cached across idle scans', async () => {
      const shared = new CommentingTicketSource()
      const { b, node, nodeProbes } = await claimedElsewhere(shared)
      shared.add(readyTicket('CHILD2', { target: 'N', title: 'Second child' }))
      await shared.transition('N', 'Blocked')
      const before = nodeProbes().length
      const report = await b.dispatcher.tick()
      expect(report.dependencyDiagnostics).toContainEqual(
        expect.stringContaining(
          `ticket CHILD: target node N ${foreignText}: its branch ${node.branch} exists on the remote`,
        ),
      )
      expect(report.dependencyDiagnostics.join('\n')).toContain(`ticket CHILD2: target node N`)
      expect(nodeProbes().length - before).toBe(1)
      const gets = () => shared.getCalls.filter((id) => id === 'N').length
      // Two children targeting N in one scan cost one read.
      expect(gets()).toBe(1)
      // Ticks inside the scan interval read nothing.
      await b.dispatcher.tick()
      await b.dispatcher.tick()
      expect(gets()).toBe(1)
      // Idle scans: one ticket read each, no forge lookups.
      for (let scan = 0; scan < 3; scan += 1) {
        b.clock.advance(60_000)
        await b.dispatcher.tick()
      }
      expect(gets()).toBe(4)
      expect(nodeProbes().length - before).toBe(1)
      // A state change invalidates the fingerprint: exactly one new lookup.
      await shared.transition('N', 'Paused')
      b.clock.advance(60_000)
      const changed = await b.dispatcher.tick()
      expect(changed.dependencyDiagnostics.join('\n')).toContain(`its branch ${node.branch}`)
      expect(nodeProbes().length - before).toBe(2)
      expect(shared.claims.filter((id) => id.startsWith('CHILD'))).toEqual([])
    })

    test("a dispatch comment naming this store's own node branch never triggers a lookup", async () => {
      const shared = new CommentingTicketSource()
      const { forge, nodeProbes } = countedForge()
      const b = harness({ forge, wrapTickets: () => shared, toml: 'capacity = 2\n' })
      shared.add(readyTicket('OTHER', { kind: 'node', title: 'Other work' }))
      await b.dispatcher.tick()
      const local = (await b.store.listBuilds())[0]!.slug
      const before = nodeProbes().length
      shared.add(readyTicket('N', { kind: 'node', state: 'Blocked' }))
      shared.add(readyTicket('CHILD', { target: 'N', title: 'Child work' }))
      await shared.comment('N', `build ${local} dispatched`)
      b.clock.advance(60_000)
      const report = await b.dispatcher.tick()
      expect(report.dependencyDiagnostics).toContain(
        'ticket CHILD: target node N is not yet claimed',
      )
      expect(nodeProbes().length).toBe(before)
    })

    test('a local build reusing the slug of a foreign node does not hide that node', async () => {
      const shared = new CommentingTicketSource()
      const { forge, nodeProbes } = countedForge()
      const a = harness({ forge, wrapTickets: () => shared })
      const b = harness({ forge, wrapTickets: () => shared, toml: 'capacity = 2\n' })
      // B owns leaf OTHER at ab/<slug>; A owns node N at ab-node/<slug>.
      shared.add(readyTicket('OTHER', { title: 'Shared name' }))
      await b.dispatcher.tick()
      shared.add(readyTicket('N', { kind: 'node', title: 'Shared name' }))
      await a.dispatcher.tick()
      const leaf = (await b.store.listBuilds())[0]!
      const node = (await a.store.listBuilds())[0]!
      expect(node.slug).toBe(leaf.slug)
      expect(leaf.branch).toBe(`ab/${leaf.slug}`)
      expect(node.branch).toBe(`ab-node/${node.slug}`)
      shared.add(readyTicket('CHILD', { target: 'N', title: 'Child work' }))
      await shared.transition('N', 'Blocked')
      const before = nodeProbes().length
      b.clock.advance(60_000)
      const report = await b.dispatcher.tick()
      expect(report.dependencyDiagnostics).toContainEqual(
        expect.stringContaining(
          `ticket CHILD: target node N ${foreignText}: its branch ${node.branch} exists on the remote`,
        ),
      )
      expect(nodeProbes().length - before).toBe(1)
      expect(shared.claims).not.toContain('CHILD')
    })

    test('a source without comments uses the claimed arm only', async () => {
      const shared = new FakeTicketSource()
      const { b, nodeProbes } = await claimedElsewhere(shared)
      const before = nodeProbes().length
      const claimed = await b.dispatcher.tick()
      expect(claimed.dependencyDiagnostics.join('\n')).toContain(`target node N ${foreignText}`)
      await shared.transition('N', 'Blocked')
      b.clock.advance(60_000)
      const blocked = await b.dispatcher.tick()
      expect(blocked.dependencyDiagnostics).toContain(
        'ticket CHILD: target node N is not yet claimed',
      )
      expect(nodeProbes().length).toBe(before)
    })

    test('a failed target read falls back to not-yet-claimed and retries next scan', async () => {
      const shared = new CommentingTicketSource()
      const { b } = await claimedElsewhere(shared)
      shared.failGet = true
      const failed = await b.dispatcher.tick()
      expect(failed.dependencyDiagnostics).toContain(
        'ticket CHILD: target node N is not yet claimed',
      )
      shared.failGet = false
      b.clock.advance(60_000)
      const recovered = await b.dispatcher.tick()
      expect(recovered.dependencyDiagnostics.join('\n')).toContain(`target node N ${foreignText}`)
      expect(shared.getCalls.filter((id) => id === 'N')).toHaveLength(2)
    })
  })
})

describe('integration crash boundaries', () => {
  test('opening response loss retries the durable SHA and adopts child commits without a runner', async () => {
    const h = harness({ tickets: [readyTicket('N', { kind: 'node' })] })
    h.forge.remoteBranches.set('main', BASE_SHA)
    const create = h.forge.createNodeBranch.bind(h.forge)
    let fail = true
    h.forge.createNodeBranch = async (branch, sha) => {
      const head = await create(branch, sha)
      if (fail) {
        fail = false
        h.forge.remoteBranches.set(branch, 'advanced-child')
        h.forge.nodeAncestors.set('advanced-child', new Set([sha]))
        throw new Error('response lost after opening')
      }
      return head
    }
    await h.dispatcher.tick()
    const node = (await h.store.listBuilds())[0]!
    expect(reduceBuild(await h.store.getEvents(node.slug)).nodeOpened).toBeUndefined()
    h.forge.remoteBranches.set('main', 'parent-moved')
    h.forge.nodeComparisons.set(`main...${node.branch}`, 1)
    await h.dispatcher.tick({ resumeCurrent: true })
    const state = reduceBuild(await h.store.getEvents(node.slug))
    expect(state.nodeOpening?.sha).toBe(BASE_SHA)
    expect(state.nodeOpened?.sha).toBe('advanced-child')
    expect(h.forge.remoteBranches.get(node.branch!)).toBe('advanced-child')
    expect(h.forge.nodeOpenings.map((open) => open.sha)).toEqual([BASE_SHA, BASE_SHA])
    expect(h.launches).toHaveLength(0)
    expect((await h.store.getBuild(node.slug))?.lease).toBeUndefined()
  })

  test('PR publication followed by append failure adopts the same PR on retry', async () => {
    const h = harness({ tickets: [readyTicket('N', { kind: 'node' })] })
    h.forge.remoteBranches.set('main', BASE_SHA)
    await h.dispatcher.tick()
    const node = (await h.store.listBuilds())[0]!
    h.forge.remoteBranches.set(node.branch!, 'child')
    h.forge.nodeComparisons.set(`main...${node.branch}`, 1)
    await h.store.append(node.slug, {
      actor: KERNEL,
      type: 'node.inventory',
      payload: {
        head: h.forge.remoteBranches.get(node.branch!)!,
        builds: ['child'],
        contributions: ['child'],
        foreign: [],
      },
    })
    const append = h.store.append.bind(h.store)
    let fail = true
    h.store.append = (async (slug, event) => {
      if (event.type === 'pr.opened' && fail) {
        fail = false
        throw new Error('lost PR append')
      }
      return append(slug, event)
    }) as typeof h.store.append
    await h.dispatcher.tick()
    expect(h.forge.opened).toHaveLength(1)
    expect(reduceBuild(await h.store.getEvents(node.slug)).pr).toBeUndefined()
    h.clock.advance(30_000)
    await h.dispatcher.tick()
    expect(h.forge.opened).toHaveLength(1)
    expect(reduceBuild(await h.store.getEvents(node.slug)).pr?.number).toBe(1)
    expect(h.launches).toHaveLength(0)
  })
})

describe('integration review regressions', () => {
  test.each(['present', 'absent'] as const)(
    'targeted leaf with unavailable frozen node defers and cancels native merge (%s)',
    async (gate) => {
      const h = harness()
      const nodeBase = 'ab-node/parent'
      const slug = await seedAwaitingPr(h, 'targeted-child', nodeBase)
      await h.store.append(slug, {
        actor: humanActor('operator'),
        type: 'build.auto-merge-requested',
        payload: {},
      })
      h.forge.setPrState(1, { state: 'open', mergeable: true })
      h.forge.setPrHeadSha(1, PR.headSha)
      h.forge.setGatePresence(1, gate)
      const native = h.forge.setAutoMerge.bind(h.forge)
      const squash = h.forge.squashMerge.bind(h.forge)
      const nativeBases: (string | undefined)[] = []
      const squashBases: (string | undefined)[] = []
      h.forge.setAutoMerge = async (...args) => {
        nativeBases.push(args[3]?.baseBranch)
        return native(...args)
      }
      h.forge.squashMerge = async (...args) => {
        squashBases.push(args[3]?.baseBranch)
        return squash(...args)
      }
      await h.dispatcher.tick()
      expect(nativeBases).toEqual([undefined])
      expect(h.forge.autoMergeCalls.every((call) => !call.enabled)).toBe(true)
      expect(squashBases).toEqual([])
      expect(h.forge.rewrites).toEqual([])
    },
  )

  test('a waiting target clears dependency-source degradation without being claimed', async () => {
    const h = harness({ tickets: [readyTicket('CHILD', { target: 'UNCLAIMED' })] })
    await h.store.ensureRepo(REPO)
    await h.store.appendRepo(REPO, {
      actor: DISPATCHER,
      type: 'dispatcher.ticket-source-degraded',
      payload: {
        source: 'fake',
        operation: 'dependency-check',
        cause: 'rate-limited',
        message: 'temporary limit',
        resetAt: '2026-07-15T13:00:00.000Z',
      },
    })
    const report = await h.dispatcher.tick()
    expect(report.dependencyBlocked).toBe(1)
    expect(report.dependencyCheckFailed).toBe(0)
    expect(h.tickets.claims).toEqual([])
    expect(
      (await h.store.getRepoEvents(REPO)).some(
        (e) => e.type === 'dispatcher.ticket-source-recovered',
      ),
    ).toBe(true)
  })

  test('full work capacity preserves the root-only dependency preflight fast path', async () => {
    const h = harness({ tickets: [readyTicket('WAITING', { blockedBy: ['EXTERNAL'] })] })
    await seedBuild(h, { slug: 'occupied' })
    let reads = 0
    h.tickets.dependencyStates = async () => {
      reads += 1
      throw new Error('must not query at capacity')
    }
    const report = await h.dispatcher.tick()
    expect(reads).toBe(0)
    expect(report).toMatchObject({ queued: 1, dependencyBlocked: 0, dependencyCheckFailed: 0 })
  })

  test.each([
    ['pause', 'resume', 'collecting'],
    ['resume', 'pause', 'paused'],
  ] as const)(
    'node commands %s then %s respect the newest intent',
    async (first, second, expected) => {
      const h = harness({ tickets: [readyTicket('N', { kind: 'node' })] })
      h.forge.remoteBranches.set('main', BASE_SHA)
      await h.dispatcher.tick()
      const node = (await h.store.listBuilds())[0]!
      for (const command of [first, second])
        await h.store.append(node.slug, {
          actor: humanActor('operator'),
          type: command === 'pause' ? 'build.pause-requested' : 'build.resume-requested',
          payload: {},
        })
      await h.dispatcher.tick()
      await h.dispatcher.tick()
      expect(reduceBuild(await h.store.getEvents(node.slug)).status).toBe(expected)
      expect(reduceBuild(await h.store.getEvents(node.slug)).pendingCommands).toEqual([])
      expect(h.launches).toEqual([])
    },
  )

  // Unlike a leaf's inert resume (AUT-1198), every node command is the node
  // janitor's to acknowledge, so it does not wait out janitor failure backoff.
  test.each([
    [['pause', 'resume'], 'build.resumed', 'collecting'],
    [['pause'], 'build.paused', 'paused'],
  ] as const)(
    'node commands %p are acknowledged during janitor failure backoff',
    async (commands, acknowledgement, expected) => {
      const h = harness({ tickets: [readyTicket('N', { kind: 'node' })] })
      h.forge.remoteBranches.set('main', BASE_SHA)
      await h.dispatcher.tick()
      const node = (await h.store.listBuilds())[0]!
      const now = h.clock().getTime()
      await h.store.append(node.slug, {
        actor: DISPATCHER,
        type: 'build.janitor-attempt-failed',
        payload: {
          firstFailureAt: new Date(now).toISOString(),
          attempt: 1,
          message: 'injected janitor failure',
          nextAttemptAt: new Date(now + 3_600_000).toISOString(),
        },
      })
      for (const command of commands)
        await h.store.append(node.slug, {
          actor: humanActor('operator'),
          type: command === 'pause' ? 'build.pause-requested' : 'build.resume-requested',
          payload: {},
        })
      await h.dispatcher.tick()
      const events = await h.store.getEvents(node.slug)
      expect(events.some((e) => e.type === acknowledgement && e.actor.kind === 'dispatcher')).toBe(
        true,
      )
      const state = reduceBuild(events)
      expect(state.status).toBe(expected)
      expect(state.pendingCommands).toEqual([])
      expect(h.launches).toEqual([])
    },
  )
})

test.each([true, false])(
  'node PR race refreshes emptiness only for classified no-commits errors (%s)',
  async (classified) => {
    const h = harness({ tickets: [readyTicket('N', { kind: 'node' })] })
    h.forge.remoteBranches.set('main', BASE_SHA)
    await h.dispatcher.tick()
    const node = (await h.store.listBuilds())[0]!
    h.forge.remoteBranches.set(node.branch!, 'child')
    h.forge.nodeComparisons.set(`main...${node.branch}`, 1)
    await h.store.append(node.slug, {
      actor: KERNEL,
      type: 'node.inventory',
      payload: {
        head: h.forge.remoteBranches.get(node.branch!)!,
        builds: ['child'],
        contributions: ['child'],
        foreign: [],
      },
    })
    h.forge.openPr = async () => {
      h.forge.remoteBranches.set(node.branch!, BASE_SHA)
      h.forge.nodeComparisons.set(`main...${node.branch}`, 0)
      throw classified
        ? new NoCommitsBetweenBranchesError('No commits between main and node')
        : new Error('permission denied')
    }
    const report = await h.dispatcher.tick()
    expect(report.janitorFailed).toBe(classified ? 0 : 1)
    expect(reduceBuild(await h.store.getEvents(node.slug)).pr).toBeUndefined()
    expect(reduceBuild(await h.store.getEvents(node.slug)).nodeComparison?.ahead).toBe(
      classified ? 0 : 1,
    )
  },
)

describe('declarative merge reconciliation', () => {
  async function candidate(mode: 'auto' | 'consent' = 'consent') {
    const h = harness({ toml: `[[merge]]\nmode = "${mode}"` })
    const slug = await seedAwaitingPr(h)
    h.forge.setPrState(1, { state: 'open', mergeable: true })
    h.forge.setPrHeadSha(1, PR.headSha)
    h.forge.setGatePresence(1, 'present')
    const poll = () => h.dispatcher.tick({ acceptNewWork: false })
    const state = async () => reduceBuild(await h.store.getEvents(slug))
    return { ...h, slug, poll, state }
  }
  test.each([false, true])(
    'automatic merge retries a real GitHub limit across restart (uncertain=%s)',
    async (uncertain) => {
      const h = await candidate('auto')
      const native = h.forge.setAutoMerge.bind(h.forge)
      const resetAt = new Date(h.clock().getTime() + 120_000).toISOString()
      let limited = true
      const github = new GitHubForge({
        repository: 'acme/repo',
        now: () => h.clock().getTime(),
        transport: async () => {
          throw new GitHubApiError(
            403,
            'API rate limit exceeded',
            {},
            {
              'x-ratelimit-remaining': '0',
              'x-ratelimit-reset': String(Date.parse(resetAt) / 1000),
            },
          )
        },
      })
      h.forge.setAutoMerge = async (...args) => {
        if (limited && args[2]) {
          if (uncertain) await args[3]?.canApply?.()
          return github.setAutoMerge(...args)
        }
        return native(...args)
      }
      expect((await h.poll()).janitorFailed).toBe(0)
      expect(
        (await h.store.getEvents(h.slug)).some((e) => e.type === 'build.janitor-attempt-failed'),
      ).toBe(false)
      expect((await h.state()).landing?.applicationFailure).toBeDefined()
      expect((await h.state()).landing?.nativeEnablePending !== undefined).toBe(uncertain)
      expect((await h.store.getEvents(h.slug)).some((e) => e.type === 'build.land-requested')).toBe(
        false,
      )
      const before = await h.store.getEvents(h.slug)
      const restarted = harness({
        store: h.store,
        forge: h.forge,
        wrapTickets: () => h.tickets,
        toml: '[[merge]]\nmode = "auto"',
      })
      await restarted.dispatcher.tick({ acceptNewWork: false })
      expect(await h.store.getEvents(h.slug)).toEqual(before)
      limited = false
      restarted.clock.set(new Date(Date.parse(resetAt) + 1).toISOString())
      h.clock.set(new Date(Date.parse(resetAt) + 1).toISOString())
      await restarted.dispatcher.tick({ acceptNewWork: false })
      expect(h.forge.isAutoMergeEnabled(1)).toBe(true)
      expect((await h.state()).landing?.applicationFailure).toBeUndefined()
      expect(
        (await h.store.getRepoEvents(REPO)).findLast((e) => e.type !== 'dispatcher.pass-state')
          ?.type,
      ).toBe('dispatcher.forge-recovered')
      h.forge.setPrState(1, { state: 'merged', sha: 'landed' })
      await restarted.dispatcher.tick({ acceptNewWork: false })
      expect((await h.state()).status).toBe('done')
    },
  )

  test('consent queue polls read each PR once and write only to repair observed drift', async () => {
    const h = harness({ toml: '[[merge]]\nmode = "consent"' })
    for (let number = 1; number <= 4; number++) {
      const slug = await seedAwaitingPr(h, `queued-${number}`)
      if (number !== 1)
        await h.store.append(slug, {
          actor: KERNEL,
          type: 'finalize.completed',
          payload: { pr: { ...PR, number } },
        })
      h.forge.setPrState(number, { state: 'open', mergeable: true })
    }
    for (let poll = 0; poll < 3; poll++) {
      h.forge.getPrStateCalls.length = 0
      h.forge.autoMergeCalls.length = 0
      expect((await h.dispatcher.tick({ acceptNewWork: false })).janitorFailed).toBe(0)
      expect(h.forge.getPrStateCalls).toHaveLength(4)
      expect(h.forge.autoMergeCalls).toHaveLength(0)
    }
    await h.forge.setAutoMerge('/repo', 2, true)
    h.forge.autoMergeCalls.length = 0
    h.forge.getPrStateCalls.length = 0
    await h.dispatcher.tick({ acceptNewWork: false })
    expect(h.forge.getPrStateCalls).toHaveLength(4)
    expect(h.forge.autoMergeCalls).toMatchObject([{ number: 2, enabled: false }])
  })
  test('replacement and paused polls reuse the existing PR read without redundant cancellation', async () => {
    const h = await candidate()
    await h.poll()
    await h.store.append(h.slug, {
      actor: KERNEL,
      type: 'landing.native-applied',
      payload: { enabled: false, operation: 'replacement' },
    })
    await h.store.append(h.slug, {
      actor: humanActor('operator'),
      type: 'build.pause-requested',
      payload: {},
    })
    for (let poll = 0; poll < 3; poll++) {
      h.forge.getPrStateCalls.length = 0
      h.forge.autoMergeCalls.length = 0
      expect((await h.poll()).janitorFailed).toBe(0)
      expect(h.forge.getPrStateCalls).toHaveLength(1)
      expect(h.forge.autoMergeCalls).toHaveLength(0)
    }
  })
  test('quiet enabled and inspection-deferred polls append no facts', async () => {
    for (const deferred of [false, true]) {
      const h = await candidate('auto')
      if (deferred)
        h.forge.setAutoMergeDeferral(1, { code: 'unproven-gate-state', detail: 'unknown gate' })
      await h.poll()
      const before = await h.store.getEvents(h.slug)
      const calls = h.forge.autoMergeCalls.length
      for (let i = 0; i < 3; i++) await h.poll()
      expect(await h.store.getEvents(h.slug)).toEqual(before)
      // An enabled request gets only the non-mutating identity readback.
      if (!deferred) {
        expect(h.forge.identityReads).toEqual([1, 1, 1])
        expect(h.forge.autoMergeCalls.slice(calls)).toMatchObject([
          { enabled: true, changed: false },
          { enabled: true, changed: false },
          { enabled: true, changed: false },
        ])
      }
      expect((await h.state()).landing?.nativeEnablePending).toBeUndefined()
    }
  })
  test.each(['deferred', 'error'] as const)(
    'post-mutation %s failures persist bounded retry timing without quiet-poll writes',
    async (outcome) => {
      const h = await candidate('auto')
      const set = h.forge.setAutoMerge.bind(h.forge)
      let attempts = 0
      h.forge.setAutoMerge = async (cwd, pr, enabled, options) => {
        if (!enabled) return set(cwd, pr, false)
        await options?.canApply?.()
        attempts++
        if (outcome === 'error') throw new Error('permission denied')
        return { kind: 'deferred' }
      }
      await h.poll()
      const first = (await h.state()).landing!.native!
      expect(first.retry?.attempt).toBe(1)
      const before = await h.store.getEvents(h.slug)
      // A new dispatcher reconstructs the durable retry receipt.
      const deps = (
        h.dispatcher as unknown as { deps: ConstructorParameters<typeof Dispatcher>[0] }
      ).deps
      const restarted = new Dispatcher(deps)
      for (let i = 0; i < 3; i++) await restarted.tick({ acceptNewWork: false })
      expect(attempts).toBe(1)
      expect(await h.store.getEvents(h.slug)).toEqual(before)
      h.clock.advance(30_000)
      await h.poll()
      expect(attempts).toBe(2)
      expect((await h.state()).landing?.native?.retry?.attempt).toBe(2)
      const after = await h.store.getEvents(h.slug)
      h.clock.advance(30_000)
      await h.poll()
      expect(await h.store.getEvents(h.slug)).toEqual(after)
      const decision = (await h.state()).landing!.decision!
      await h.store.append(h.slug, {
        actor: humanActor('operator'),
        type: 'build.land-requested',
        payload: { decisionSeq: decision.seq },
      })
      await h.poll()
      expect(attempts).toBe(3)
      await h.store.append(h.slug, {
        actor: humanActor('operator'),
        type: 'build.hold-requested',
        payload: {},
      })
      await h.poll()
      expect(h.forge.isAutoMergeEnabled(1)).toBe(false)
      expect((await h.state()).landing?.acknowledgedSeq).toBe(
        (await h.state()).landing?.command?.seq,
      )
    },
  )
  test('unrelated cancellation preserves an indeterminate enable without repeating receipts', async () => {
    const h = await candidate()
    await h.poll()
    const pending = await h.store.append(h.slug, {
      actor: DISPATCHER,
      type: 'landing.native-enable-started',
      payload: {},
    })
    await h.store.append(h.slug, {
      actor: humanActor('operator'),
      type: 'build.hold-requested',
      payload: {},
    })
    await h.poll()
    expect((await h.state()).landing?.nativeEnablePending).toBe(pending.seq)
    const events = await h.store.getEvents(h.slug)
    await h.poll()
    expect(await h.store.getEvents(h.slug)).toEqual(events)
  })
  test('restart settles a lost enable receipt using provider readback, then polls quietly', async () => {
    const h = await candidate('auto')
    await h.poll()
    const pending = await h.store.append(h.slug, {
      actor: DISPATCHER,
      type: 'landing.native-enable-started',
      payload: {},
    })
    // Models a matching native request whose applied receipt was lost.
    expect(h.forge.isAutoMergeEnabled(1)).toBe(true)
    await h.poll()
    const state = await h.state()
    expect(state.landing?.nativeEnablePending).toBeUndefined()
    expect(state.landing?.native?.enableSeq).toBe(pending.seq)
    const events = await h.store.getEvents(h.slug)
    await h.poll()
    expect(await h.store.getEvents(h.slug)).toEqual(events)
  })
  test.each(['deferred', 'error'] as const)(
    'a %s mutation is cancelled and a later human merge over hold is informational',
    async (outcome) => {
      const h = await candidate('auto')
      const set = h.forge.setAutoMerge.bind(h.forge)
      h.forge.setAutoMerge = async (cwd, pr, enabled, options) => {
        if (!enabled) return set(cwd, pr, false)
        await options?.canApply?.()
        if (outcome === 'error') throw new Error('native request failed')
        return { kind: 'deferred' }
      }
      await h.poll()
      expect((await h.state()).landing?.nativeEnablePending).toBeUndefined()
      await h.store.append(h.slug, {
        actor: humanActor('operator'),
        type: 'build.hold-requested',
        payload: {},
      })
      await h.poll()
      const before = await h.store.getEvents(h.slug)
      await h.poll()
      await h.poll()
      expect(await h.store.getEvents(h.slug)).toEqual(before)
      h.forge.setPrState(1, { state: 'merged', sha: 'human' })
      await h.poll()
      expect((await h.state()).landing?.forgeMerge).toEqual({
        classification: 'human',
        overrodeHold: true,
      })
      expect(buildNeedsAttention(await h.store.getEvents(h.slug), await h.state())).toBe(false)
    },
  )
  test('policy auto authorizes a ready leaf; consent waits for merge and hold revokes it', async () => {
    const auto = await candidate('auto')
    expect(
      mergeDecision(await auto.store.getEvents(auto.slug), new Date(0), await auto.state()),
    ).toBeNull()
    expect((await auto.poll()).janitorFailed).toBe(0)
    expect(auto.forge.isAutoMergeEnabled(1)).toBe(true)
    expect((await auto.state()).landing?.decision?.rule).toEqual({
      index: 0,
      snapshot: { mode: 'auto' },
    })
    const h = await candidate()
    expect((await h.poll()).janitorFailed).toBe(0)
    expect(h.forge.isAutoMergeEnabled(1)).toBe(false)
    const decided = (await h.state()).landing!.decision!
    const command = await h.store.append(h.slug, {
      actor: humanActor('operator'),
      type: 'build.land-requested',
      payload: { decisionSeq: decided.seq },
    })
    await h.poll()
    expect(h.forge.isAutoMergeEnabled(1)).toBe(true)
    expect((await h.state()).landing?.acknowledgedSeq).toBe(command.seq)
    const held = await h.store.append(h.slug, {
      actor: humanActor('operator'),
      type: 'build.hold-requested',
      payload: {},
    })
    await h.poll()
    expect(h.forge.isAutoMergeEnabled(1)).toBe(false)
    expect((await h.state()).landing?.acknowledgedSeq).toBe(held.seq)
  })
  test.each([
    ['unheld human', false, false, 'human'],
    ['held human', true, false, 'human'],
    ['armed native', true, true, 'possible-stale-enable'],
    ['indeterminate native', true, 'pending', 'possible-stale-enable'],
  ] as const)('%s forge merge uses durable native evidence', async (_, held, native, expected) => {
    const h = await candidate()
    await h.poll() // records a confirmed native disable while awaiting consent
    if (held)
      await h.store.append(h.slug, {
        actor: humanActor('operator'),
        type: 'build.hold-requested',
        payload: {},
      })
    if (native === true)
      await h.store.append(h.slug, {
        actor: KERNEL,
        type: 'landing.native-applied',
        payload: { enabled: true },
      })
    if (native === 'pending')
      await h.store.append(h.slug, {
        actor: DISPATCHER,
        type: 'landing.native-enable-started',
        payload: {},
      })
    const targetBefore = h.forge.remoteBranches.get('main')
    h.forge.setPrState(1, { state: 'merged', sha: 'human-or-native' })
    expect((await h.poll()).janitorFailed).toBe(0)
    const state = await h.state()
    expect(state.landing?.forgeMerge).toEqual({ classification: expected, overrodeHold: held })
    expect(state.prState).toBe('merged')
    expect(h.forge.remoteBranches.get('main')).toBe(targetBefore)
    expect(h.forge.squashMergeCalls).toEqual([])
    const events = await h.store.getEvents(h.slug)
    expect(
      events.filter(
        (e) =>
          e.type === 'observation.recorded' &&
          e.payload.refs?.includes('landing-contrary-to-policy'),
      ),
    ).toHaveLength(expected === 'human' ? 0 : 1)
    expect(buildNeedsAttention(events, state)).toBe(expected !== 'human')
    expect(mergeDecision(events, new Date(0), state)?.reason ?? null).toBe(
      expected === 'human'
        ? null
        : 'Merge contrary to policy: possible stale native enable; inspect the target',
    )
    expect(h.forge.autoMergeCalls).toHaveLength(0)
    await h.poll()
    expect(
      (await h.store.getEvents(h.slug)).filter((e) => e.type === 'landing.forge-merged'),
    ).toHaveLength(1)
  })
  test('enable finishing after cancellation is repaired immediately and on the next poll', async () => {
    const h = await candidate('auto')
    const set = h.forge.setAutoMerge.bind(h.forge)
    let raced = false
    h.forge.setAutoMerge = async (cwd, pr, enabled, options) => {
      if (enabled && !raced) {
        raced = true
        // Deterministically model the adverse external-effect ordering:
        // enable starts, hold cancels, then the old enable finishes.
        await h.store.append(h.slug, {
          actor: humanActor('operator'),
          type: 'build.hold-requested',
          payload: {},
        })
        await set(cwd, pr, false)
        return set(cwd, pr, true, { ...options, buildSlug: h.slug, canApply: async () => true })
      }
      return set(cwd, pr, enabled, options)
    }
    expect((await h.poll()).janitorFailed).toBe(0)
    expect(h.forge.isAutoMergeEnabled(1)).toBe(false)
    await h.poll()
    expect(h.forge.isAutoMergeEnabled(1)).toBe(false)
    expect((await h.state()).landing?.native?.enabled).toBe(false)
  })
  test('policy changes preserve an earlier decision and replacement candidates preserve consent', async () => {
    let config = parseConfig(withReadyState('[[merge]]\nmode = "consent"'))
    const h = harness({ getConfig: () => config })
    const slug = await seedAwaitingPr(h)
    h.forge.setPrState(1, { state: 'open', mergeable: true })
    h.forge.setPrHeadSha(1, PR.headSha)
    await h.dispatcher.tick({ acceptNewWork: false })
    const decision = reduceBuild(await h.store.getEvents(slug)).landing!.decision!
    config = parseConfig(withReadyState('[[merge]]\nmode = "auto"'))
    await h.dispatcher.tick({ acceptNewWork: false })
    expect(reduceBuild(await h.store.getEvents(slug)).landing!.decision).toEqual(decision)
    const command = await h.store.append(slug, {
      actor: humanActor('operator'),
      type: 'build.land-requested',
      payload: { decisionSeq: decision.seq },
    })
    await h.dispatcher.tick({ acceptNewWork: false })
    await h.store.append(slug, {
      actor: KERNEL,
      type: 'landing.native-applied',
      payload: { enabled: false, operation: 'replacement' },
    })
    await h.store.append(slug, {
      actor: KERNEL,
      type: 'finalize.completed',
      payload: { pr: { ...PR, headSha: 'replacement' } },
    })
    h.forge.setPrHeadSha(1, 'replacement')
    await h.dispatcher.tick({ acceptNewWork: false })
    const state = reduceBuild(await h.store.getEvents(slug))
    expect(state.landing?.command?.seq).toBe(command.seq)
    expect(state.landing?.acknowledgedSeq).toBe(command.seq)
    expect(state.landing?.decision?.candidate.head).toBe('replacement')
    expect(state.landing?.native?.candidate?.head).toBe('replacement')
    expect(state.landing?.native?.commandSeq).toBe(command.seq)
    expect(h.forge.isAutoMergeEnabled(1)).toBe(true)
  })
})

for (const asynchronous of [false, true]) {
  test(`pending verification has priority over new claims and reserves the only slot (async provisioning: ${asynchronous})`, async () => {
    const local = new FakeWorkspaceProvider({ root: '/ws', mode: 'logical' })
    let releaseProvision: (() => void) | undefined
    const pendingProvision = new Promise<void>((resolve) => {
      releaseProvision = resolve
    })
    const provider: WorkspaceProvider = {
      name: local.name,
      ...(asynchronous
        ? {
            preservation: async () => ({ outcome: 'preserved', heads: [] }),
            recovery: {
              fence: async () => ({ outcome: 'confirmed' }),
              reap: async () => ({
                outcome: 'absent' as const,
                snapshots: { outcome: 'confirmed' as const, deleted: 0 },
              }),
            },
          }
        : {}),
      provision: async (input) => {
        if (asynchronous) await pendingProvision
        return local.provision(input)
      },
      release: (handle) => local.release(handle),
    }
    const config =
      'capacity = 1\n[commands]\ntrue = "true"\n[verify]\nsteps = ["unit"]\n[verify.unit]\nkind = "check"\ncommand = "true"\n'
    const h = harness({ toml: config, workspaceProvider: provider, tickets: [readyTicket('NEW')] })
    h.forge.remoteBranches.set('main', BASE_SHA)
    for (const slug of ['first-node', 'second-node']) {
      const branch = `ab-node/${slug}`
      const head = `head-${slug}`
      const ticket = { source: 'fake', id: slug }
      await h.store.createBuild({
        slug,
        repo: REPO,
        branch,
        ticket,
        created: {
          actor: DISPATCHER,
          type: 'build.created',
          payload: { ticket, repo: REPO, baseBranch: 'main', kind: 'node' },
        },
      })
      await h.store.append(slug, {
        actor: DISPATCHER,
        type: 'node.opened',
        payload: { sha: BASE_SHA },
      })
      await h.store.append(slug, {
        actor: DISPATCHER,
        type: 'integration.observed',
        payload: {
          openChildren: [],
          diagnostics: [],
          contributions: ['landed-child'],
        },
      })
      h.forge.remoteBranches.set(branch, head)
      h.forge.nodeComparisons.set(`main...${branch}`, 1)
    }
    const report = await h.dispatcher.tick()
    expect(report.janitorFailed).toBe(0)
    expect(h.tickets.claims).toEqual([])
    if (asynchronous) {
      expect(report.provisioning).toBe(1)
      expect(h.launches).toEqual([])
      // A second tick while provisioning is parked must retain the reservation.
      await h.dispatcher.tick()
      expect(h.tickets.claims).toEqual([])
      expect(h.launches).toEqual([])
      releaseProvision!()
      await h.dispatcher.drainProvisioning()
    }
    expect(h.launches).toEqual(['first-node'])
    expect(local.provisions).toHaveLength(1)
  })
}

for (const expired of [false, true])
  test(`own-build read attention prevents lease sweeps (${expired ? 'expired' : 'absent'} lease)`, async () => {
    const h = harness({ opts: { leaseTtlMs: 1000 } })
    const slug = await seedBuild(h)
    await h.store.append(slug, {
      actor: KERNEL,
      type: 'phase.deferral-escalated',
      payload: {
        id: 'esc_read',
        session: 's_read',
        phase: 'plan',
        round: 1,
        evidenceSeq: 2,
        refs: ['own-build-read:2'],
        question: 'Repair CLI/store access then retry',
      },
    })
    if (expired) await h.store.claimLease(slug, 'prior-runner', 1000)
    for (let tick = 0; tick < 4; tick++) {
      h.clock.advance(2000)
      expect(await h.dispatcher.tick()).toEqual(emptyTickReport())
      expect(h.launches).toEqual([])
    }
  })

test.each([
  [true, 'closed'],
  [true, 'merged'],
  [false, 'closed'],
] as const)(
  'GitHub complete quiet node ticks use two conditional reads (PR=%s, terminal=%s)',
  async (hasPr, terminalKind) => {
    const initial = harness({
      tickets: (hasPr ? ['N'] : ['N', 'N2']).map((id) => readyTicket(id, { kind: 'node' })),
    })
    initial.forge.remoteBranches.set('main', BASE_SHA)
    await initial.dispatcher.tick()
    const node = (await initial.store.listBuilds())[0]!
    if (hasPr)
      await initial.store.append(node.slug, {
        actor: KERNEL,
        type: 'finalize.completed',
        payload: {
          pr: { number: 1, url: 'https://github.com/acme/repo/pull/1', headSha: BASE_SHA },
        },
      })
    for (const opened of await initial.store.listBuilds()) {
      await initial.store.append(opened.slug, {
        actor: KERNEL,
        type: 'node.inventory',
        payload: { head: BASE_SHA, base: BASE_SHA, builds: [], contributions: [], foreign: [] },
      })
      await initial.store.append(opened.slug, {
        actor: KERNEL,
        type: 'node.parent-distance',
        payload: { base: BASE_SHA, parent: BASE_SHA, branch: 'main', count: 0 },
      })
    }
    const requestsPerTick = hasPr ? 2 : 3
    const calls: { path: string; conditional: boolean }[] = []
    let parent = BASE_SHA
    let head = BASE_SHA
    let terminal = false
    const representations = new Map<string, string>()
    const transport: GitHubRequest = async (_method, path, opts) => {
      const conditional = opts?.headers?.['If-None-Match'] !== undefined
      calls.push({ path, conditional })
      let json: unknown
      if (path.includes('/pulls/'))
        json = {
          state: terminal ? 'closed' : 'open',
          merged: terminal && terminalKind === 'merged',
          mergeable: true,
          merge_commit_sha: terminal && terminalKind === 'merged' ? head : null,
          auto_merge: null,
          head: { ref: node.branch, sha: head, repo: { full_name: 'acme/repo' } },
        }
      else if (path.includes('/git/ref/heads/'))
        json = { object: { sha: path.endsWith('/main') ? parent : head } }
      else if (path.includes('/branches/')) json = { commit: { sha: parent } }
      else if (path.includes('/compare/'))
        json = {
          status: 'ahead',
          base_commit: { sha: hasPr ? parent : head },
          ahead_by: 0,
          behind_by: 0,
        }
      else throw new Error(`unexpected request ${path}`)
      const etag = JSON.stringify(json)
      if (representations.get(path) === etag && opts?.headers?.['If-None-Match'] === etag)
        return { status: 304, headers: {} as Record<string, string> }
      representations.set(path, etag)
      return { status: 200, headers: { etag }, json }
    }
    const gitOptions = {
      token: 'test-token',
      exec: async (cmd: string[]) => ({
        stdout: cmd.includes('rev-parse')
          ? cmd.at(-1)?.includes('parent')
            ? parent
            : head
          : cmd.includes('rev-list')
            ? '0'
            : '',
        stderr: '',
        exitCode: 0,
      }),
    }
    const baselineForge = new GitHubForge({ repository: 'acme/repo', transport, ...gitOptions })
    const unshared = new Proxy(baselineForge, {
      get(target, key) {
        if (key === 'withReadScope' || key === 'primeNodeReads') return undefined
        const value = Reflect.get(target, key, target)
        return typeof value === 'function' ? value.bind(target) : value
      },
    })
    const baseline = harness({
      store: initial.store,
      clock: initial.clock,
      wrapTickets: () => initial.tickets,
      dispatchForge: unshared,
    })
    const oldReport = await baseline.dispatcher.tick({ acceptNewWork: false })
    expect(oldReport.janitorFailed).toBe(0)
    expect(oldReport.forgeRequests?.total).toBe(hasPr ? 12 : 24)
    calls.length = 0
    const github = new GitHubForge({ repository: 'acme/repo', transport, ...gitOptions })
    const h = harness({
      store: initial.store,
      clock: initial.clock,
      wrapTickets: () => initial.tickets,
      dispatchForge: github,
    })
    for (let tick = 0; tick < 3; tick++) {
      const report = await h.dispatcher.tick({ acceptNewWork: false })
      expect(report.janitorFailed).toBe(0)
      expect(report.forgeRequests?.total).toBe(requestsPerTick)
      expect(report.forgeRequests?.restNotModified).toBe(tick ? requestsPerTick : 0)
      expect(h.launches).toEqual([])
    }
    expect(calls.slice(requestsPerTick).every((c) => c.conditional)).toBe(true)
    h.clock.advance(600_000)
    expect((await h.dispatcher.tick({ acceptNewWork: false })).janitorFailed).toBe(0)
    expect(reduceBuild(await h.store.getEvents(node.slug)).nodePolling).toBeDefined()
    for (let skipped = 0; skipped < 3; skipped++) {
      h.clock.advance(20_000)
      calls.length = 0
      expect((await h.dispatcher.tick({ acceptNewWork: false })).forgeRequests?.total ?? 0).toBe(0)
      expect(calls).toHaveLength(0)
    }
    const restarted = harness({
      store: initial.store,
      clock: initial.clock,
      wrapTickets: () => initial.tickets,
      dispatchForge: github,
    })
    expect(
      (await restarted.dispatcher.tick({ acceptNewWork: false })).forgeRequests?.total ?? 0,
    ).toBe(0)
    h.clock.advance(60_000)
    expect((await h.dispatcher.tick({ acceptNewWork: false })).forgeRequests?.total).toBe(
      requestsPerTick,
    )
    // Explicit operator activity, including an identical repeated hold, wakes
    // the node before the next idle deadline.
    for (let repeated = 0; repeated < 2; repeated++) {
      await h.store.append(node.slug, {
        actor: { kind: 'human', user: 'operator' },
        type: 'build.hold-requested',
        payload: {},
      })
      expect(
        (await h.dispatcher.tick({ acceptNewWork: false })).forgeRequests?.total,
      ).toBeGreaterThan(0)
      h.clock.advance(600_000)
      await h.dispatcher.tick({ acceptNewWork: false })
      expect((await h.dispatcher.tick({ acceptNewWork: false })).forgeRequests?.total ?? 0).toBe(0)
    }
    // GitHub-only movement stays invisible until the scheduled check.
    head = 'b'.repeat(40)
    expect((await h.dispatcher.tick({ acceptNewWork: false })).forgeRequests?.total ?? 0).toBe(0)
    h.clock.advance(120_000)
    expect((await h.dispatcher.tick({ acceptNewWork: false })).janitorFailed).toBe(0)
    expect(reduceBuild(await h.store.getEvents(node.slug)).nodeComparison?.headSha).toBe(head)
    h.clock.advance(600_000)
    parent = 'c'.repeat(40)
    expect((await h.dispatcher.tick({ acceptNewWork: false })).janitorFailed).toBe(0)
    expect(
      (await h.store.getEvents(node.slug)).filter((e) => e.type === 'target.moved').at(-1)?.payload,
    ).toEqual({ branch: 'main', sha: parent })
    if (hasPr) {
      h.clock.advance(600_000)
      terminal = true
      await h.dispatcher.tick({ acceptNewWork: false })
      expect(reduceBuild(await h.store.getEvents(node.slug)).prState).toBe(terminalKind)
    }
  },
)

test('GitHub leaf-only ticks retain their standalone request count', async () => {
  for (const scoped of [false, true]) {
    const initial = harness()
    await seedAwaitingPr(initial)
    const github = new GitHubForge({
      repository: 'acme/repo',
      transport: async (_method, path) => {
        if (path.includes('/branches/'))
          return { status: 200, headers: {}, json: { commit: { sha: BASE_SHA } } }
        if (path.includes('/pulls/'))
          return {
            status: 200,
            headers: {},
            json: {
              state: 'open',
              merged: false,
              mergeable: true,
              merge_commit_sha: null,
              auto_merge: null,
            },
          }
        throw new Error(`unexpected leaf request ${path}`)
      },
    })
    const forge = scoped
      ? github
      : new Proxy(github, {
          get(target, key) {
            if (key === 'withReadScope' || key === 'primeNodeReads') return undefined
            const value = Reflect.get(target, key, target)
            return typeof value === 'function' ? value.bind(target) : value
          },
        })
    const h = harness({
      store: initial.store,
      wrapTickets: () => initial.tickets,
      dispatchForge: forge,
    })
    const report = await h.dispatcher.tick({ acceptNewWork: false })
    expect(report.janitorFailed).toBe(0)
    expect(report.forgeRequests?.total).toBe(2)
    expect(h.launches).toEqual([])
  }
})

test.each(
  [true, false].flatMap((hasPr) =>
    [
      new GitHubApiError(404, 'parent deleted'),
      new GitHubApiError(503, 'comparison unavailable'),
      new Error('network timeout'),
    ].map((failure) => [hasPr, failure] as const),
  ),
)('failed GitHub node priming preserves parent recovery (PR=%s, %s)', async (hasPr, failure) => {
  const h = harness({ tickets: [readyTicket('N', { kind: 'node' })] })
  const slug = 'orphan-node'
  const branch = `ab-node/${slug}`
  const ticket = { source: 'fake', id: 'N' }
  await h.store.createBuild({
    slug,
    repo: REPO,
    branch,
    ticket,
    created: {
      actor: DISPATCHER,
      type: 'build.created',
      payload: { ticket, repo: REPO, baseBranch: 'gone-parent', kind: 'node' },
    },
  })
  await h.store.append(slug, {
    actor: DISPATCHER,
    type: 'node.opened',
    payload: { sha: BASE_SHA },
  })
  await h.store.append(slug, {
    actor: DISPATCHER,
    type: 'node.parent-requested',
    payload: {
      id: 'recover-parent',
      old: { target: null, branch: 'gone-parent' },
      next: { target: null, branch: 'main' },
      revision: (await h.tickets.get('N'))!.revision,
    },
  })
  if (hasPr)
    await h.store.append(slug, {
      actor: KERNEL,
      type: 'finalize.completed',
      payload: {
        pr: { number: 1, url: 'https://github.com/acme/repo/pull/1', headSha: BASE_SHA },
      },
    })
  const get = h.tickets.get.bind(h.tickets)
  let ticketReads = 0
  h.tickets.get = async (id) => {
    ticketReads++
    return get(id)
  }
  const paths: string[] = []
  const github = new GitHubForge({
    repository: 'acme/repo',
    token: 'test-token',
    exec: async (cmd) => ({
      stdout: cmd.includes('ls-remote')
        ? `${BASE_SHA}\t${cmd.at(-1)}\n`
        : cmd.includes('rev-parse') || cmd[1] === 'merge-base'
          ? BASE_SHA
          : cmd.includes('rev-list')
            ? '0'
            : '',
      stderr: '',
      exitCode: 0,
    }),
    transport: async (_method, path) => {
      paths.push(path)
      if (path.includes('/branches/gone-parent') || path.includes('/compare/gone-parent...'))
        throw failure
      if (path.includes('/pulls/'))
        return {
          status: 200,
          headers: {},
          json: {
            node_id: 'pr-1',
            draft: false,
            base: { ref: 'main' },
            state: 'open',
            merged: false,
            mergeable: true,
            merge_commit_sha: null,
            auto_merge: null,
            head: { ref: branch, sha: BASE_SHA, repo: { full_name: 'acme/repo' } },
          },
        }
      if (path.includes('/branches/'))
        return { status: 200, headers: {}, json: { commit: { sha: BASE_SHA } } }
      if (path.includes('/compare/'))
        return {
          status: 200,
          headers: {},
          json: { base_commit: { sha: BASE_SHA }, ahead_by: 0, behind_by: 0 },
        }
      throw new Error(`unexpected recovery read ${path}`)
    },
  })
  const run = harness({ store: h.store, wrapTickets: () => h.tickets, dispatchForge: github })
  const report = await run.dispatcher.tick({ acceptNewWork: false })
  expect(report.janitorFailed).toBe(0)
  expect(ticketReads).toBeGreaterThan(0)
  expect(
    report.janitorDiagnostics.some((message) => message.includes('node read priming failed')),
  ).toBe(true)
  expect(
    (await h.store.getEvents(slug)).some(
      (e) => e.type === 'node.parent-accepted' && e.payload.id === 'recover-parent',
    ),
  ).toBe(true)
  expect(reduceBuild(await h.store.getEvents(slug)).baseBranch).toBe('main')
  expect(paths.some((path) => path.includes('gone-parent'))).toBe(true)
  expect((await run.dispatcher.tick({ acceptNewWork: false })).janitorFailed).toBe(0)
  expect(
    (await h.store.getEvents(slug)).some(
      (e) => e.type === 'node.parent-completed' && e.payload.id === 'recover-parent',
    ),
  ).toBe(true)
})

test('node read priming still defers parent observation during forge cooldown', async () => {
  const { ForgeCooldown } = await import('../kernel/guarded-forge')
  const initial = harness({ tickets: [readyTicket('N', { kind: 'node' })] })
  initial.forge.remoteBranches.set('main', BASE_SHA)
  await initial.dispatcher.tick()
  let ticketReads = 0
  const get = initial.tickets.get.bind(initial.tickets)
  initial.tickets.get = async (id) => {
    ticketReads++
    return get(id)
  }
  const forge = new Proxy(initial.forge, {
    get(target, key) {
      if (key === 'primeNodeReads')
        return async () => {
          throw new ForgeCooldown('cooldown')
        }
      const value = Reflect.get(target, key, target)
      return typeof value === 'function' ? value.bind(target) : value
    },
  })
  const h = harness({
    store: initial.store,
    wrapTickets: () => initial.tickets,
    dispatchForge: forge,
  })
  const report = await h.dispatcher.tick({ acceptNewWork: false })
  expect(ticketReads).toBe(0)
  expect(report.janitorFailed).toBe(0)
  expect(report.janitorDiagnostics).toEqual([])
})

test('a command racing a node observation cannot be absorbed into its checkpoint', async () => {
  const h = harness({ tickets: [readyTicket('N', { kind: 'node' })] })
  h.forge.remoteBranches.set('main', BASE_SHA)
  await h.dispatcher.tick()
  const node = (await h.store.listBuilds())[0]!
  await h.dispatcher.tick({ acceptNewWork: false })
  h.clock.advance(600_000)
  await h.dispatcher.tick({ acceptNewWork: false })
  const before = reduceBuild(await h.store.getEvents(node.slug)).nodePolling
  expect(before).toBeDefined()
  const compare = h.forge.compareBranches.bind(h.forge)
  let raced = false
  let reads = 0
  h.forge.compareBranches = async (...args) => {
    reads++
    const result = await compare(...args)
    if (!raced) {
      raced = true
      await h.store.append(node.slug, {
        actor: humanActor('operator'),
        type: 'build.hold-requested',
        payload: {},
      })
    }
    return result
  }
  h.clock.advance(120_000)
  await h.dispatcher.tick({ acceptNewWork: false })
  expect(raced).toBe(true)
  expect(reduceBuild(await h.store.getEvents(node.slug)).nodePolling).toEqual(before)
  reads = 0
  await h.dispatcher.tick({ acceptNewWork: false })
  expect(reads).toBeGreaterThan(0)
  expect(reduceBuild(await h.store.getEvents(node.slug)).nodePolling?.checkedAt).toBe(
    h.clock().toISOString(),
  )
})

test.each([
  { actor: humanActor('operator'), type: 'build.land-requested', payload: { decisionSeq: 1 } },
  { actor: humanActor('operator'), type: 'build.hold-requested', payload: {} },
  {
    actor: humanActor('operator'),
    type: 'node.restack-requested',
    payload: { id: 'restack-idle', reason: 'operator', branch: 'main', parent: BASE_SHA },
  },
  {
    actor: humanActor('operator'),
    type: 'escalation.answered',
    payload: { id: 'esc-idle', answer: 'retry', resolution: 'retry' },
  },
] as EventWrite[])('durable operator event wakes an idle node: $type', async (write) => {
  const h = harness({ tickets: [readyTicket('N', { kind: 'node' })] })
  h.forge.remoteBranches.set('main', BASE_SHA)
  await h.dispatcher.tick()
  const node = (await h.store.listBuilds())[0]!
  await h.dispatcher.tick({ acceptNewWork: false })
  h.clock.advance(600_000)
  await h.dispatcher.tick({ acceptNewWork: false })
  const compare = h.forge.compareBranches.bind(h.forge)
  let reads = 0
  h.forge.compareBranches = async (...args) => {
    reads++
    return compare(...args)
  }
  await h.dispatcher.tick({ acceptNewWork: false })
  expect(reads).toBe(0)
  await h.store.append(node.slug, write)
  await h.dispatcher.tick({ acceptNewWork: false })
  expect(reads).toBeGreaterThan(0)
})

test('a child claim wakes an idle parent before the child opens a PR', async () => {
  const h = harness({ tickets: [readyTicket('N', { kind: 'node' })] })
  h.forge.remoteBranches.set('main', BASE_SHA)
  await h.dispatcher.tick()
  const node = (await h.store.listBuilds())[0]!
  await h.dispatcher.tick({ acceptNewWork: false })
  h.clock.advance(600_000)
  await h.dispatcher.tick({ acceptNewWork: false })
  const compare = h.forge.compareBranches.bind(h.forge)
  let reads = 0
  h.forge.compareBranches = async (...args) => {
    reads++
    return compare(...args)
  }
  await h.dispatcher.tick({ acceptNewWork: false })
  expect(reads).toBe(0)
  const ticket = { source: 'fake', id: 'CHILD' }
  await h.store.createBuild({
    slug: 'new-child',
    repo: REPO,
    ticket,
    created: {
      actor: DISPATCHER,
      type: 'build.created',
      payload: {
        ticket,
        repo: REPO,
        baseBranch: node.branch!,
        kind: 'work',
        target: { ticket: node.ticket!, build: node.slug },
      },
    },
  })
  expect((await h.dispatcher.tick({ acceptNewWork: false })).janitorFailed).toBe(0)
  expect(reads).toBeGreaterThan(0)
})

test('node polling reads no settled history after warming, on idle and due ticks', async () => {
  class FactCountingStore extends MemoryBuildStore {
    readonly facts = new Map<string, number>()
    override async getReducerValue(...args: Parameters<MemoryBuildStore['getReducerValue']>) {
      const [scope, request] = args
      if (scope.kind === 'build' && request.reducer === 'buildReadFacts')
        this.facts.set(scope.slug, (this.facts.get(scope.slug) ?? 0) + 1)
      return super.getReducerValue(...args)
    }
  }
  const clock = manualClock()
  const store = new FactCountingStore({ clock })
  const h = harness({
    store,
    clock,
    tickets: ['N1', 'N2', 'N3'].map((id) => readyTicket(id, { kind: 'node' })),
  })
  h.forge.remoteBranches.set('main', BASE_SHA)
  await h.dispatcher.tick()
  const nodes = await store.listBuilds()
  const parent = nodes[0]!
  for (let i = 0; i < 40; i++) {
    const ticket = { source: 'fake', id: `OLD-${i}` }
    await store.createBuild({
      slug: `history-${i}`,
      repo: REPO,
      ticket,
      created: {
        actor: DISPATCHER,
        type: 'build.created',
        payload: {
          ticket,
          repo: REPO,
          baseBranch: 'main',
          kind: 'work',
          ...(i % 2 ? {} : { target: { ticket: parent.ticket!, build: parent.slug } }),
        },
      },
    })
    await store.append(`history-${i}`, {
      actor: DISPATCHER,
      type: 'build.completed',
      payload: { outcome: 'abandoned' },
    })
  }
  await h.dispatcher.tick({ acceptNewWork: false })
  clock.advance(600_000)
  await h.dispatcher.tick({ acceptNewWork: false })
  for (const elapsed of [20_000, 120_000]) {
    store.facts.clear()
    clock.advance(elapsed)
    expect((await h.dispatcher.tick({ acceptNewWork: false })).janitorFailed).toBe(0)
    expect([...store.facts.keys()].filter((slug) => slug.startsWith('history-'))).toEqual([])
  }
  // A late lifecycle receipt invalidates only that terminal child's cached facts.
  await store.append('history-0', { actor: DISPATCHER, type: 'pr.closed', payload: {} })
  store.facts.clear()
  expect((await h.dispatcher.tick({ acceptNewWork: false })).janitorFailed).toBe(0)
  // The admitted ticket-list refresh reads each historical build once; the
  // polling gate adds exactly one fresh read for the changed child.
  expect(store.facts.get('history-0')).toBe(2)
  expect(store.facts.get('history-2')).toBe(1)
})

test('child phase progress preserves the ticket-list throttle; PR opening invalidates it', async () => {
  const h = harness({ tickets: [readyTicket('N', { kind: 'node' })] })
  h.forge.remoteBranches.set('main', BASE_SHA)
  await h.dispatcher.tick()
  const node = (await h.store.listBuilds())[0]!
  const ticket = { source: 'fake', id: 'CHILD' }
  await h.store.createBuild({
    slug: 'progress-child',
    repo: REPO,
    ticket,
    branch: 'ab/progress-child',
    created: {
      actor: DISPATCHER,
      type: 'build.created',
      payload: {
        ticket,
        repo: REPO,
        baseBranch: node.branch!,
        kind: 'work',
        target: { ticket: node.ticket!, build: node.slug },
      },
    },
  })
  let listings = 0
  const listAll = h.tickets.listAll.bind(h.tickets)
  h.tickets.listAll = async (...args) => {
    listings++
    return listAll(...args)
  }
  await h.dispatcher.tick({ acceptNewWork: false })
  expect(listings).toBe(1)
  for (const type of ['plan.started', 'plan-review.started', 'implement.started'] as const) {
    await h.store.append('progress-child', { actor: KERNEL, type, payload: { round: 1 } })
    await h.dispatcher.tick({ acceptNewWork: false })
    expect(listings).toBe(1)
  }
  const pr = await h.forge.openPr({
    workspacePath: REPO,
    head: 'ab/progress-child',
    base: node.branch!,
    title: 'Child',
    body: 'Child work',
  })
  await h.store.append('progress-child', { actor: DISPATCHER, type: 'pr.opened', payload: { pr } })
  await h.dispatcher.tick({ acceptNewWork: false })
  expect(listings).toBe(2)
})

describe('origin ticks preserve inert operator sessions', () => {
  test('matching wakes, suspended turns and stale running turns append no execution facts', async () => {
    const h = harness({
      repoOrigin: 'https://github.com/acme/widgets',
      toml: '[orchestrator]\nenabled = true\n',
    })
    await h.store.ensureRepo(REPO)
    const sessions: string[] = []
    for (const cause of ['idle', 'budget', 'approval', 'running'] as const) {
      const session = await h.store.createSession({ repo: REPO, operator: 'op' })
      sessions.push(session.id)
      await h.store.appendSessionEvent(session.id, {
        actor: humanActor('op'),
        type: 'session.wake-set',
        payload: { globs: ['escalation.raised'] },
      })
      if (cause === 'idle') continue
      const stream = await h.store.createStream(
        { kind: 'session', session: session.id },
        'historical',
      )
      const actor = agentActor('orchestrator', 'old-turn')
      await h.store.appendSessionEvent(session.id, {
        actor,
        type: 'turn.started',
        payload: {
          turn: 'old-turn',
          stream: stream.id,
          trigger: { kind: 'message', messageSeq: 1 },
        },
      })
      if (cause !== 'running') {
        if (cause === 'approval') {
          await h.store.appendSessionEvent(session.id, {
            actor,
            type: 'approval.requested',
            payload: { turn: 'old-turn', toolCallId: 'call', toolName: 'notes.write', input: {} },
          })
        }
        await h.store.appendSessionEvent(session.id, {
          actor,
          type: 'turn.suspended',
          payload: { turn: 'old-turn', cause },
        })
        if (cause === 'approval')
          await h.store.appendSessionEvent(session.id, {
            actor: humanActor('op'),
            type: 'approval.answered',
            payload: { turn: 'old-turn', toolCallId: 'call', decision: 'approve' },
          })
      }
    }
    await h.store.createBuild({ slug: 'wake-build', repo: REPO, branch: 'ab/wake-build' })
    await h.store.append('wake-build', {
      actor: DISPATCHER,
      type: 'build.created',
      payload: {
        ticket: { source: 'fake', id: 'T-1', title: 'Wake' },
        repo: REPO,
        baseBranch: 'main',
      },
    })
    await h.store.append('wake-build', {
      actor: agentActor('implement', 'old'),
      type: 'escalation.raised',
      payload: { id: 'e1', phase: 'implement', round: 1, source: 'agent', question: 'Help?' },
    })
    const before = await Promise.all(sessions.map((id) => h.store.getSessionEvents(id)))
    h.clock.advance(16 * 60_000) // Beyond the removed reaper's silence threshold.
    await h.dispatcher.tick()
    await h.dispatcher.tick()
    expect(await Promise.all(sessions.map((id) => h.store.getSessionEvents(id)))).toEqual(before)
    for (const events of before) {
      const started = events.find((e) => e.type === 'turn.started')
      if (started?.type === 'turn.started')
        expect((await h.store.readStream(started.payload.stream)).status).toBe('open')
    }
  })
})

test('dispatcher reuses a historical pinned pipeline without config repair', async () => {
  const repairs: string[] = []
  const h = harness({
    repairBuildConfig: async (slug) => {
      repairs.push(slug)
    },
  })
  const slug = await seedBuild(h, { attached: false })
  const content = JSON.stringify(historicalEffectiveConfig(true))
  await h.store.putArtifact(slug, { kind: BUILD_EFFECTIVE_CONFIG_ARTIFACT, content })
  const report = await h.dispatcher.tick()
  expect(repairs).toEqual([])
  expect(report.blockedDiagnostics.some((line) => line.includes('pipeline'))).toBe(false)
  expect(
    new TextDecoder().decode(
      (await h.store.getArtifact(slug, BUILD_EFFECTIVE_CONFIG_ARTIFACT))!.content,
    ),
  ).toBe(content)
})

test('advisory work samples refresh head and target, deduplicate across restart, and record failed reads as unknown', async () => {
  let head = 'b'.repeat(40)
  let count = 3
  let failed = false
  const exec: Exec = async (cmd) => {
    if (cmd[1] === 'rev-parse') return { stdout: head, stderr: '', exitCode: 0 }
    if (cmd[1] === 'rev-list')
      return {
        stdout: String(count),
        stderr: failed ? 'unavailable' : '',
        exitCode: failed ? 1 : 0,
      }
    return { stdout: BASE_SHA, stderr: '', exitCode: 0 }
  }
  const h = harness({ exec })
  const slug = await seedBuild(h)
  await h.store.claimLease(slug, 'running', 3_600_000)
  const samples = async () =>
    (await h.store.getEvents(slug))
      .filter((e) => e.type === 'target.distance')
      .map((e) => e.payload)
  await h.dispatcher.tick()
  expect((await samples()).at(-1)?.count).toBe(3)
  await h.dispatcher.tick()
  expect(await samples()).toHaveLength(1)
  head = 'c'.repeat(40)
  count = 2
  await h.dispatcher.tick()
  expect((await samples()).at(-1)?.head).toBe(head)
  h.forge.seedCommit('d'.repeat(40), [BASE_SHA])
  h.forge.remoteBranches.set('main', 'd'.repeat(40))
  await h.dispatcher.tick()
  expect((await samples()).at(-1)?.sha).toBe('d'.repeat(40))
  const resumed = harness({ store: h.store, forge: h.forge, exec })
  await resumed.dispatcher.tick()
  expect(await samples()).toHaveLength(3)
  failed = true
  await resumed.dispatcher.tick()
  expect((await samples()).at(-1)?.count).toBeNull()
  await resumed.dispatcher.tick()
  expect(await samples()).toHaveLength(4)
  expect(h.forge.rewrites).toEqual([])
  expect(h.launches).toEqual([])
})

test('advisory work samples deduplicate persisted JSON values with reordered keys', async () => {
  const backing = new MemoryBuildStore({ clock: manualClock() })
  const getReducerValue = backing.getReducerValue.bind(backing)
  const storedOrders: string[][] = []
  backing.getReducerValue = async (...args) => {
    const result = await getReducerValue(...args)
    return {
      ...result,
      // PostgreSQL jsonb normalizes object keys by length, then byte order.
      value: JSON.parse(
        JSON.stringify(result.value, (_key, value) => {
          if (value === null || typeof value !== 'object' || Array.isArray(value)) return value
          const reordered = Object.fromEntries(
            Object.entries(value).sort(([a], [b]) => a.length - b.length || a.localeCompare(b)),
          )
          if (
            'branch' in reordered &&
            'count' in reordered &&
            'head' in reordered &&
            'sha' in reordered
          )
            storedOrders.push(Object.keys(reordered))
          return reordered
        }),
      ),
    }
  }
  const h = harness({
    store: backing,
    exec: async (cmd) => ({
      stdout: cmd[1] === 'rev-list' ? '3' : 'b'.repeat(40),
      stderr: '',
      exitCode: 0,
    }),
  })
  const slug = await seedBuild(h)
  await h.store.claimLease(slug, 'running', 3_600_000)
  await h.dispatcher.tick()
  await h.dispatcher.tick()
  const resumed = harness({
    store: backing,
    forge: h.forge,
    exec: async (cmd) => ({
      stdout: cmd[1] === 'rev-list' ? '3' : 'b'.repeat(40),
      stderr: '',
      exitCode: 0,
    }),
  })
  await resumed.dispatcher.tick()
  expect(storedOrders).toContainEqual(['sha', 'head', 'count', 'branch'])
  expect((await backing.getEvents(slug)).filter((e) => e.type === 'target.distance')).toHaveLength(
    1,
  )
})

test('deferred work distance comparisons preserve the known sample without diagnostics or log growth', async () => {
  const { ForgeRequestDeferred } = await import('../ports/forge-request-context')
  const forge = new FakeForge()
  forge.seedBranch('main', BASE_SHA)
  let deferred = false
  let comparisons = 0
  forge.compareBranches = async () => {
    comparisons++
    if (deferred) throw new ForgeRequestDeferred('request budget exhausted')
    return { parentSha: 'b'.repeat(40), headSha: BASE_SHA, ahead: 3 }
  }
  const h = harness({ forge })
  const slug = await seedBuild(h, { workspaceRemote: true })
  await h.store.claimLease(slug, 'running', 3_600_000)
  await h.dispatcher.tick()
  const before = await h.store.getEvents(slug)
  expect(before.filter((e) => e.type === 'target.distance').at(-1)?.payload).toMatchObject({
    count: 3,
  })
  deferred = true
  for (let poll = 0; poll < 2; poll++) {
    const report = await h.dispatcher.tick()
    expect(report.janitorDiagnostics).toEqual([])
    expect(report.janitorFailed).toBe(0)
    expect(await h.store.getEvents(slug)).toEqual(before)
  }
  deferred = false
  await h.dispatcher.tick()
  expect(comparisons).toBe(4)
  expect(await h.store.getEvents(slug)).toEqual(before)
})

test('observation-only ticks repair active account policies without claims, resumes or launches', async () => {
  const { accountPolicy } = await import('../ports/workspace/account-policy')
  const accounts = {
    claude: { kind: 'claude-subscription', credentialEnv: 'CLAUDE_ACCESS' },
    plan: { kind: 'chatgpt-subscription', credentialEnv: 'PLAN_ACCESS' },
  } as const
  let observed = 0
  let policy: unknown
  const provider: WorkspaceProvider = {
    name: 'remote-test',
    buildExecution: {
      async start() {
        throw new Error('must not launch')
      },
      async observe() {
        observed++
        const result = accountPolicy('allow-all', accounts, { CLAUDE_ACCESS: 'ready-claude' })
        policy = result.policy
        return { state: 'running', attention: result.missing.join('; ') }
      },
    },
    async provision() {
      throw new Error('must not provision')
    },
    async release() {},
  }
  const h = harness({ workspaceProvider: provider, tickets: [readyTicket('new-ticket')] })
  const slug = await seedBuild(h, { slug: 'active', workspace: false })
  await seedBuild(h, { slug: 'waiting', workspace: false })
  await h.store.append(slug, {
    actor: DISPATCHER,
    type: 'execution.started',
    payload: {
      provider: 'remote-test',
      workspaceRef: 'sandbox',
      instance: 'foreign',
      commandId: 'cmd',
    },
  })
  const report = await h.dispatcher.tick({
    observationOnly: true,
    resumeCurrent: true,
    acceptNewWork: true,
  })
  expect(observed).toBe(1)
  expect(JSON.stringify(policy)).toContain('ready-claude')
  expect(JSON.stringify(policy)).not.toContain('api.openai.com')
  expect(h.launches).toEqual([])
  expect(report.dispatched).toBe(0)
  expect((await h.store.listBuilds()).map((b) => b.slug).sort()).toEqual(['active', 'waiting'])
})

describe('Dispatcher failed ticket preparation recovery', () => {
  for (const seam of ['list', 'get', 'deposit-first', 'deposit-later'] as const) {
    test(`${seam} failure hands back and retry creates one complete hosted snapshot`, async () => {
      const remote = new MemoryBuildStore()
      await remote.ensureRepo(REPO)
      for (const name of ['a.png', 'b.png'])
        await remote.putTicketAsset(REPO, 'T-1', {
          kind: 'mock',
          name,
          layout: 'file',
          entries: [{ type: 'file', path: name, content: new TextEncoder().encode(name) }],
        })
      let broken = true
      const h = harness({
        tickets: [readyTicket('T-1')],
        wrapTickets: (source) =>
          Object.assign(source, {
            assets: {
              listTicketAssets: async (...args: Parameters<BuildStore['listTicketAssets']>) => {
                if (broken && seam === 'list') throw new Error('asset list unavailable')
                return remote.listTicketAssets(...args)
              },
              getTicketAsset: async (...args: Parameters<BuildStore['getTicketAsset']>) => {
                if (broken && seam === 'get') throw new Error('asset bytes unavailable')
                return remote.getTicketAsset(...args)
              },
            },
          }),
      })
      const put = h.store.putRepoArtifact.bind(h.store)
      let deposits = 0
      h.store.putRepoArtifact = async (...args) => {
        if (args[1].kind.startsWith('ticket-snapshot-')) {
          deposits++
          if (
            broken &&
            deposits === (seam === 'deposit-first' ? 1 : seam === 'deposit-later' ? 3 : -1)
          )
            throw new Error('snapshot deposit unavailable')
        }
        return put(...args)
      }
      await expect(h.dispatcher.tick()).rejects.toThrow('unavailable')
      expect(await h.store.listBuilds()).toEqual([])
      expect((await h.tickets.get('T-1'))?.state).toBe('Ready')
      broken = false
      await h.dispatcher.tick()
      expect((await h.store.listBuilds()).map((b) => b.slug)).toEqual(['add-rate-limiting'])
      for (const name of ['a.png', 'b.png']) {
        const asset = await h.store.getPinnedTicketAsset('add-rate-limiting', 'mock', name)
        const entry = asset?.entries[0]
        expect(entry?.type === 'file' && new TextDecoder().decode(entry.content)).toBe(name)
      }
      expect(await readPreparation(h.store)).toEqual({})
    })
  }

  async function readPreparation(store: BuildStore) {
    const { readRepositoryFacts } = await import('../store/reduced-reads')
    return (await readRepositoryFacts(store, REPO)).value.preparation
  }

  test('failed handback survives restart and respects its durable deadline with intake disabled', async () => {
    const h = harness({
      tickets: [readyTicket('T-1', { body: 'thin' })],
      authorSpec: async () => {
        throw new Error('author unavailable')
      },
    })
    const transition = h.tickets.transition.bind(h.tickets)
    let broken = true
    let calls = 0
    h.tickets.transition = async (...args) => {
      calls++
      if (broken) throw new Error('transition unavailable')
      return transition(...args)
    }
    await expect(h.dispatcher.tick()).rejects.toThrow('author unavailable')
    const pending = Object.values(await readPreparation(h.store))
    expect(pending).toHaveLength(1)
    expect(pending[0]?.recoveryError).toContain('transition unavailable')
    const restarted = harness({ store: h.store, clock: h.clock, wrapTickets: () => h.tickets })
    await restarted.dispatcher.tick({ acceptNewWork: false })
    expect(calls).toBe(1)
    broken = false
    h.clock.advance(30_000)
    await restarted.dispatcher.tick({ acceptNewWork: false })
    expect((await h.tickets.get('T-1'))?.state).toBe('Ready')
    expect(await readPreparation(h.store)).toEqual({})
    const retry = harness({
      store: h.store,
      clock: h.clock,
      wrapTickets: () => h.tickets,
      authorSpec: async () => CONFORMING_BODY,
    })
    await retry.dispatcher.tick()
    await retry.dispatcher.tick()
    expect(await h.store.listBuilds()).toHaveLength(1)
  })

  for (const afterCommit of [false, true]) {
    test(`createBuild rejection ${afterCommit ? 'after' : 'before'} commit preserves unique ownership`, async () => {
      const h = harness({ tickets: [readyTicket('T-1')] })
      const asset = (content: string) => ({
        kind: 'mock',
        name: 'pin.txt',
        layout: 'file' as const,
        entries: [
          { type: 'file' as const, path: 'pin.txt', content: new TextEncoder().encode(content) },
        ],
      })
      await h.store.putTicketAsset(REPO, 'T-1', asset('original'))
      const create = h.store.createBuild.bind(h.store)
      h.store.createBuild = async (input) => {
        if (afterCommit) await create(input)
        throw new Error('creation acknowledgement lost')
      }
      await expect(h.dispatcher.tick()).rejects.toThrow('creation acknowledgement lost')
      expect(h.tickets.transitions).toEqual(afterCommit ? [] : [{ id: 'T-1', state: 'Ready' }])
      h.store.createBuild = create
      await h.store.putTicketAsset(REPO, 'T-1', asset('replacement'))
      await h.dispatcher.tick()
      expect(await h.store.listBuilds()).toHaveLength(1)
      expect(h.launches).toEqual(['add-rate-limiting'])
      const pinned = await h.store.getPinnedTicketAsset('add-rate-limiting', 'mock', 'pin.txt')
      const entry = pinned?.entries[0]
      expect(entry?.type === 'file' && new TextDecoder().decode(entry.content)).toBe(
        afterCommit ? 'original' : 'replacement',
      )
      expect(await readPreparation(h.store)).toEqual({})
    })
  }

  test('unavailable creation readback withholds intake until exact ownership is proven', async () => {
    const h = harness({ tickets: [readyTicket('T-1')] })
    const create = h.store.createBuild.bind(h.store)
    const get = h.store.getBuild.bind(h.store)
    let unavailable = false
    h.store.createBuild = async (input) => {
      const result = await create(input)
      unavailable = true
      throw new Error(`lost acknowledgement for ${result.slug}`)
    }
    h.store.getBuild = async (slug) => {
      if (unavailable) throw new Error('readback offline')
      return get(slug)
    }
    await expect(h.dispatcher.tick()).rejects.toThrow('readback offline')
    expect(h.tickets.transitions).toEqual([])
    expect(Object.values(await readPreparation(h.store))).toHaveLength(1)
    unavailable = false
    h.store.createBuild = create
    h.clock.advance(30_000)
    await h.dispatcher.tick()
    expect(await h.store.listBuilds()).toHaveLength(1)
    expect(h.tickets.claims).toEqual(['T-1'])
    expect(h.tickets.transitions).toEqual([])
  })

  for (const seam of [
    'intent',
    'claim-confirmation',
    'creation-identity',
    'diagnostic',
    'settlement',
    'handback-ack',
    'bounce-comment',
  ] as const) {
    test(`journal and transition failure at ${seam} does not strand or incorrectly release the ticket`, async () => {
      const h = harness({
        tickets: [readyTicket('T-1', { body: 'thin' })],
        authorSpec: async () => {
          if (['diagnostic', 'handback-ack'].includes(seam)) throw new Error('author unavailable')
          return seam === 'bounce-comment' ? null : CONFORMING_BODY
        },
      })
      const append = h.store.appendRepo.bind(h.store)
      const eventTypes: Partial<Record<string, string>> = {
        intent: 'ticket-preparation.intended',
        'claim-confirmation': 'ticket-preparation.claimed',
        'creation-identity': 'ticket-preparation.creation-selected',
        diagnostic: 'ticket-preparation.failed',
        settlement: 'ticket-preparation.resolved',
      }
      const event = eventTypes[seam]
      let injected = false
      h.store.appendRepo = async (...args) => {
        if (!injected && args[1].type === event) {
          injected = true
          throw new Error('journal unavailable')
        }
        return append(...args)
      }
      if (seam === 'handback-ack') {
        const transition = h.tickets.transition.bind(h.tickets)
        h.tickets.transition = async (...args) => {
          await transition(...args)
          throw new Error('transition acknowledgement lost')
        }
      }
      if (seam === 'bounce-comment')
        h.tickets.comment = async () => {
          throw new Error('comment unavailable')
        }
      await expect(h.dispatcher.tick()).rejects.toThrow()
      if (seam === 'intent') expect(h.tickets.claims).toEqual([])
      else if (seam === 'settlement') {
        expect(await h.store.listBuilds()).toHaveLength(1)
        expect(h.tickets.transitions).toEqual([])
      } else
        expect((await h.tickets.get('T-1'))?.state).toBe(
          seam === 'bounce-comment' ? 'Triage' : 'Ready',
        )
      h.clock.advance(30_000)
      await h.dispatcher.tick({ acceptNewWork: false })
      expect(await readPreparation(h.store)).toEqual({})
    })
  }
})

/**
 * An in-memory store with an allocating store's creation identity. `keyed`
 * creates a keyed request once at its derived slug; `allocated` creates at a
 * fresh suffix the caller never learns unless the response arrives.
 */
class AllocatingStore extends MemoryBuildStore {
  private allocations = 0
  /** Commit, then lose the response, on the next create. */
  loseResponse = false
  /** Fail the next create before anything commits. */
  failBeforeCommit = false
  /** Replace the committed record's slug and ticket, for ownership fixtures. */
  commitAs?: (input: NewBuildInput, slug: string) => Promise<void>
  constructor(
    readonly mode: 'keyed' | 'allocated',
    opts: ConstructorParameters<typeof MemoryBuildStore>[0] = {},
  ) {
    super(opts)
  }
  async buildCreationIdentity() {
    return this.mode
  }
  override async createBuild(input: NewBuildInput) {
    if (this.failBeforeCommit) {
      this.failBeforeCommit = false
      throw new Error('creation request rejected before commit')
    }
    const { creationKey, ...body } = input
    const slug =
      this.mode === 'keyed' && creationKey !== undefined
        ? creationBuildSlug(body.repo, body.slug, creationKey)
        : `${projectBuildSlugBase(body.slug)}-${(++this.allocations).toString(16).padStart(24, '0')}`
    const prefix = body.branch?.startsWith('ab-node/') ? 'ab-node' : 'ab'
    if (this.commitAs) await this.commitAs(input, slug)
    const record = this.commitAs
      ? await this.getBuild(slug)
      : await super.createBuild({ ...body, slug, branch: `${prefix}/${slug}` })
    if (this.loseResponse || this.commitAs) {
      this.loseResponse = false
      throw new Error(`response lost after committing ${record?.slug}`)
    }
    return record!
  }
}

describe('Dispatcher recovery of allocated canonical build creation', () => {
  async function readPreparation(store: BuildStore) {
    const { readRepositoryFacts } = await import('../store/reduced-reads')
    return (await readRepositoryFacts(store, REPO)).value.preparation
  }
  async function resolutions(store: BuildStore) {
    return (await store.getRepoEvents(REPO))
      .filter((event) => event.type === 'ticket-preparation.resolved')
      .map((event) => {
        const { outcome, reason } = event.payload as { outcome: string; reason?: string }
        return reason === undefined ? { outcome } : { outcome, reason }
      })
  }
  const derived = (attempt: string, slug = 'add-rate-limiting') =>
    creationBuildSlug(REPO, slug, attempt)

  for (const kind of ['work', 'node'] as const) {
    test(`a keyed ${kind} creation whose response is lost settles ownership of its canonical build`, async () => {
      const store = new AllocatingStore('keyed')
      store.loseResponse = true
      const h = harness({
        store,
        tickets: [readyTicket('T-1', kind === 'node' ? { kind: 'node' } : {})],
      })
      await expect(h.dispatcher.tick()).rejects.toThrow('response lost')
      const canonical = derived('prep_1')
      expect(canonical).not.toBe('add-rate-limiting')
      expect(await store.getBuild('add-rate-limiting')).toBeNull()
      const selected = (await store.getRepoEvents(REPO)).find(
        (event) => event.type === 'ticket-preparation.creation-selected',
      )
      expect(selected?.payload).toMatchObject({ slug: 'add-rate-limiting', creationKey: 'prep_1' })
      expect(h.tickets.transitions).toEqual([])
      expect(await resolutions(store)).toEqual([{ outcome: 'owned' }])
      expect(await readPreparation(store)).toEqual({})
      for (let i = 0; i < 3; i++) await h.dispatcher.tick()
      // The janitor completes the owned build's missing dispatch boundaries.
      const types = (await store.getEvents(canonical)).map((event) => event.type)
      expect(types).toContain('spec.imported')
      expect(types).toContain(kind === 'node' ? 'node.opened' : 'workspace.provisioned')
      expect(new Set(h.launches)).toEqual(new Set(kind === 'node' ? [] : [canonical]))
      const builds = await store.listBuilds()
      expect(builds.map((record) => [record.slug, record.branch])).toEqual([
        [canonical, `${kind === 'node' ? 'ab-node' : 'ab'}/${canonical}`],
      ])
      expect(h.tickets.claims).toEqual(['T-1'])
      expect(h.tickets.transitions).toEqual([])
    })
  }

  test('repeated recovery converges on the same canonical build', async () => {
    const store = new AllocatingStore('keyed')
    store.loseResponse = true
    const h = harness({ store, tickets: [readyTicket('T-1')] })
    const append = store.appendRepo.bind(store)
    let failures = 2
    store.appendRepo = async (...args) => {
      if (args[1].type === 'ticket-preparation.resolved' && failures-- > 0)
        throw new Error('settlement unavailable')
      return append(...args)
    }
    await expect(h.dispatcher.tick()).rejects.toThrow('settlement unavailable')
    h.clock.advance(30_000)
    await expect(h.dispatcher.tick({ acceptNewWork: false })).resolves.toMatchObject({
      janitorFailed: 1,
    })
    h.clock.advance(30_000)
    await h.dispatcher.tick({ acceptNewWork: false })
    expect(await readPreparation(store)).toEqual({})
    await h.dispatcher.tick()
    expect((await store.listBuilds()).map((record) => record.slug)).toEqual([derived('prep_1')])
    expect(h.tickets.transitions).toEqual([])
  })

  test('confirmed keyed absence hands back and a retry creates exactly one build', async () => {
    const store = new AllocatingStore('keyed')
    store.failBeforeCommit = true
    const h = harness({ store, tickets: [readyTicket('T-1')] })
    await expect(h.dispatcher.tick()).rejects.toThrow('rejected before commit')
    expect(h.tickets.transitions).toEqual([{ id: 'T-1', state: 'Ready' }])
    expect(await resolutions(store)).toEqual([{ outcome: 'handed-back' }])
    const reports = (await store.getRepoEvents(REPO)).filter(
      (event) => event.type === 'ticket.handed-back',
    )
    expect(reports.map((event) => event.payload)).toEqual([
      {
        ticket: expect.objectContaining({ id: 'T-1' }),
        attempt: 'prep_1',
        cause: 'preparation-failed',
        state: 'Ready',
        role: 'ready',
      },
    ])
    await h.dispatcher.tick()
    await h.dispatcher.tick()
    expect((await store.listBuilds()).map((record) => record.slug)).toEqual([derived('prep_2')])
  })

  test('an unavailable canonical readback retries without a ticket transition', async () => {
    const store = new AllocatingStore('keyed')
    store.loseResponse = true
    const h = harness({ store, tickets: [readyTicket('T-1')] })
    const get = store.getBuild.bind(store)
    let offline = true
    store.getBuild = async (slug) => {
      if (offline && slug === derived('prep_1')) throw new Error('canonical readback offline')
      return get(slug)
    }
    await expect(h.dispatcher.tick()).rejects.toThrow('canonical readback offline')
    expect(h.tickets.transitions).toEqual([])
    expect(Object.values(await readPreparation(store))[0]?.recoveryError).toContain(
      'canonical readback offline',
    )
    offline = false
    h.clock.advance(30_000)
    await h.dispatcher.tick()
    expect(await resolutions(store)).toEqual([{ outcome: 'owned' }])
    expect(await store.listBuilds()).toHaveLength(1)
    expect(h.tickets.transitions).toEqual([])
  })

  test('a foreign build at the canonical slug is never adopted', async () => {
    const store = new AllocatingStore('keyed')
    const other = { source: 'fake', id: 'OTHER', title: 'other' }
    store.commitAs = async (input, slug) => {
      const created = input.created!
      await MemoryBuildStore.prototype.createBuild.call(store, {
        slug,
        repo: input.repo,
        ticket: other,
        branch: `ab/${slug}`,
        created: { ...created, payload: { ...created.payload, ticket: other } },
      })
    }
    const h = harness({ store, tickets: [readyTicket('T-1')] })
    await expect(h.dispatcher.tick()).rejects.toThrow('response lost')
    const [resolution] = await resolutions(store)
    expect(resolution?.outcome).toBe('abandoned')
    expect(resolution?.reason).toContain(`Conflicting build ownership at ${derived('prep_1')}`)
    expect(h.tickets.transitions).toEqual([])
    expect((await h.tickets.get('T-1'))?.state).toBe('Doing')
  })

  test('builds at both the proposed and canonical slugs abandon as ambiguous', async () => {
    const store = new AllocatingStore('keyed')
    store.commitAs = async (input, slug) => {
      const { creationKey: _, ...body } = input
      await MemoryBuildStore.prototype.createBuild.call(store, body)
      await MemoryBuildStore.prototype.createBuild.call(store, {
        ...body,
        slug,
        branch: `ab/${slug}`,
      })
    }
    const h = harness({ store, tickets: [readyTicket('T-1')] })
    await expect(h.dispatcher.tick()).rejects.toThrow('response lost')
    const [resolution] = await resolutions(store)
    expect(resolution?.outcome).toBe('abandoned')
    expect(resolution?.reason).toContain(
      `Ambiguous creation identity: builds at add-rate-limiting and ${derived('prep_1')}`,
    )
    expect(h.tickets.transitions).toEqual([])
  })

  // Without a creation key an allocating store's absence is not evidence:
  // a create that committed under an unrecorded slug and one rejected before
  // committing look the same, so both abandon rather than hand back.
  for (const committed of [true, false]) {
    test(`an unkeyed allocating creation ${committed ? 'that committed' : 'rejected before commit'} ends with an unknown outcome`, async () => {
      const store = new AllocatingStore('allocated')
      if (committed) store.loseResponse = true
      else store.failBeforeCommit = true
      const h = harness({ store, tickets: [readyTicket('T-1')] })
      const first = await h.dispatcher.tick().catch((error: unknown) => error)
      expect(String(first)).toContain(committed ? 'response lost' : 'rejected before commit')
      const selected = (await store.getRepoEvents(REPO)).find(
        (event) => event.type === 'ticket-preparation.creation-selected',
      )
      expect(selected?.payload).not.toHaveProperty('creationKey')
      const [resolution] = await resolutions(store)
      expect(resolution?.outcome).toBe('abandoned')
      expect(resolution?.reason).toContain('Creation outcome unknown')
      expect(resolution?.reason).toContain('ticket T-1')
      expect(h.tickets.transitions).toEqual([])
      for (let i = 0; i < 3; i++) {
        h.clock.advance(30_000)
        const report = await h.dispatcher.tick()
        expect(report.janitorDiagnostics).toEqual([])
      }
      expect(await store.listBuilds()).toHaveLength(committed ? 1 : 0)
      expect(h.tickets.claims).toEqual(['T-1'])
      expect(h.tickets.transitions).toEqual([])
    })
  }

  test('a successful keyed creation makes no recovery reads', async () => {
    const store = new AllocatingStore('keyed')
    const h = harness({ store, tickets: [readyTicket('T-1')] })
    const create = store.createBuild.bind(store)
    const get = store.getBuild.bind(store)
    let created = false
    let readsAfterCreate = 0
    store.createBuild = async (input) => {
      const record = await create(input)
      created = true
      return record
    }
    store.getBuild = async (slug) => {
      if (created && slug !== derived('prep_1')) readsAfterCreate++
      return get(slug)
    }
    await h.dispatcher.tick()
    expect(readsAfterCreate).toBe(0)
    expect(await resolutions(store)).toEqual([{ outcome: 'owned' }])
    expect(h.launches).toEqual([derived('prep_1')])
  })
})

test('preparation recovery runs at full capacity, retains unrelated state, and bounds its batch', async () => {
  const h = harness({
    tickets: Array.from({ length: 10 }, (_, i) => readyTicket(`T-${i}`, { state: 'Doing' })),
  })
  await h.store.ensureRepo(REPO)
  await seedBuild(h, { slug: 'occupies-capacity', attached: true })
  for (let i = 0; i < 10; i++) {
    const ticket = { source: 'fake', id: `T-${i}` }
    await h.store.appendRepo(REPO, {
      actor: DISPATCHER,
      type: 'ticket-preparation.intended',
      payload: { attempt: `prep-${i}`, ticket, readyState: 'Ready', claimedState: 'Doing' },
    })
    await h.store.appendRepo(REPO, {
      actor: DISPATCHER,
      type: 'ticket-preparation.claimed',
      payload: { attempt: `prep-${i}`, ticket },
    })
  }
  let calls = 0
  const get = h.tickets.get.bind(h.tickets)
  h.tickets.get = async (...args) => {
    calls++
    return get(...args)
  }
  await h.dispatcher.tick({ acceptNewWork: false })
  expect(h.tickets.transitions).toHaveLength(8)
  expect(calls).toBe(8)
  await h.tickets.transition('T-8', 'Review')
  await h.dispatcher.tick({ acceptNewWork: false })
  expect((await get('T-8'))?.state).toBe('Review')
  expect((await get('T-9'))?.state).toBe('Ready')
  expect(
    (await (await import('../store/reduced-reads')).readRepositoryFacts(h.store, REPO)).value
      .preparation,
  ).toEqual({})
  h.clock.advance(86_400_000)
  await h.dispatcher.tick({ acceptNewWork: false })
  expect(calls).toBe(10)
})

for (const type of [
  'ticket-preparation.creation-selected',
  'ticket-preparation.resolved',
] as const) {
  test(`post-commit ${type} rejection recovers without releasing an owned claim`, async () => {
    const h = harness({ tickets: [readyTicket('T-1')] })
    const append = h.store.appendRepo.bind(h.store)
    let failed = false
    h.store.appendRepo = async (...args) => {
      const result = await append(...args)
      if (!failed && args[1].type === type) {
        failed = true
        throw new Error('append acknowledgement lost')
      }
      return result
    }
    await expect(h.dispatcher.tick()).rejects.toThrow('append acknowledgement lost')
    const owned = type === 'ticket-preparation.resolved'
    expect(await h.store.listBuilds()).toHaveLength(owned ? 1 : 0)
    expect(h.tickets.transitions).toHaveLength(owned ? 0 : 1)
    await h.dispatcher.tick()
    expect(await h.store.listBuilds()).toHaveLength(1)
    await h.dispatcher.tick({ acceptNewWork: false })
    expect(h.tickets.transitions).toHaveLength(owned ? 0 : 1)
    // Only an abandonment records claim certainty.
    for (const event of await h.store.getRepoEvents(REPO)) {
      if (event.type === 'ticket-preparation.resolved') {
        expect(event.payload.outcome).not.toBe('abandoned')
        expect(event.payload).not.toHaveProperty('claimed')
      }
    }
  })
}

test('100 and 100,000 preparation facts leave a bounded reduced answer and zero-row quiet ticks', async () => {
  const { seedPreparationHistory, memoryRepositoryReadCounter } = await import(
    '../testing/reduced-read-budget'
  )
  const { readRepositoryFacts } = await import('../store/reduced-reads')
  const { RemoteBuildStore } = await import('../store/remote/client')
  let previousBytes: number | undefined
  let abandonRows: number | undefined
  for (const length of [100, 100_000]) {
    const clock = manualClock()
    const store = new RowCountingStore({ clock })
    // A keyed attempt: recovery point-reads its proposed and canonical slugs.
    await seedPreparationHistory(store, REPO, length, {
      slug: 'pending-build',
      creationKey: 'pending',
    })
    const counter = memoryRepositoryReadCounter(store, REPO)
    const facts = await readRepositoryFacts(store, REPO)
    expect(Object.keys(facts.value.preparation)).toEqual(['pending'])
    expect(facts.value.preparation.pending?.creationKey).toBe('pending')
    expect(counter.rows).toBe(length + 3)
    counter.reset()
    const bytes = JSON.stringify(facts.value.preparation).length
    if (previousBytes !== undefined) expect(bytes).toBe(previousBytes)
    previousBytes = bytes
    store.drainRows()
    const calls: string[] = []
    for (let i = 0; i < 2; i++) {
      const remote = new RemoteBuildStore({
        url: 'https://budget.test',
        fetchFn: (async (url, init) => {
          calls.push(String(url))
          const request = JSON.parse(String(init?.body))
          const { catalogIdentity: _, ...answer } = await store.getReducerValue(
            { kind: 'repo', repo: REPO },
            request,
          )
          return Response.json(answer)
        }) as typeof fetch,
      })
      expect((await readRepositoryFacts(remote, REPO, true)).value.preparation).toEqual(
        facts.value.preparation,
      )
    }
    expect(calls).toEqual(
      Array(2).fill('https://budget.test/repos/%2Frepos%2Forigin/reducer-values'),
    )
    const buildReads: string[] = []
    for (const method of [
      'getBuild',
      'listBuilds',
      'listBuildsForRepo',
      'getRepoBuildDigests',
    ] as const) {
      const read = (store[method] as (...args: unknown[]) => Promise<unknown>).bind(store)
      Object.assign(store, {
        [method]: async (...args: unknown[]) => {
          buildReads.push(method === 'getBuild' ? `getBuild:${String(args[0])}` : method)
          return read(...args)
        },
      })
    }
    const h = harness({ store, clock })
    const get = h.tickets.get.bind(h.tickets)
    let ticketReads = 0
    h.tickets.get = async () => {
      throw new Error('parked recovery must not read tickets')
    }
    await h.dispatcher.tick({ acceptNewWork: false })
    await h.dispatcher.tick({ acceptNewWork: false })
    expect(store.drainRows()).toBe(0)
    // The only row is the pass state the first pass recorded (#1493).
    expect(counter.rows).toBe(1)
    counter.reset()
    const quietBuildReads = buildReads.splice(0)
    await h.dispatcher.tick({ acceptNewWork: false })
    expect(buildReads.splice(0)).toEqual(quietBuildReads.slice(quietBuildReads.length / 2))
    expect(counter.rows).toBe(0)
    // The parked attempt comes due and is abandoned: one diagnostic, at the
    // same read cost for both history lengths, and never repeated.
    h.tickets.add(readyTicket('pending', { state: 'Doing' }))
    h.tickets.get = async (id) => {
      ticketReads++
      return get(id)
    }
    clock.set('2099-01-01T00:00:01.000Z')
    const abandoning = await h.dispatcher.tick({ acceptNewWork: false })
    // Exactly the two candidate point reads beyond a quiet tick's reads, at
    // both history lengths; no listing or digest enumeration.
    expect(buildReads.splice(0)).toEqual([
      ...quietBuildReads.slice(quietBuildReads.length / 2),
      'getBuild:pending-build',
      `getBuild:${creationBuildSlug(REPO, 'pending-build', 'pending')}`,
    ])
    expect(abandoning.janitorDiagnostics.filter((line) => line.includes('ticket pending'))).toEqual(
      [expect.stringContaining('preparation pending abandoned; claim unconfirmed')],
    )
    expect(ticketReads).toBe(1)
    const rows = counter.rows + store.drainRows()
    if (abandonRows !== undefined) expect(rows).toBe(abandonRows)
    abandonRows = rows
    counter.reset()
    for (let i = 0; i < 2; i++) {
      const idle = await h.dispatcher.tick({ acceptNewWork: false })
      expect(idle.janitorDiagnostics).toEqual([])
    }
    expect(store.drainRows()).toBe(0)
    expect(counter.rows).toBe(0)
    expect(ticketReads).toBe(1)
  }
}, 30_000)

test('failed diagnostic deposits retain earlier durable claim evidence for later recovery', async () => {
  const h = harness({
    tickets: [readyTicket('T-1', { body: 'thin' })],
    authorSpec: async () => {
      throw new Error('original author failure')
    },
  })
  const append = h.store.appendRepo.bind(h.store)
  const transition = h.tickets.transition.bind(h.tickets)
  h.store.appendRepo = async (...args) => {
    if (['ticket-preparation.failed', 'ticket-preparation.recovery-failed'].includes(args[1].type))
      throw new Error('diagnostic store unavailable')
    return append(...args)
  }
  h.tickets.transition = async () => {
    throw new Error('handback unavailable')
  }
  await expect(h.dispatcher.tick()).rejects.toThrow('original author failure')
  const { readRepositoryFacts } = await import('../store/reduced-reads')
  expect(
    Object.values((await readRepositoryFacts(h.store, REPO)).value.preparation)[0]?.claimed,
  ).toBe(true)
  h.store.appendRepo = append
  h.tickets.transition = transition
  const restarted = harness({ store: h.store, clock: h.clock, wrapTickets: () => h.tickets })
  await restarted.dispatcher.tick({ acceptNewWork: false })
  expect((await h.tickets.get('T-1'))?.state).toBe('Ready')
  expect((await readRepositoryFacts(h.store, REPO)).value.preparation).toEqual({})
})

test('failed handback settlement recognizes Ready without transitioning a second time', async () => {
  const h = harness({
    tickets: [readyTicket('T-1', { body: 'thin' })],
    authorSpec: async () => {
      throw new Error('author unavailable')
    },
  })
  const append = h.store.appendRepo.bind(h.store)
  let fail = true
  h.store.appendRepo = async (...args) => {
    if (fail && args[1].type === 'ticket-preparation.resolved') {
      fail = false
      throw new Error('settlement unavailable')
    }
    return append(...args)
  }
  await expect(h.dispatcher.tick()).rejects.toThrow('settlement unavailable')
  expect(h.tickets.transitions).toEqual([{ id: 'T-1', state: 'Ready' }])
  h.clock.advance(30_000)
  await h.dispatcher.tick({ acceptNewWork: false })
  expect(h.tickets.transitions).toEqual([{ id: 'T-1', state: 'Ready' }])
})

test('an intended claim without confirmation cannot release a ticket in Doing', async () => {
  const h = harness({ tickets: [readyTicket('T-1', { state: 'Doing' })] })
  await h.store.ensureRepo(REPO)
  await h.store.appendRepo(REPO, {
    actor: DISPATCHER,
    type: 'ticket-preparation.intended',
    payload: {
      attempt: 'uncertain',
      ticket: { source: 'fake', id: 'T-1' },
      readyState: 'Ready',
      claimedState: 'Doing',
    },
  })
  let recoveryReads = 0
  const get = h.tickets.get.bind(h.tickets)
  h.tickets.get = async (id) => {
    recoveryReads++
    return get(id)
  }
  const first = await h.dispatcher.tick({ acceptNewWork: false })
  expect(first.janitorDiagnostics).toEqual([
    expect.stringContaining(
      'ticket T-1 (fake): preparation uncertain abandoned; claim unconfirmed',
    ),
  ])
  expect(first.janitorFailed).toBe(0)
  expect(
    (await (await import('../store/reduced-reads')).readRepositoryFacts(h.store, REPO)).value
      .preparation,
  ).toEqual({})
  h.clock.advance(86_400_000)
  const second = await h.dispatcher.tick({ acceptNewWork: false })
  expect(second.janitorDiagnostics).toEqual([])
  expect(recoveryReads).toBe(1)
  const resolution = (await h.store.getRepoEvents(REPO)).find(
    (e) => e.type === 'ticket-preparation.resolved',
  )
  expect(resolution?.payload).toMatchObject({ outcome: 'abandoned', claimed: false })
  expect(h.tickets.transitions).toEqual([])
  expect(h.tickets.claims).toEqual([])
})

describe('abandoned ticket preparation diagnostics', () => {
  const causes = ['uncertain-claim', 'changed', 'missing', 'slug-conflict'] as const
  const expected: Record<(typeof causes)[number], string[]> = {
    'uncertain-claim': ['claim unconfirmed (provider outcome unknown', 'observed in state Doing'],
    changed: ['claim confirmed', 'externally changed to state Review'],
    missing: ['claim confirmed', 'Ticket no longer exists'],
    'slug-conflict': ['claim confirmed', 'Conflicting build ownership at add-rate-limiting'],
  }

  function scenario(cause: (typeof causes)[number], deferred: boolean) {
    let missing = false
    let failRecoveryRead = false
    const h = harness({
      tickets: [
        readyTicket('T-1', {
          body: cause === 'changed' || cause === 'missing' ? 'thin' : undefined,
        }),
      ],
      authorSpec: async () => {
        if (cause === 'changed') h.tickets.add(readyTicket('T-1', { state: 'Review' }))
        if (cause === 'missing') missing = true
        failRecoveryRead = deferred
        throw new Error('author unavailable')
      },
    })
    const claim = h.tickets.claim.bind(h.tickets)
    h.tickets.claim = async (id) => {
      await claim(id)
      if (cause !== 'uncertain-claim') return true
      failRecoveryRead = deferred
      throw new Error('claim response lost')
    }
    h.tickets.transition = async () => {
      throw new Error('handback must not run')
    }
    let ticketReads = 0
    const get = h.tickets.get.bind(h.tickets)
    h.tickets.get = async (id) => {
      if (id === 'T-1') ticketReads++
      if (failRecoveryRead) {
        failRecoveryRead = false
        throw new Error('provider read offline')
      }
      return missing ? null : get(id)
    }
    const create = h.store.createBuild.bind(h.store)
    const getBuild = h.store.getBuild.bind(h.store)
    if (cause === 'slug-conflict') {
      const other = { source: 'fake', id: 'OTHER', title: 'other' }
      h.store.createBuild = async (input) => {
        const created = input.created
        if (!created) throw new Error('dispatch creates with a build.created event')
        await create({
          ...input,
          ticket: other,
          created: { ...created, payload: { ...created.payload, ticket: other } },
        } as typeof input)
        failRecoveryRead = deferred
        throw new Error('creation acknowledgement lost')
      }
      h.store.getBuild = async (slug) => {
        if (failRecoveryRead) {
          failRecoveryRead = false
          throw new Error('build readback offline')
        }
        return getBuild(slug)
      }
    }
    return { h, reads: () => ticketReads }
  }

  async function resolution(h: Harness, cause: (typeof causes)[number]) {
    const events = (await h.store.getRepoEvents(REPO)).filter(
      (e) => e.type === 'ticket-preparation.resolved',
    )
    expect(events).toHaveLength(1)
    const payload = events[0]?.payload as {
      outcome: string
      reason: string
      attempt: string
      claimed?: boolean
    }
    expect(payload.outcome).toBe('abandoned')
    // The durable claim certainty matches the diagnostic's claim clause.
    const confirmed = expected[cause].includes('claim confirmed')
    expect(payload.claimed).toBe(confirmed)
    return payload
  }

  for (const cause of causes) {
    test(`inline ${cause} abandonment reports its recorded reason in the tick failure`, async () => {
      const { h } = scenario(cause, false)
      const error = await h.dispatcher.tick().then(
        () => undefined,
        (e: unknown) => e,
      )
      expect(error).toBeInstanceOf(AggregateError)
      const message = (error as Error).message
      expect(message).toContain(
        cause === 'uncertain-claim'
          ? 'claim response lost'
          : cause === 'slug-conflict'
            ? 'creation acknowledgement lost'
            : 'author unavailable',
      )
      const { reason, attempt } = await resolution(h, cause)
      expect(message).toContain(`ticket T-1 (fake): preparation ${attempt} abandoned`)
      expect(message).toContain(reason)
      for (const part of expected[cause]) expect(message).toContain(part)
      expect(message.split(`preparation ${attempt} abandoned`)).toHaveLength(2)
      expect(h.tickets.transitions).toEqual([])
      const later = await h.dispatcher.tick({ acceptNewWork: false })
      expect(later.janitorDiagnostics.join('\n')).not.toContain(attempt)
    })

    test(`deferred ${cause} abandonment reports once on the abandoning tick`, async () => {
      const { h, reads } = scenario(cause, true)
      await expect(h.dispatcher.tick()).rejects.toThrow('recovery failed')
      expect((await h.store.getRepoEvents(REPO)).map((e) => e.type)).toContain(
        'ticket-preparation.recovery-failed',
      )
      const parked = await h.dispatcher.tick({ acceptNewWork: false })
      expect(parked.janitorDiagnostics.join('\n')).not.toContain('abandoned')
      h.clock.advance(30_000)
      const report = await h.dispatcher.tick({ acceptNewWork: false })
      const { reason, attempt } = await resolution(h, cause)
      const lines = report.janitorDiagnostics.filter((line) => line.includes(attempt))
      expect(lines).toHaveLength(1)
      expect(lines[0]).toContain(reason)
      for (const part of expected[cause]) expect(lines[0]).toContain(part)
      expect(report.janitorFailed).toBe(0)
      const settled = reads()
      for (let i = 0; i < 2; i++) {
        const idle = await h.dispatcher.tick({ acceptNewWork: false })
        expect(idle.janitorDiagnostics.join('\n')).not.toContain(attempt)
      }
      expect(reads()).toBe(settled)
      expect(h.tickets.transitions).toEqual([])
    })
  }

  async function seedUncertain(h: Harness) {
    await h.store.ensureRepo(REPO)
    await h.store.appendRepo(REPO, {
      actor: DISPATCHER,
      type: 'ticket-preparation.intended',
      payload: {
        attempt: 'uncertain',
        ticket: { source: 'fake', id: 'T-1' },
        readyState: 'Ready',
        claimedState: 'Doing',
      },
    })
  }

  test('a later stage failure still carries the deferred abandonment, once', async () => {
    const h = harness({
      tickets: [readyTicket('T-1', { state: 'Doing' }), readyTicket('T-2', { body: 'thin' })],
      authorSpec: async () => {
        throw new Error('unrelated author failure')
      },
    })
    await seedUncertain(h)
    let t1Reads = 0
    const get = h.tickets.get.bind(h.tickets)
    h.tickets.get = async (id) => {
      if (id === 'T-1') t1Reads++
      return get(id)
    }
    const error = await h.dispatcher.tick().then(
      () => undefined,
      (e: unknown) => e,
    )
    const message = (error as Error).message
    expect(message).toContain('unrelated author failure')
    const resolved = (await h.store.getRepoEvents(REPO)).find(
      (e) => e.type === 'ticket-preparation.resolved' && e.payload.attempt === 'uncertain',
    )
    const reason = (resolved?.payload as { reason?: string } | undefined)?.reason ?? 'missing'
    expect(message).toContain(reason)
    expect(message).toContain('claim unconfirmed')
    expect(message.split('preparation uncertain abandoned')).toHaveLength(2)
    const next = await h.dispatcher.tick({ acceptNewWork: false })
    expect(next.janitorDiagnostics.join('\n')).not.toContain('preparation uncertain')
    expect(t1Reads).toBe(1)
  })

  test('a typed later-stage rejection keeps its type and carries the abandonment', async () => {
    const h = harness({ tickets: [readyTicket('T-1', { state: 'Doing' })] })
    await seedUncertain(h)
    h.tickets.listReady = async () => {
      throw new TicketSourceRateLimitError('fake', 1_800_000_120_000)
    }
    const error = await h.dispatcher.tick().then(
      () => undefined,
      (e: unknown) => e,
    )
    expect(error).toBeInstanceOf(TicketSourceRateLimitError)
    expect((error as Error).message).toContain('preparation uncertain abandoned; claim unconfirmed')
  })

  test('a non-Error rejection is wrapped with its cause and the abandonment', async () => {
    const h = harness({ tickets: [readyTicket('T-1', { state: 'Doing' })] })
    await seedUncertain(h)
    h.tickets.listReady = async () => {
      throw 'provider string failure'
    }
    const error = await h.dispatcher.tick().then(
      () => undefined,
      (e: unknown) => e,
    )
    expect(error).toBeInstanceOf(AggregateError)
    expect((error as AggregateError).cause).toBe('provider string failure')
    expect((error as Error).message).toContain('provider string failure')
    expect((error as Error).message).toContain('preparation uncertain abandoned')
  })
})

test('recovery diagnostics retain a confirmed claim and original error when earlier appends fail', async () => {
  const h = harness({ tickets: [readyTicket('T-1')] })
  const append = h.store.appendRepo.bind(h.store)
  const transition = h.tickets.transition.bind(h.tickets)
  h.store.appendRepo = async (...args) => {
    if (['ticket-preparation.claimed', 'ticket-preparation.failed'].includes(args[1].type))
      throw new Error('claim journal unavailable')
    return append(...args)
  }
  h.tickets.transition = async () => {
    throw new Error('handback unavailable')
  }
  await expect(h.dispatcher.tick()).rejects.toThrow('claim journal unavailable')
  const { readRepositoryFacts } = await import('../store/reduced-reads')
  const pending = Object.values((await readRepositoryFacts(h.store, REPO)).value.preparation)
  expect(pending[0]).toMatchObject({
    claimed: true,
    error: 'claim journal unavailable',
    recoveryError: 'handback unavailable',
  })
  h.store.appendRepo = append
  h.tickets.transition = transition
  h.clock.advance(30_000)
  const restarted = harness({ store: h.store, clock: h.clock, wrapTickets: () => h.tickets })
  await restarted.dispatcher.tick({ acceptNewWork: false })
  expect((await h.tickets.get('T-1'))?.state).toBe('Ready')
})

test('failed recovery batches do not starve attempts that have never been retried', async () => {
  const h = harness({
    tickets: Array.from({ length: 10 }, (_, i) => readyTicket(`T-${i}`, { state: 'Doing' })),
  })
  await h.store.ensureRepo(REPO)
  for (let i = 0; i < 10; i++) {
    const ticket = { source: 'fake', id: `T-${i}` }
    await h.store.appendRepo(REPO, {
      actor: DISPATCHER,
      type: 'ticket-preparation.intended',
      payload: {
        attempt: `prep-${i}`,
        ticket,
        readyState: 'Ready',
        claimedState: 'Doing',
      },
    })
    await h.store.appendRepo(REPO, {
      actor: DISPATCHER,
      type: 'ticket-preparation.claimed',
      payload: { attempt: `prep-${i}`, ticket },
    })
  }
  const transition = h.tickets.transition.bind(h.tickets)
  h.tickets.transition = async (id, state) => {
    if (Number(id.slice(2)) < 8) throw new Error('handback unavailable')
    return transition(id, state)
  }
  expect(
    (await h.dispatcher.tick({ acceptNewWork: false })).janitorDiagnostics.join(' '),
  ).toContain('handback unavailable')
  expect(h.tickets.transitions).toEqual([])
  h.clock.advance(60_000)
  expect(
    (await h.dispatcher.tick({ acceptNewWork: false })).janitorDiagnostics.join(' '),
  ).toContain('handback unavailable')
  expect(h.tickets.transitions).toEqual([
    { id: 'T-8', state: 'Ready' },
    { id: 'T-9', state: 'Ready' },
  ])
})

test('recovery diagnostics preserve Triage when bounce and primary diagnostic deposits fail', async () => {
  const h = harness({ tickets: [readyTicket('T-1', { body: 'invalid spec' })] })
  const append = h.store.appendRepo.bind(h.store)
  const transition = h.tickets.transition.bind(h.tickets)
  h.store.appendRepo = async (...args) => {
    if (
      ['ticket-preparation.handback-selected', 'ticket-preparation.failed'].includes(args[1].type)
    )
      throw new Error('bounce journal unavailable')
    return append(...args)
  }
  h.tickets.transition = async () => {
    throw new Error('transition unavailable')
  }
  await expect(h.dispatcher.tick()).rejects.toThrow('bounce journal unavailable')
  const { readRepositoryFacts } = await import('../store/reduced-reads')
  expect(
    Object.values((await readRepositoryFacts(h.store, REPO)).value.preparation)[0]?.handback,
  ).toBe('Triage')
  h.store.appendRepo = append
  h.tickets.transition = transition
  h.clock.advance(30_000)
  const restarted = harness({ store: h.store, clock: h.clock, wrapTickets: () => h.tickets })
  await restarted.dispatcher.tick({ acceptNewWork: false })
  expect(h.tickets.transitions).toEqual([{ id: 'T-1', state: 'Triage' }])
})

test('failed preparation readback does not block sibling janitor or lease recovery', async () => {
  const h = harness({ tickets: [readyTicket('T-stuck', { state: 'Doing' })] })
  await h.store.ensureRepo(REPO)
  const merged = await seedBuild(h, {
    slug: 'preparation-merged-sibling',
    pr: { ...PR, number: 93 },
  })
  const stale = await seedBuild(h, { slug: 'preparation-stale-sibling' })
  h.forge.setPrState(93, { state: 'merged', sha: 'squash-sibling' })
  await h.store.appendRepo(REPO, {
    actor: DISPATCHER,
    type: 'ticket-preparation.intended',
    payload: {
      attempt: 'stuck',
      ticket: { source: 'fake', id: 'T-stuck' },
      readyState: 'Ready',
      claimedState: 'Doing',
    },
  })
  h.tickets.get = async () => {
    throw new Error('provider unavailable')
  }
  const report = await h.dispatcher.tick({ acceptNewWork: false })
  expect(report.janitorFailed).toBe(1)
  expect(report.janitorDiagnostics.join(' ')).toContain('provider unavailable')
  expect(report.merged).toBe(1)
  expect(report.swept).toBe(1)
  expect(reduceBuild(await h.store.getEvents(merged)).status).toBe('done')
  expect(h.launches).toContain(stale)
  expect(
    Object.keys(
      (await (await import('../store/reduced-reads')).readRepositoryFacts(h.store, REPO)).value
        .preparation,
    ),
  ).toEqual(['stuck'])
})

/** A waiting node with one unavailable presence request and a paused leaf
 * targeting it; `counts` tracks snapshots and node-writer claims. */
async function unavailablePresenceFixture(padding: number) {
  const forge = new FakeForge()
  const parent = 'b'.repeat(40)
  const head = 'c'.repeat(40)
  forge.seedCommit(BASE_SHA)
  forge.seedCommit(parent, [BASE_SHA])
  forge.seedCommit(head, [parent])
  forge.seedCommit('d'.repeat(40), [head])
  forge.remoteBranches.set('main', parent)
  forge.remoteBranches.set('ab-node/waiting', head)
  forge.nodeComparisons.set('main...ab-node/waiting', 1)
  const counts = { snapshots: 0, claims: 0 }
  const snapshot = forge.rewrite.snapshot
  forge.rewrite.snapshot = async (args) => {
    counts.snapshots++
    return snapshot(args)
  }
  const dispatchForge = new Proxy(forge, {
    get(target, key) {
      if (key === 'snapshotBase')
        return async () => {
          counts.snapshots++
          return parent
        }
      const value = Reflect.get(target, key, target)
      return typeof value === 'function' ? value.bind(target) : value
    },
  })
  const exec: Exec = async (args) => ({
    stdout: args.includes('rev-list') ? '1' : '',
    stderr: '',
    exitCode: 0,
  })
  const h = harness({ dispatchForge, exec, repoOrigin: 'https://github.com/acme/repo' })
  await h.store.ensureRepo(REPO)
  await h.store.createBuild({ slug: 'waiting', repo: REPO, branch: 'ab-node/waiting' })
  await h.store.append('waiting', {
    actor: DISPATCHER,
    type: 'build.created',
    payload: {
      repo: REPO,
      baseBranch: 'main',
      kind: 'node',
      ticket: { source: 'fake', id: 'WAIT' },
    },
  })
  await h.store.append('waiting', {
    actor: DISPATCHER,
    type: 'node.opened',
    payload: { sha: BASE_SHA },
  })
  // Exact sampled source mapping avoids manufacturing Git history in this fixture.
  await h.store.append('waiting', {
    actor: KERNEL,
    type: 'node.inventory',
    payload: {
      head,
      base: BASE_SHA,
      builds: [],
      foreign: [],
    },
  })
  await h.store.append('waiting', {
    actor: DISPATCHER,
    type: 'node.restack-requested',
    payload: {
      id: 'nested',
      reason: 'presence',
      branch: 'main',
      parent,
      dependent: { source: 'fake', id: 'D' },
      identities: ['build:ancestor-change'],
    },
  })
  for (let i = 0; i < padding; i++)
    await h.store.append('waiting', {
      actor: KERNEL,
      type: 'node.parent-distance',
      payload: { base: BASE_SHA, parent, branch: 'main', count: 1 },
    })
  forge.setPrState(77, { state: 'open', mergeable: true })
  const child = await seedBuild(h, {
    slug: 'targeting-leaf',
    pr: { number: 77, url: 'https://example/77', headSha: head },
  })
  await h.store.append(child, {
    actor: DISPATCHER,
    type: 'build.created',
    payload: {
      ticket: { source: 'fake', id: 'CHILD' },
      repo: REPO,
      baseBranch: 'ab-node/waiting',
      target: { build: 'waiting', ticket: { source: 'fake', id: 'WAIT' } },
    },
  })
  await h.store.append(child, { actor: DISPATCHER, type: 'build.paused', payload: {} })
  const claim = h.store.claimNodeWriter.bind(h.store)
  h.store.claimNodeWriter = async (...args) => {
    counts.claims++
    return claim(...args)
  }
  return { forge, dispatchForge, exec, h, parent, head, counts }
}

test('node contribution recovery reads only the unrecorded-node index, at any landing count', async () => {
  const { measureStoreReads } = await import('../testing/reduced-read-budget')
  const costs: unknown[] = []
  for (const landed of [10, 1000]) {
    const h = harness()
    const merge = async (slug: string, sha: string, kind: 'work' | 'node' = 'work') => {
      await h.store.createBuild({ slug, repo: REPO })
      await h.store.append(slug, {
        actor: DISPATCHER,
        type: 'build.created',
        payload: { repo: REPO, baseBranch: 'main', ticket: { source: 'fake', id: slug }, kind },
      })
      await h.store.append(slug, { actor: DISPATCHER, type: 'pr.merged', payload: { sha } })
    }
    for (let i = 0; i < landed; i++)
      await merge(`leaf-${i}`, (i + 1).toString(16).padStart(40, '0'))
    await merge('node', 'e'.repeat(40), 'node')
    await h.store.append('node', {
      actor: DISPATCHER,
      type: 'node.contribution-recorded',
      payload: {
        landing: 'e'.repeat(40),
        head: 'c'.repeat(40),
        base: 'b'.repeat(40),
        identities: ['build:leaf-0'],
      },
    })
    const recover = Reflect.get(h.dispatcher, 'recoverNodeContributions') as () => Promise<void>
    const metrics = await measureStoreReads(h.store as MemoryBuildStore, () =>
      recover.call(h.dispatcher),
    )
    expect(metrics.calls).toEqual({ listLandings: 1 })
    expect(metrics.rows).toBe(0)
    costs.push(metrics.calls)
  }
  expect(costs[1]).toEqual(costs[0])
})

const idleTickCosts = new Map<number, { reduced: number; listings: number }>()
test.each([10, 1000])(
  'unavailable presence assessments stay idle across restart, with a mixed-version deferred landing (%i events)',
  async (padding) => {
    const { forge, dispatchForge, exec, h, parent, head, counts } =
      await unavailablePresenceFixture(padding)
    // A repository build with a confirmed landing that this runtime defers.
    await h.store.createBuild({ slug: 'deferred-landed', repo: REPO })
    await h.store.append('deferred-landed', {
      actor: DISPATCHER,
      type: 'build.created',
      payload: { repo: REPO, baseBranch: 'main', ticket: { source: 'fake', id: 'DEFERRED' } },
    })
    await h.store.append('deferred-landed', {
      actor: DISPATCHER,
      type: 'pr.merged',
      payload: { sha: 'e'.repeat(40) },
    })
    const { newerFact, seedNewerMemoryFact } = await import('../testing/newer-writer')
    const seq = (await h.store.getEvents('deferred-landed')).length + 1
    seedNewerMemoryFact(h.store as MemoryBuildStore, newerFact(seq, 'decisive', 'deferred-landed'))
    const first = await h.dispatcher.tick({ acceptNewWork: false })
    expect(first.janitorDiagnostics).toEqual([])
    expect(counts.snapshots).toBe(2)
    expect(counts.claims).toBe(1)

    // The deferred build is decisive-deferred and carries a confirmed
    // landing; the fingerprint's landing component is the repository landing
    // revision, which counts it like any other landing.
    const { readBuildDigests } = await import('../store/reduced-reads')
    const { landingRevisionKey, presenceAncestry } = await import('../kernel/change-presence')
    const { restackAvailabilityFingerprint } = await import('../kernel/node-restack-demand')
    const deferred = (await readBuildDigests(h.store, REPO)).get('deferred-landed')!
    expect(deferred.mergedSha).toBe('e'.repeat(40))
    expect(deferred.compatibility?.decisiveFacts ?? 0).toBeGreaterThan(0)
    expect(await h.store.listLandings(REPO, { slugs: ['deferred-landed'] })).toEqual([
      { slug: 'deferred-landed', sha: 'e'.repeat(40) },
    ])
    const state = reduceBuild(await h.store.getEvents('waiting'))
    const facts = {
      buildFacts: async (slug: string) => (await readBuildFacts(h.store, slug)).value,
    }
    const landingKey = await landingRevisionKey(h.store, REPO)
    const fingerprint = async (key = landingKey, parentSha = parent) =>
      restackAvailabilityFingerprint(
        state,
        'ab-node/waiting',
        'main',
        head,
        parentSha,
        await presenceAncestry(facts, ['waiting']),
        key,
      )
    const recorded = state.nodeRestack?.availability?.fingerprint
    expect(recorded).toBeDefined()
    expect(await fingerprint()).toBe(recorded!)
    // A moved landing revision or parent is relevant evidence.
    expect(await fingerprint(`${landingKey}0`)).not.toBe(recorded!)
    expect(await fingerprint(landingKey, 'f'.repeat(40))).not.toBe(recorded!)

    // Let ordinary polling reduce the assessment checkpoint and the deferral.
    await h.dispatcher.tick({ acceptNewWork: false })
    await h.dispatcher.tick({ acceptNewWork: false })
    const deferredEvents = (await h.store.getEvents('deferred-landed')).length
    const { memoryRepositoryReadCounter } = await import('../testing/reduced-read-budget')
    const counter = memoryRepositoryReadCounter(h.store as MemoryBuildStore, REPO)
    let listings = 0
    let repoScans = 0
    const listBuilds = h.store.listBuilds.bind(h.store)
    h.store.listBuilds = async (...args) => {
      listings++
      return listBuilds(...args)
    }
    const listBuildsForRepo = h.store.listBuildsForRepo.bind(h.store)
    h.store.listBuildsForRepo = async (...args) => {
      repoScans++
      return listBuildsForRepo(...args)
    }
    // The availability check reads landing evidence by revision only: no
    // listing and no repository digest read inside the node cascade.
    let cascading = 0
    const inCascade: Record<string, number> = {}
    for (const method of [
      'listBuilds',
      'listBuildsForRepo',
      'getRepoBuildDigests',
      'getRepoLandingRevision',
      'listLandings',
    ] as const) {
      const original = (h.store[method] as (...args: unknown[]) => Promise<unknown>).bind(h.store)
      Reflect.set(h.store, method, async (...args: unknown[]) => {
        if (cascading > 0) inCascade[method] = (inCascade[method] ?? 0) + 1
        return original(...args)
      })
    }
    const traceCascade = (dispatcher: typeof h.dispatcher) => {
      const cascade = Reflect.get(dispatcher, 'cascadeNode') as (
        ...args: unknown[]
      ) => Promise<void>
      Reflect.set(dispatcher, 'cascadeNode', async (...args: unknown[]) => {
        cascading++
        try {
          return await cascade.apply(dispatcher, args)
        } finally {
          cascading--
        }
      })
    }
    const perTick: { reduced: number; listings: number; cascade: string }[] = []
    const idle = async (dispatcher: typeof h.dispatcher) => {
      const reduced = counter.reducedCalls
      const listed = listings
      for (const key of Object.keys(inCascade)) delete inCascade[key]
      await dispatcher.tick({ acceptNewWork: false })
      perTick.push({
        reduced: counter.reducedCalls - reduced,
        listings: listings - listed,
        cascade: JSON.stringify(inCascade),
      })
      expect(inCascade).toEqual({ getRepoLandingRevision: 1 })
    }
    traceCascade(h.dispatcher)
    const commands = h.execCalls.length
    for (let n = 0; n < 3; n++) await idle(h.dispatcher)
    const restarted = harness({
      store: h.store,
      dispatchForge,
      exec,
      repoOrigin: 'https://github.com/acme/repo',
    })
    traceCascade(restarted.dispatcher)
    // A fresh process pays its own one-time warmup; measure from its second tick.
    await restarted.dispatcher.tick({ acceptNewWork: false })
    const warm = perTick.length
    for (let n = 0; n < 3; n++) await idle(restarted.dispatcher)
    expect(counter.rows).toBe(0)
    expect(counter.buildRows).toBe(0)
    expect(counter.buildRowsBySlug.size).toBe(0)
    expect(repoScans).toBe(0)
    expect(new Set(perTick.slice(0, warm).map((t) => JSON.stringify(t))).size).toBe(1)
    expect(new Set(perTick.slice(warm).map((t) => JSON.stringify(t))).size).toBe(1)
    // Per-tick costs are independent of the node's event history.
    idleTickCosts.set(padding, perTick[0]!)
    if (idleTickCosts.size === 2) expect(idleTickCosts.get(10)).toEqual(idleTickCosts.get(1000))
    expect(counts.snapshots).toBe(2)
    expect(counts.claims).toBe(1)
    expect(h.execCalls.slice(commands).filter((args) => args.includes('log'))).toHaveLength(0)
    expect(
      h.execCalls.filter((args) => args.includes('worktree') && args.includes('add')),
    ).toHaveLength(1)
    expect(
      restarted.execCalls.filter((args) => args.includes('worktree') && args.includes('add')),
    ).toHaveLength(0)
    expect(forge.autoMergeCalls.filter((call) => !call.enabled)).toHaveLength(0)
    const observed = async () =>
      (await h.store.getEvents('waiting')).filter(
        (e) => e.type === 'node.restack-availability-observed',
      ).length
    expect(await observed()).toBe(1)

    // A relevant landing invalidates the skip once, then idles again.
    await h.store.createBuild({ slug: 'new-proof', repo: REPO })
    await h.store.append('new-proof', {
      actor: DISPATCHER,
      type: 'pr.merged',
      payload: { sha: parent },
    })
    await restarted.dispatcher.tick({ acceptNewWork: false })
    expect(counts.snapshots).toBe(4)
    await restarted.dispatcher.tick({ acceptNewWork: false })
    expect(counts.snapshots).toBe(4)
    expect(await observed()).toBe(2)
    // So does a moved node head.
    forge.remoteBranches.set('ab-node/waiting', 'd'.repeat(40))
    await restarted.dispatcher.tick({ acceptNewWork: false })
    expect(counts.snapshots).toBe(6)
    await restarted.dispatcher.tick({ acceptNewWork: false })
    expect(counts.snapshots).toBe(6)
    expect(await observed()).toBe(3)
    expect(restarted.execCalls.filter((args) => args.includes('clone'))).toHaveLength(2)
    expect(
      reduceBuild(await h.store.getEvents('waiting')).nodeRestack?.requests?.nested,
    ).toBeDefined()

    // Deferral still withholds every decision for the deferred build.
    const after = await h.store.getEvents('deferred-landed')
    expect(after).toHaveLength(deferredEvents)
    expect(after.filter((e) => e.type === 'build.compatibility-deferred')).toHaveLength(1)
    expect(after.some((e) => e.type === 'build.completed')).toBe(false)
    expect([...h.launches, ...restarted.launches]).not.toContain('deferred-landed')
  },
)

test('missing kernel Git is one durable repository condition, not per-node janitor failures', async () => {
  const forge = new FakeForge()
  const parent = 'b'.repeat(40)
  const head = 'c'.repeat(40)
  forge.seedCommit(BASE_SHA)
  forge.seedCommit(parent, [BASE_SHA])
  forge.seedCommit(head, [parent])
  forge.remoteBranches.set('main', parent)
  let gitWorks = false
  const exec: Exec = async (args) => {
    if (args[0] === 'git' && !gitWorks) throw new Error('Executable not found in $PATH: "git"')
    return { stdout: args.includes('rev-list') ? '1' : '', stderr: '', exitCode: 0 }
  }
  // A forge that can snapshot needs a kernel repository for its node work.
  const dispatchForge = new Proxy(forge, {
    get(target, key) {
      if (key === 'snapshotBase') return async () => parent
      const value = Reflect.get(target, key, target)
      return typeof value === 'function' ? value.bind(target) : value
    },
  })
  const origin = { dispatchForge, exec, repoOrigin: 'https://github.com/acme/repo' }
  const h = harness(origin)
  await h.store.ensureRepo(REPO)
  for (const slug of ['node-a', 'node-b']) {
    const branch = `ab-node/${slug}`
    forge.remoteBranches.set(branch, head)
    forge.nodeComparisons.set(`main...${branch}`, 1)
    await h.store.createBuild({ slug, repo: REPO, branch })
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'build.created',
      payload: {
        repo: REPO,
        baseBranch: 'main',
        kind: 'node',
        ticket: { source: 'fake', id: slug.toUpperCase() },
      },
    })
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'node.opened',
      payload: { sha: BASE_SHA },
    })
    await h.store.append(slug, {
      actor: KERNEL,
      type: 'node.inventory',
      payload: { head, base: BASE_SHA, builds: [], foreign: [] },
    })
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'node.restack-requested',
      payload: {
        id: `restack-${slug}`,
        reason: 'presence',
        branch: 'main',
        parent,
        dependent: { source: 'fake', id: 'D' },
        identities: ['build:ancestor-change'],
      },
    })
    const pr = slug === 'node-a' ? 77 : 78
    forge.setPrState(pr, { state: 'open', mergeable: true })
    const child = await seedBuild(h, {
      slug: `${slug}-leaf`,
      pr: { number: pr, url: `https://example/${pr}`, headSha: head },
    })
    await h.store.append(child, {
      actor: DISPATCHER,
      type: 'build.created',
      payload: {
        ticket: { source: 'fake', id: `${slug.toUpperCase()}-CHILD` },
        repo: REPO,
        baseBranch: branch,
        target: { build: slug, ticket: { source: 'fake', id: slug.toUpperCase() } },
      },
    })
    await h.store.append(child, { actor: DISPATCHER, type: 'build.paused', payload: {} })
  }
  const repoEvents = async (type: RepositoryEvent['type']) =>
    (await h.store.getRepoEvents(REPO)).filter((event) => event.type === type)
  const janitorFailures = async () =>
    (await Promise.all(['node-a', 'node-b'].map((slug) => h.store.getEvents(slug))))
      .flat()
      .filter(
        (event) =>
          event.type === 'build.janitor-attempt-failed' || event.type === 'build.janitor-failing',
      )

  const first = await h.dispatcher.tick({ acceptNewWork: false })
  expect(first.janitorFailed).toBe(0)
  const clones = h.execCalls.filter((args) => args.includes('clone')).length
  // The tick memo: the second node defers without spawning Git again.
  expect(clones).toBe(1)
  expect(await repoEvents('dispatcher.kernel-git-unavailable')).toHaveLength(1)
  expect((await repoEvents('dispatcher.kernel-git-unavailable'))[0]!.payload).toEqual({
    executable: 'git',
    detail: 'Executable not found in $PATH: "git"',
  })
  await h.dispatcher.tick({ acceptNewWork: false })
  // Fresh processes, as on every hosted invocation, read the durable condition.
  for (let n = 0; n < 2; n++)
    await harness({ store: h.store, ...origin }).dispatcher.tick({
      acceptNewWork: false,
    })
  expect(await repoEvents('dispatcher.kernel-git-unavailable')).toHaveLength(1)
  expect(await janitorFailures()).toEqual([])
  expect(
    (await (await import('../store/reduced-reads')).readRepositoryFacts(h.store, REPO)).value
      .kernelGit,
  ).toMatchObject({ executable: 'git' })

  gitWorks = true
  await harness({ store: h.store, ...origin }).dispatcher.tick({
    acceptNewWork: false,
  })
  expect(await repoEvents('dispatcher.kernel-git-recovered')).toHaveLength(1)

  // A moved node head needs a fresh kernel sample, which fails again.
  gitWorks = false
  forge.seedCommit('d'.repeat(40), [head])
  forge.remoteBranches.set('ab-node/node-a', 'd'.repeat(40))
  await harness({ store: h.store, ...origin }).dispatcher.tick({ acceptNewWork: false })
  expect(await repoEvents('dispatcher.kernel-git-unavailable')).toHaveLength(2)
  expect(await repoEvents('dispatcher.kernel-git-recovered')).toHaveLength(1)
  expect(await janitorFailures()).toEqual([])
})

for (const storeLagMs of [0, 200])
  test(`node checkpoint growth across active and idle periods with ${storeLagMs}ms store lag`, async () => {
    const clock = manualClock()
    const store = new MemoryBuildStore({ clock: () => new Date(clock().getTime() - storeLagMs) })
    const h = harness({ clock, store, tickets: [readyTicket('N', { kind: 'node' })] })
    h.forge.remoteBranches.set('main', BASE_SHA)
    await h.dispatcher.tick()
    await h.dispatcher.tick({ acceptNewWork: false })
    const node = (await h.store.listBuilds())[0]!
    const count = async () =>
      (await h.store.getEvents(node.slug)).filter((e) => e.type === 'node.poll-checked').length
    let checks = 0
    const compare = h.forge.compareBranches.bind(h.forge)
    h.forge.compareBranches = async (...args) => {
      checks++
      return compare(...args)
    }
    const tick = () =>
      harness({
        store: h.store,
        clock: h.clock,
        wrapTickets: () => h.tickets,
        dispatchForge: h.forge,
      }).dispatcher.tick({ acceptNewWork: false })
    const before = await count()
    for (let i = 0; i < 59; i++) {
      h.clock.advance(10_000)
      await tick()
    }
    const active = (await count()) - before
    const activeChecks = checks
    for (let i = 0; i < 37; i++) {
      h.clock.advance(10_000)
      await tick()
    }
    expect(active).toBe(0)
    expect(activeChecks).toBe(177)
    expect((await count()) - before - active).toBe(4)
    expect(checks - activeChecks).toBe(12)
    for (let i = 0; i < 3; i++) {
      await h.store.append(node.slug, {
        actor: humanActor('test'),
        type: 'build.hold-requested',
        payload: {},
      })
      await tick()
    }
    expect((await count()) - before - active).toBe(7)
  }, 30_000)

for (const variant of ['empty-range', 'landed'] as const)
  test(`fresh polling of a complete ${variant} node prepares nothing and has bounded reads`, async () => {
    const h = harness({ tickets: [readyTicket('N', { kind: 'node' })] })
    h.forge.remoteBranches.set('main', BASE_SHA)
    await h.dispatcher.tick()
    await h.dispatcher.tick({ acceptNewWork: false })
    const node = (await h.store.listBuilds())[0]!
    // The node's branch is its parent: every contribution is already upstream.
    expect((await readBuildFacts(h.store, node.slug)).value.state.nodeComparison).toMatchObject({
      ahead: 0,
    })
    await h.store.append(node.slug, {
      actor: DISPATCHER,
      type: 'integration.observed',
      payload: { openChildren: [], diagnostics: [], contributions: ['merged-child'] },
    })
    if (variant === 'landed')
      await h.store.append(node.slug, {
        actor: DISPATCHER,
        type: 'integration.landed',
        payload: {
          head: BASE_SHA,
          landed: BASE_SHA,
          provenance: 'human',
          verified: false,
          fenced: false,
        },
      })
    const { nodePollingReadBudget } = await import('../testing/reduced-read-budget')
    await nodePollingReadBudget({
      store: h.store as MemoryBuildStore,
      slug: node.slug,
      advance: (ms) => h.clock.advance(ms),
      tick: () =>
        harness({
          store: h.store,
          clock: h.clock,
          wrapTickets: () => h.tickets,
          dispatchForge: h.forge,
        }).dispatcher.tick({ acceptNewWork: false }),
    })
    const events = await h.store.getEvents(node.slug)
    expect(events.filter((event) => event.type === 'integration.prepared')).toEqual([])
    expect(h.launches).not.toContain(node.slug)
  }, 30_000)

test('fresh node polling while the node waits for a slot at full capacity has bounded reads', async () => {
  const toml = [
    'capacity = 1',
    '[commands]',
    'test = "true"',
    '[verify]',
    'steps = ["unit"]',
    '[verify.unit]',
    'kind = "check"',
    'command = "test"',
  ].join('\n')
  const h = harness({ toml, tickets: [readyTicket('N', { kind: 'node' })] })
  h.forge.remoteBranches.set('main', BASE_SHA)
  await h.dispatcher.tick()
  await h.dispatcher.tick({ acceptNewWork: false })
  const node = (await h.store.listBuilds())[0]!
  // An unrelated running leaf holds the only slot; the node has a current,
  // complete verification request and no runner.
  await seedBuild(h, { slug: 'slot-holder', attached: true })
  const { integrationConfig } = await import('../kernel/integration-state')
  const { dispatchCapacity } = await import('../kernel/dispatch-capacity')
  const before = (await readBuildFacts(h.store, node.slug)).value.state
  await h.store.append(node.slug, {
    actor: DISPATCHER,
    type: 'integration.observed',
    payload: { openChildren: [], diagnostics: [], contributions: ['merged-child'] },
  })
  await h.store.append(node.slug, {
    actor: DISPATCHER,
    type: 'integration.prepared',
    payload: {
      id: 'cycle',
      head: before.nodeComparison!.headSha,
      parent: before.nodeComparison!.parentSha,
      config: integrationConfig(parseConfig(withReadyState(toml))),
    },
  })
  const slotWaiting = async () => {
    const builds = []
    for (const record of await h.store.listBuilds()) {
      const facts = (await readBuildFacts(h.store, record.slug)).value
      builds.push({
        record,
        state: facts.state,
        workspace: facts.workspace !== null,
        provisioning: facts.provisionMarker !== undefined,
      })
    }
    return (
      dispatchCapacity(builds, 1, h.clock()).waitingNodes?.some(
        (waiting) => waiting.slug === node.slug && waiting.request === 'verification',
      ) === true
    )
  }
  expect(await slotWaiting()).toBe(true)
  const { nodePollingReadBudget } = await import('../testing/reduced-read-budget')
  await nodePollingReadBudget({
    store: h.store as MemoryBuildStore,
    slug: node.slug,
    advance: (ms) => h.clock.advance(ms),
    slotWaiting,
    tick: () =>
      harness({
        toml,
        store: h.store,
        clock: h.clock,
        wrapTickets: () => h.tickets,
        dispatchForge: h.forge,
      }).dispatcher.tick({ acceptNewWork: false }),
  })
  expect(h.launches).not.toContain(node.slug)
}, 30_000)

test('fresh node polling while an admitted node holds its slot has bounded reads (SPEC §12)', async () => {
  const toml = [
    'capacity = 1',
    '[commands]',
    'test = "true"',
    '[verify]',
    'steps = ["unit"]',
    '[verify.unit]',
    'kind = "check"',
    'command = "test"',
  ].join('\n')
  const h = harness({ toml, tickets: [readyTicket('N', { kind: 'node' })] })
  h.forge.remoteBranches.set('main', BASE_SHA)
  await h.dispatcher.tick()
  await h.dispatcher.tick({ acceptNewWork: false })
  const node = (await h.store.listBuilds())[0]!
  const { integrationConfig } = await import('../kernel/integration-state')
  const { nodeHoldsSlot } = await import('../kernel/dispatch-capacity')
  const before = (await readBuildFacts(h.store, node.slug)).value.state
  await h.store.append(node.slug, {
    actor: DISPATCHER,
    type: 'integration.observed',
    payload: { openChildren: [], diagnostics: [], contributions: ['merged-child'] },
  })
  const prepared = await h.store.append(node.slug, {
    actor: DISPATCHER,
    type: 'integration.prepared',
    payload: {
      id: 'cycle',
      head: before.nodeComparison!.headSha,
      parent: before.nodeComparison!.parentSha,
      config: integrationConfig(parseConfig(withReadyState(toml))),
    },
  })
  await h.store.append(node.slug, {
    actor: DISPATCHER,
    type: 'slot.admitted',
    payload: { request: 'verification', need: `integration:cycle:${prepared.seq}` },
  })
  // Its runner is live: the steady state of an admitted node.
  await h.store.claimLease(node.slug, 'node-runner', 3_600_000)
  const slotHeld = {
    admissions: async () =>
      (await h.store.getEvents(node.slug)).filter((event) => event.type === 'slot.admitted').length,
    held: async () => {
      const facts = (await readBuildFacts(h.store, node.slug)).value
      return nodeHoldsSlot(
        {
          record: (await h.store.getBuild(node.slug))!,
          state: facts.state,
          workspace: facts.workspace !== null,
        },
        h.clock(),
      )
    },
  }
  expect(await slotHeld.held()).toBe(true)
  const { nodePollingReadBudget } = await import('../testing/reduced-read-budget')
  await nodePollingReadBudget({
    store: h.store as MemoryBuildStore,
    slug: node.slug,
    advance: (ms) => h.clock.advance(ms),
    slotHeld,
    tick: () =>
      harness({
        toml,
        store: h.store,
        clock: h.clock,
        wrapTickets: () => h.tickets,
        dispatchForge: h.forge,
      }).dispatcher.tick({ acceptNewWork: false }),
  })
}, 30_000)

test('node child discovery against digests without node targets fails typed, never reading facts', async () => {
  const h = harness({ tickets: [readyTicket('N', { kind: 'node' })] })
  h.forge.remoteBranches.set('main', BASE_SHA)
  await h.dispatcher.tick()
  const node = (await h.store.listBuilds())[0]!
  for (let i = 0; i < 3; i++) {
    await h.store.createBuild({
      slug: `old-${i}`,
      repo: REPO,
      ticket: { source: 'fake', id: `OLD-${i}` },
      created: {
        actor: DISPATCHER,
        type: 'build.created',
        // Children of the node, so the children index names them (#1512).
        payload: {
          ticket: { source: 'fake', id: `OLD-${i}` },
          repo: REPO,
          baseBranch: 'main',
          target: { ticket: node.ticket!, build: node.slug },
        },
      },
    })
    await h.store.append(`old-${i}`, {
      actor: DISPATCHER,
      type: 'build.completed',
      payload: { outcome: 'merged' },
    })
  }
  const store = h.store as MemoryBuildStore
  const digests = store.getRepoBuildDigests.bind(store)
  store.getRepoBuildDigests = async (repo) => {
    const answer = await digests(repo)
    for (const digest of answer.values()) delete digest.nodeTargets
    return answer
  }
  const facts: string[] = []
  const reduced = store.getReducerValue.bind(store)
  store.getReducerValue = async (scope, request) => {
    if (scope.kind === 'build' && scope.slug !== node.slug && request.reducer !== 'buildDigest')
      facts.push(`${scope.slug}:${request.reducer}`)
    const answer = await reduced(scope, request)
    // A woken build's digest is re-read one at a time (#1493): the older
    // peer answers it without node targets too.
    if (request.reducer === 'buildDigest' && answer !== null && typeof answer.value === 'object')
      delete (answer.value as { nodeTargets?: unknown }).nodeTargets
    return answer
  }
  const { BuildDigestCapabilityError } = await import('../store/digest')
  await harness({
    store: h.store,
    clock: h.clock,
    wrapTickets: () => h.tickets,
    dispatchForge: h.forge,
  }).dispatcher.tick({ acceptNewWork: false })
  // The node's sweep reports the typed failure and retries; it never falls
  // back to reading each build's facts.
  const reported = (await h.store.getEvents(node.slug)).findLast(
    (event) => event.type === 'build.janitor-attempt-failed',
  )
  expect(reported?.type === 'build.janitor-attempt-failed' && reported.payload.message).toBe(
    new BuildDigestCapabilityError('old-0').message,
  )
  expect(facts).toEqual([])
})

test('fresh node child discovery reads the same at 10 and 1000 unrelated builds', async () => {
  const h = harness({
    tickets: [
      readyTicket('N', { kind: 'node' }),
      { ...readyTicket('DISCOVERED-OPEN'), target: 'N', state: 'In Progress' },
      { ...readyTicket('DISCOVERED-ABORTED'), target: 'N', state: 'In Progress' },
    ],
  })
  h.forge.remoteBranches.set('main', BASE_SHA)
  await h.dispatcher.tick()
  const node = (await h.store.listBuilds())[0]!
  for (const [slug, aborted] of [
    ['discovered-open', false],
    ['discovered-aborted', true],
  ] as const) {
    const ticket = { source: 'fake', id: slug.toUpperCase() }
    await h.store.createBuild({
      slug,
      repo: REPO,
      ticket,
      branch: `ab/${slug}`,
      created: {
        actor: DISPATCHER,
        type: 'build.created',
        payload: {
          ticket,
          repo: REPO,
          baseBranch: node.branch!,
          kind: 'work',
          target: { ticket: node.ticket!, build: node.slug },
        },
      },
    })
    // A held child and a settled abort keep every tick after the first unchanged.
    await h.store.append(
      slug,
      aborted
        ? { actor: KERNEL, type: 'build.aborted', payload: {} }
        : { actor: humanActor('test'), type: 'build.hold-requested', payload: {} },
    )
  }
  let listings = 0
  const listAll = h.tickets.listAll.bind(h.tickets)
  h.tickets.listAll = async (...args) => {
    listings++
    return listAll(...args)
  }
  await h.dispatcher.tick({ acceptNewWork: false })
  const { nodeChildDiscoveryReadBudget } = await import('../testing/reduced-read-budget')
  await nodeChildDiscoveryReadBudget({
    store: h.store as MemoryBuildStore,
    repo: REPO,
    advance: (ms) => h.clock.advance(ms),
    observed: () => listings,
    tick: () =>
      harness({
        store: h.store,
        clock: h.clock,
        wrapTickets: () => h.tickets,
        dispatchForge: h.forge,
      }).dispatcher.tick({ acceptNewWork: false }),
  })
  const { readBuildFacts } = await import('../store/reduced-reads')
  const observation = (await readBuildFacts(h.store, node.slug)).value.state.integration
    ?.observation
  // The aborted child's ticket went back to Triage, so it stays open too.
  expect(observation?.openChildren).toEqual(['DISCOVERED-ABORTED', 'DISCOVERED-OPEN'])
}, 60_000)

test('fresh node polling with many recorded child issue links has bounded reads', async () => {
  // The node's own links merge with the union on every poll, in memory only.
  const h = harness({
    tickets: [
      readyTicket('N', {
        kind: 'node',
        issueLinks: [
          { issue: 1, intent: 'closes' },
          { issue: 2, intent: 'refs' },
        ],
      }),
    ],
  })
  h.forge.remoteBranches.set('main', BASE_SHA)
  await h.dispatcher.tick()
  await h.dispatcher.tick({ acceptNewWork: false })
  const node = (await h.store.listBuilds())[0]!
  expect(reduceBuild(await h.store.getEvents(node.slug)).issueLinks).toHaveLength(2)
  const { nodePollingReadBudget } = await import('../testing/reduced-read-budget')
  await nodePollingReadBudget({
    store: h.store as MemoryBuildStore,
    slug: node.slug,
    advance: (ms) => h.clock.advance(ms),
    issueLinkChildren: true,
    tick: () =>
      harness({
        store: h.store,
        clock: h.clock,
        wrapTickets: () => h.tickets,
        dispatchForge: h.forge,
      }).dispatcher.tick({ acceptNewWork: false }),
  })
}, 60_000)

for (const failure of ['throw', 'contend'] as const)
  for (const boundary of [false, true])
    test(`node checkpoint ${failure} retries durably at ${boundary ? 'idle boundary' : 'initial anchor'}`, async () => {
      const h = harness({ tickets: [readyTicket('N', { kind: 'node' })] })
      h.forge.remoteBranches.set('main', BASE_SHA)
      await h.dispatcher.tick()
      const node = (await h.store.listBuilds())[0]!
      await h.dispatcher.tick({ acceptNewWork: false })
      if (boundary) h.clock.advance(600_000)
      else {
        // A new activity epoch requires a fresh anchor.
        await h.store.append(node.slug, {
          actor: humanActor('test'),
          type: 'build.hold-requested',
          payload: {},
        })
        h.clock.advance(10_000)
      }
      const before = reduceBuild(await h.store.getEvents(node.slug)).nodePolling
      const append = h.store.appendIfCurrent.bind(h.store)
      let rejected = false
      h.store.appendIfCurrent = async (slug, seq, event) => {
        if (event.type === 'node.poll-checked') {
          rejected = true
          if (failure === 'throw') throw new Error('interrupted checkpoint')
          return null
        }
        return append(slug, seq, event)
      }
      await h.dispatcher.tick({ acceptNewWork: false })
      expect(rejected).toBe(true)
      expect(reduceBuild(await h.store.getEvents(node.slug)).nodePolling).toEqual(before)
      h.store.appendIfCurrent = append
      if (failure === 'throw') h.clock.advance(30_000) // existing durable janitor backoff
      const fresh = harness({
        store: h.store,
        clock: h.clock,
        wrapTickets: () => h.tickets,
        dispatchForge: h.forge,
      })
      await fresh.dispatcher.tick({ acceptNewWork: false })
      const after = reduceBuild(await h.store.getEvents(node.slug)).nodePolling!
      expect(after.checkedAt).toBe(h.clock().toISOString())
      expect(after.unchangedSince).toBe(boundary ? before!.unchangedSince : after.checkedAt)
    })

test('successful changed parent observation resets the quiet anchor', async () => {
  const h = harness({ tickets: [readyTicket('N', { kind: 'node' })] })
  h.forge.remoteBranches.set('main', BASE_SHA)
  await h.dispatcher.tick()
  await h.dispatcher.tick({ acceptNewWork: false })
  const node = (await h.store.listBuilds())[0]!
  const before = reduceBuild(await h.store.getEvents(node.slug)).nodePolling!
  h.clock.advance(300_000)
  h.forge.seedCommit(BASE_SHA)
  h.forge.seedCommit('b'.repeat(40), [BASE_SHA])
  h.forge.remoteBranches.set('main', 'b'.repeat(40))
  h.forge.nodeComparisons.set(`main...${node.branch}`, 0)
  h.forge.nodeComparisons.set(`${node.branch}...main`, 1)
  await h.dispatcher.tick({ acceptNewWork: false })
  const after = reduceBuild(await h.store.getEvents(node.slug)).nodePolling!
  expect(after.activityKey).not.toBe(before.activityKey)
  expect(after.unchangedSince).toBe(h.clock().toISOString())
})

for (const classification of ['advisory', 'decisive', undefined] as const)
  test(`node tick treats opaque polling evidence as ${classification ?? 'legacy decisive'}`, async () => {
    const h = harness({ tickets: [readyTicket('N', { kind: 'node' })] })
    h.forge.remoteBranches.set('main', BASE_SHA)
    await h.dispatcher.tick()
    await h.dispatcher.tick({ acceptNewWork: false })
    const node = (await h.store.listBuilds())[0]!
    const events = await h.store.getEvents(node.slug)
    const checkpoint = events.findLast((e) => e.type === 'node.poll-checked')!
    const { seedNewerMemoryFact } = await import('../testing/newer-writer')
    seedNewerMemoryFact(h.store as MemoryBuildStore, {
      ...checkpoint,
      seq: events.length + 1,
      type: 'old-reader-unknown.node.poll-checked',
      compatibility: classification ? { ...checkpoint.compatibility!, classification } : undefined,
    })
    let reads = 0
    const compare = h.forge.compareBranches.bind(h.forge)
    h.forge.compareBranches = async (...args) => {
      reads++
      return compare(...args)
    }
    await h.dispatcher.tick({ acceptNewWork: false })
    expect(reads > 0).toBe(classification === 'advisory')
    expect(reduceBuild(await h.store.getEvents(node.slug)).compatibility.decisiveFacts).toBe(
      classification === 'advisory' ? 0 : 1,
    )
  })

test('incomplete node observation cannot advance an idle deadline', async () => {
  const h = harness({ tickets: [readyTicket('N', { kind: 'node' })] })
  h.forge.remoteBranches.set('main', BASE_SHA)
  await h.dispatcher.tick()
  await h.dispatcher.tick({ acceptNewWork: false })
  const node = (await h.store.listBuilds())[0]!
  const before = reduceBuild(await h.store.getEvents(node.slug)).nodePolling!
  h.clock.advance(600_000)
  const compare = h.forge.compareBranches.bind(h.forge)
  h.forge.compareBranches = async () => {
    throw new Error('incomplete comparison')
  }
  await h.dispatcher.tick({ acceptNewWork: false })
  expect(reduceBuild(await h.store.getEvents(node.slug)).nodePolling).toEqual(before)
  h.forge.compareBranches = compare
  h.clock.advance(30_000)
  await h.dispatcher.tick({ acceptNewWork: false })
  expect(reduceBuild(await h.store.getEvents(node.slug)).nodePolling?.checkedAt).toBe(
    h.clock().toISOString(),
  )
})

for (const failure of ['transport', 'capability absent'])
  test(`target observation fails closed with stale local refs: ${failure}`, async () => {
    const h = harness({
      exec: async () => ({
        stdout: `${'b'.repeat(40)}\trefs/heads/main\n`,
        stderr: '',
        exitCode: 0,
      }),
    })
    const slug = await seedBuild(h)
    await h.store.claimLease(slug, 'live', 3_600_000)
    if (failure === 'capability absent')
      Object.defineProperty(h.forge, 'remoteBranchSha', { value: undefined })
    else
      h.forge.remoteBranchSha = async () => {
        throw new Error(failure)
      }
    const before = (await h.store.getEvents(slug)).filter((e) => e.type === 'target.moved')
    const report = await h.dispatcher.tick()
    expect(report.janitorDiagnostics.some((s) => s.includes('target observation failed'))).toBe(
      true,
    )
    expect((await h.store.getEvents(slug)).filter((e) => e.type === 'target.moved')).toEqual(before)
    expect(h.execCalls.some((cmd) => cmd[1] === 'ls-remote')).toBe(false)
    expect(h.forge.rewrites).toEqual([])
  })

test('target read rate limits retain the accepted tip, enter cooldown, and recover without local refs', async () => {
  const h = harness()
  const slug = await seedBuild(h)
  await h.store.claimLease(slug, 'live', 3_600_000)
  let limited = true
  let calls = 0
  const resetAt = new Date(h.clock().getTime() + 60_000).toISOString()
  h.forge.remoteBranchSha = async () => {
    calls++
    if (limited)
      throw {
        forgeFailure: 'autobuild.forge-failure.v1',
        message: 'target rate limit',
        details: { kind: 'rate-limited', resetAt },
      }
    return BASE_SHA
  }
  const before = (await h.store.getEvents(slug)).filter((e) => e.type === 'target.moved')
  await h.dispatcher.tick()
  expect(
    (await h.store.getRepoEvents(REPO)).some((e) => e.type === 'dispatcher.forge-degraded'),
  ).toBe(true)
  await h.dispatcher.tick()
  expect(calls).toBe(1)
  expect((await h.store.getEvents(slug)).filter((e) => e.type === 'target.moved')).toEqual(before)
  limited = false
  h.clock.advance(60_001)
  await h.dispatcher.tick()
  expect(
    (await h.store.getRepoEvents(REPO)).some((e) => e.type === 'dispatcher.forge-recovered'),
  ).toBe(true)
  expect(h.execCalls.some((cmd) => cmd[1] === 'ls-remote')).toBe(false)
})

test('missing account admission survives fresh kernels without build failures, then recovers automatically', async () => {
  const accounts = {
    billing: { kind: 'claude-subscription', credentialEnv: 'BILLING_TOKEN' },
  } as const
  let available = false
  const missingAccounts = () =>
    missingAccountCredentials(
      accounts,
      available ? { BILLING_TOKEN: 'opaque' } : {},
      'project-secrets',
    )
  const first = harness({ tickets: [readyTicket('CRED-1')], missingAccounts })
  await first.dispatcher.tick({ resumeCurrent: true })
  expect(first.launches).toEqual([])
  expect(await first.store.listBuilds()).toEqual([])
  for (let n = 0; n < 5; n++) {
    const fresh = harness({ store: first.store, tickets: [readyTicket('CRED-1')], missingAccounts })
    await fresh.dispatcher.tick({ resumeCurrent: true })
    expect(fresh.launches).toEqual([])
  }
  let journal = await first.store.getRepoEvents(REPO)
  expect(journal.filter((e) => e.type === 'account.credentials-unavailable')).toHaveLength(1)
  available = true
  const recovered = harness({
    store: first.store,
    tickets: [readyTicket('CRED-1')],
    missingAccounts,
  })
  await recovered.dispatcher.tick({ resumeCurrent: true })
  expect(recovered.launches).toHaveLength(1)
  journal = await first.store.getRepoEvents(REPO)
  expect(journal.filter((e) => e.type === 'account.credentials-recovered')).toHaveLength(1)
  const record = (await first.store.listBuilds())[0]!
  expect(
    (await first.store.getEvents(record.slug)).some(
      (e) => e.type === 'infrastructure.failed' || e.type === 'dispatch.failed',
    ),
  ).toBe(false)
})
test('a typed provisioning race records repository attention and spends no infrastructure attempts', async () => {
  const accounts = {
    billing: { kind: 'claude-subscription', credentialEnv: 'BILLING_TOKEN' },
  } as const
  const h = harness({ tickets: [readyTicket('RACE-1')], missingAccounts: () => [] })
  const provision = h.workspaces.provision.bind(h.workspaces)
  h.workspaces.provision = async () => {
    throw new MissingAccountCredentialsError(missingAccountCredentials(accounts, {}))
  }
  for (let n = 0; n < 5; n++) await h.dispatcher.tick({ resumeCurrent: true })
  const record = (await h.store.listBuilds())[0]!
  const events = await h.store.getEvents(record.slug)
  expect(
    events.some(
      (e) =>
        e.type === 'infrastructure.failed' ||
        e.type === 'dispatch.failed' ||
        e.type === 'escalation.raised',
    ),
  ).toBe(false)
  h.workspaces.provision = provision
  await h.dispatcher.tick({ resumeCurrent: true })
  expect(h.launches).toHaveLength(1)
})

test('concurrent credential races serialize against the durable account condition', async () => {
  const h = harness()
  await h.dispatcher.tick()
  const error = new MissingAccountCredentialsError(
    missingAccountCredentials(
      { billing: { kind: 'claude-subscription', credentialEnv: 'BILLING_TOKEN' } },
      {},
    ),
  )
  await Promise.all([
    h.dispatcher.holdForMissingAccounts(error),
    h.dispatcher.holdForMissingAccounts(error),
  ])
  expect(
    (await h.store.getRepoEvents(REPO)).filter((e) => e.type === 'account.credentials-unavailable'),
  ).toHaveLength(1)
})

test.each([
  ['unknown-fence', 'fake'],
  ['preservation', 'fake'],
  ['receipt', 'fake'],
  ['reap', 'fake'],
  ['reap', 'local-git'],
] as const)(
  'workspace replacement retries safely after %s failure (%s forge)',
  async (failure, forgeName) => {
    let failing = true
    let reaped = 0
    let fences = 0
    let restored: import('../ports/types').WorkspacePreservationHead[] | undefined
    let archives: 'local' | 'remote' | undefined
    const sha = 'f'.repeat(40)
    const heads = [
      {
        sha,
        remoteRef: `refs/autobuild/archive/test-build/${sha}`,
        role: 'branch' as const,
        commits: [sha, 'e'.repeat(40)],
      },
    ]
    const provider: WorkspaceProvider = {
      name: 'checkpoint-fixture',
      preservation: async () => {
        if (failing && failure === 'preservation') throw new Error('archive readback unavailable')
        return { outcome: 'preserved', heads }
      },
      recovery: {
        fence: async () => {
          fences++
          return failing && failure === 'unknown-fence'
            ? { outcome: 'unknown', error: 'stop unconfirmed' }
            : { outcome: 'confirmed' }
        },
        reap: async () => {
          const events = await h.store.getEvents(slug)
          expect(events.some((event) => event.type === 'workspace.fenced')).toBe(true)
          expect(events.some((event) => event.type === 'workspace.commits-preserved')).toBe(true)
          if (failing && failure === 'reap') throw new Error('delete unavailable')
          reaped++
          return { outcome: 'confirmed', snapshots: { outcome: 'confirmed', deleted: 0 } }
        },
      },
      provision: async (input) => {
        restored = input.restoration
        archives = input.restorationArchives
        return {
          provider: 'checkpoint-fixture',
          ref: 'replacement',
          path: '/replacement',
          branch: input.branch,
          base: { source: 'existing', sha },
        }
      },
      release: async () => {},
    }
    const h = harness({ workspaceProvider: provider })
    // Restoration reads archives where preservation wrote them: only
    // local-git keeps archive refs in the local repository.
    Object.defineProperty(h.forge, 'name', { value: forgeName })
    const slug = await seedBuild(h, { workspaceProvider: provider.name, workspaceRef: 'source' })
    const append = h.store.appendIfCurrent.bind(h.store)
    h.store.appendIfCurrent = async (...args) => {
      if (failing && failure === 'receipt' && args[2].type === 'workspace.commits-preserved')
        throw new Error('receipt store unavailable')
      return append(...args)
    }
    await h.dispatcher.tick({ acceptNewWork: false })
    expect(reaped).toBe(0)
    if (failure !== 'reap')
      expect(
        (await h.store.getEvents(slug)).filter(
          (event) =>
            event.type === 'infrastructure.failed' &&
            event.payload.operation === 'reconcile' &&
            event.payload.cleanupPending,
        ),
      ).toHaveLength(1)
    expect(
      (await h.store.getEvents(slug)).some((event) => event.type === 'workspace.released'),
    ).toBe(false)
    failing = false
    await h.dispatcher.tick({ acceptNewWork: false })
    await h.dispatcher.drainProvisioning()
    expect(reaped).toBe(1)
    expect(fences).toBe(2)
    expect(restored).toEqual(heads)
    expect(archives).toBe(forgeName === 'local-git' ? 'local' : 'remote')
    expect(
      (await h.store.getEvents(slug)).filter(
        (event) => event.type === 'workspace.commits-preserved',
      ),
    ).toHaveLength(1)
  },
)

test.each(['current', 'exact', 'ancestor', 'divergent'] as const)(
  'replacement after a node rewrite never restores a superseded branch head (%s release)',
  async (release) => {
    const { preserveGitCommits, restoreGitCommits } = await import(
      '../ports/workspace/commit-preservation'
    )
    const { gitRewrite } = await import('../ports/forge/git-rewrite')
    const { spawnExec } = await import('../ports/workspace/git-worktree')
    const git = async (args: string[], cwd: string) => {
      const result = await spawnExec(
        ['git', '-c', 'user.email=ab@test.invalid', '-c', 'user.name=ab-test', ...args],
        { cwd },
      )
      if (result.exitCode !== 0) throw new Error(`git ${args.join(' ')}: ${result.stderr}`)
      return result.stdout.trim()
    }
    const root = await mkdtemp(join(tmpdir(), 'ab-superseded-release-'))
    try {
      const slug = 'superseded-release'
      const branch = `ab/${slug}`
      const origin = join(root, 'origin.git')
      const source = join(root, 'source')
      await git(['init', '-q', '--bare', origin], tmpdir())
      await git(['init', '-q', '-b', 'main', source], tmpdir())
      await git(['commit', '-q', '--allow-empty', '-m', 'base'], source)
      await git(['remote', 'add', 'origin', origin], source)
      const base = await git(['rev-parse', 'HEAD'], source)
      const tree = await git(['rev-parse', 'HEAD^{tree}'], source)
      const commit = (parent: string, message: string) =>
        git(['commit-tree', tree, '-p', parent, '-m', message], source)
      // base ← A ← P was published, then node rewrites replaced P with Q and Q with Q2.
      const a = await commit(base, 'published ancestor')
      const p = await commit(a, 'published, then replaced')
      const q = await commit(base, 'node rewrite')
      const q2 = await commit(q, 'second node rewrite')
      const d = await commit(base, 'unpublished divergent work')
      const archive = (sha: string) => `refs/autobuild/archive/${slug}/${sha}`
      await git(['push', '-q', 'origin', 'main', `${p}:refs/heads/${branch}`], source)
      // The released workspace's local branch still lags the published rewrite.
      const local = { current: p, exact: p, ancestor: a, divergent: d }[release]
      await git(['update-ref', `refs/heads/${branch}`, local], source)
      let replacements = 0
      const provider: WorkspaceProvider = {
        name: 'superseded-fixture',
        // `current` honours the bounded record; the others model receipts
        // written before it existed (or by a provider that ignores it).
        preservation: async (input) => ({
          outcome: 'preserved',
          heads: await preserveGitCommits({
            ...input,
            replaced: release === 'current' ? input.replaced : undefined,
            base,
            exec: spawnExec,
            workspacePath: source,
            archive: gitRewrite(spawnExec, false).archive,
          }),
        }),
        recovery: {
          fence: async () => ({ outcome: 'confirmed' }),
          reap: async () => ({
            outcome: 'confirmed',
            snapshots: { outcome: 'confirmed', deleted: 0 },
          }),
        },
        provision: async (input) => {
          // The first attempt fails transiently, so a second rewrite lands
          // between the release and the provision that succeeds.
          if (++replacements === 1) throw new Error('sandbox capacity unavailable')
          const path = join(root, `replacement-${replacements}`)
          await git(['clone', '-q', '--branch', input.branch, origin, path], root)
          const { skipped } = await restoreGitCommits({
            exec: spawnExec,
            workspacePath: path,
            branch: input.branch,
            heads: input.restoration ?? [],
            replaced: input.restorationReplaced,
          })
          return {
            provider: 'superseded-fixture',
            ref: path,
            path,
            branch: input.branch,
            base: { source: 'existing', sha: await git(['rev-parse', 'HEAD'], path) },
            ...(skipped.length ? { restorationSkipped: skipped } : {}),
          }
        },
        release: async () => {},
      }
      const h = harness({ workspaceProvider: provider })
      await seedBuild(h, { slug, workspaceProvider: provider.name, workspaceRef: 'source' })
      const rewrite = async (id: string, previous: string, head: string) => {
        await git(
          [
            'push',
            '-q',
            '-f',
            'origin',
            `${head}:refs/heads/${branch}`,
            `${previous}:${archive(previous)}`,
          ],
          source,
        )
        for (const write of [
          {
            type: 'node.writer-reserved',
            payload: {
              id,
              operation: 'restack',
              expected: previous,
              parent: head,
              oldBase: base,
              archive: archive(previous),
              changes: [],
              upstreamBuilds: [],
              merges: [],
            },
          },
          { type: 'node.publish-intended', payload: { id, head } },
          { type: 'node.rewritten', payload: { id, previous, head } },
          { type: 'node.writer-settled', payload: { id, outcome: 'completed' } },
        ] as const)
          await h.store.append(slug, { actor: KERNEL, ...write } as EventWrite)
      }
      await rewrite('first', p, q)
      await h.dispatcher.tick({ acceptNewWork: false })
      await h.dispatcher.drainProvisioning()
      // The node branch is rewritten again between release and provisioning.
      expect((await h.store.getEvents(slug)).some((e) => e.type === 'workspace.released')).toBe(
        true,
      )
      await rewrite('second', q, q2)
      h.clock.advance(10 * 60_000)
      await h.dispatcher.tick({ acceptNewWork: false })
      await h.dispatcher.drainProvisioning()
      const events = await h.store.getEvents(slug)
      const receipt = events.findLast((e) => e.type === 'workspace.commits-preserved')
      expect(receipt?.type === 'workspace.commits-preserved' && receipt.payload.heads).toEqual([
        expect.objectContaining({
          sha: local,
          role: release === 'current' ? 'producer' : 'branch',
        }),
      ])
      // The published branch is never touched.
      expect(await git(['rev-parse', `refs/heads/${branch}`], origin)).toBe(q2)
      const provisioned = events.filter(
        (e) => e.type === 'workspace.provisioned' && e.payload.ref !== 'source',
      )
      const failures = events.filter(
        (e) =>
          e.type === 'infrastructure.failed' &&
          e.payload.error.includes('would overwrite divergent branch work'),
      )
      expect(replacements).toBeGreaterThan(1)
      if (release === 'divergent') {
        expect(provisioned).toHaveLength(0)
        expect(failures.length).toBeGreaterThan(0)
        return
      }
      expect(failures).toHaveLength(0)
      expect(provisioned).toHaveLength(1)
      const [replacement] = provisioned
      const payload =
        replacement?.type === 'workspace.provisioned' ? replacement.payload : undefined
      expect(payload?.base.sha).toBe(q2)
      expect(payload?.restorationSkipped).toEqual(
        release === 'current' ? undefined : [{ sha: local, reason: 'superseded' }],
      )
    } finally {
      await rm(root, { recursive: true, force: true })
    }
  },
)

/** A recovery-capable provider whose environment `g0` was flagged
 * `cleanup-required`; it records every recovery call in order. */
function flaggedWorkspaceFixture(opts: { preservation?: () => Promise<never> } = {}) {
  const calls: string[] = []
  const generations: Array<number | undefined> = []
  const provider: WorkspaceProvider = {
    name: 'flagged-fixture',
    preservation: async () => {
      calls.push('preserve')
      if (opts.preservation) return opts.preservation()
      return { outcome: 'absent' }
    },
    recovery: {
      fence: async () => {
        calls.push('fence')
        return { outcome: 'confirmed' }
      },
      reap: async (handle) => {
        calls.push(`reap:${handle.ref}`)
        return { outcome: 'confirmed', snapshots: { outcome: 'confirmed', deleted: 0 } }
      },
    },
    provision: async (input) => {
      calls.push(`provision:g${input.generation ?? 0}`)
      generations.push(input.generation)
      return {
        provider: 'flagged-fixture',
        ref: `g${input.generation ?? 0}`,
        path: '/vercel/sandbox/workspace',
        branch: input.branch,
        base: { source: 'existing', sha: BASE_SHA },
      }
    },
    release: async () => {},
  }
  return { provider, calls, generations }
}

async function seedFlaggedWorkspace(
  h: Harness,
  slug: string,
  opts: { attached?: boolean; ended?: boolean } = {},
): Promise<void> {
  await seedBuild(h, {
    slug,
    ticketId: `T-${slug}`,
    workspace: false,
    attached: opts.attached ?? false,
  })
  await h.store.append(slug, {
    actor: DISPATCHER,
    type: 'workspace.cleanup-required',
    payload: {
      provider: 'flagged-fixture',
      ref: 'g0',
      path: '/vercel/sandbox/workspace',
      remote: true,
      branch: `ab/${slug}`,
      base: { source: 'existing', sha: BASE_SHA },
    },
  })
  if (opts.ended) {
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'execution.started',
      payload: { provider: 'flagged-fixture', workspaceRef: 'g0', instance: 'old' },
    })
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'execution.ended',
      payload: { workspaceRef: 'g0', instance: 'old', outcome: 'completed', exitCode: 0 },
    })
  }
}

describe('cleanup-required workspaces are replaced, never launched into', () => {
  test('a dispatch retry reaps the flagged environment and provisions the next generation', async () => {
    const fixture = flaggedWorkspaceFixture()
    const slug = 'flagged-dispatch'
    const h = harness({
      tickets: [readyTicket(`T-${slug}`)],
      workspaceProvider: fixture.provider,
      onLaunch: () => {
        fixture.calls.push('launch')
      },
    })
    await seedFlaggedWorkspace(h, slug)
    await h.dispatcher.tick({ acceptNewWork: false })
    await h.dispatcher.drainProvisioning()
    expect(fixture.calls.slice(0, 4)).toEqual(['fence', 'preserve', 'reap:g0', 'provision:g1'])
    expect(fixture.calls.indexOf('launch')).toBeGreaterThan(fixture.calls.indexOf('provision:g1'))
    const types = (await h.store.getEvents(slug)).map((event) => event.type)
    const order = [
      'workspace.cleanup-required',
      'workspace.fenced',
      'workspace.commits-lost',
      'infrastructure.cleanup-attempted',
      'workspace.released',
      'workspace.provision-started',
      'workspace.provisioned',
    ].map((type) => types.indexOf(type as (typeof types)[number]))
    expect(order.every((index) => index >= 0)).toBe(true)
    expect([...order].sort((a, b) => a - b)).toEqual(order)
    const started = (await h.store.getEvents(slug)).find(
      (event) => event.type === 'workspace.provision-started',
    )
    expect(started?.payload).toMatchObject({ generation: 1 })
    const lost = (await h.store.getEvents(slug)).find(
      (event) => event.type === 'workspace.commits-lost',
    )
    expect(lost?.payload).toMatchObject({ shas: [] })
    expect(h.launches).toEqual([slug])
  })

  test('a failing release of one build is recorded against it while other builds advance', async () => {
    const fixture = flaggedWorkspaceFixture({
      preservation: async () => {
        throw new Error('chdir /vercel/sandbox/workspace: no such file or directory')
      },
    })
    const h = harness({ workspaceProvider: fixture.provider })
    await seedFlaggedWorkspace(h, 'flagged-a')
    await seedBuild(h, {
      slug: 'healthy-b',
      workspaceProvider: 'flagged-fixture',
      workspaceRef: 'b',
    })
    await h.store.append('healthy-b', {
      actor: DISPATCHER,
      type: 'execution.started',
      payload: { provider: 'flagged-fixture', workspaceRef: 'b', instance: 'old' },
    })
    await h.store.append('healthy-b', {
      actor: DISPATCHER,
      type: 'execution.ended',
      payload: { workspaceRef: 'b', instance: 'old', outcome: 'completed', exitCode: 0 },
    })
    h.clock.advance(10 * 60_000)
    await h.dispatcher.tick({ acceptNewWork: false })
    const failed = (await h.store.getEvents('flagged-a')).filter(
      (event) => event.type === 'infrastructure.failed',
    )
    expect(failed).toHaveLength(1)
    expect(failed[0]!.payload).toMatchObject({ operation: 'reconcile', cleanupPending: true })
    expect(
      (await h.store.getEvents('flagged-a')).some((event) => event.type === 'workspace.released'),
    ).toBe(false)
    expect(fixture.calls).not.toContain('reap:g0')
    expect(h.launches).toEqual(['healthy-b'])
  })

  test('the lease sweep reaps a flagged workspace whose execution ended in place', async () => {
    const fixture = flaggedWorkspaceFixture()
    const h = harness({ workspaceProvider: fixture.provider })
    const slug = 'flagged-ended'
    await seedFlaggedWorkspace(h, slug, { attached: true, ended: true })
    h.clock.advance(10 * 60_000)
    await h.dispatcher.tick({ acceptNewWork: false })
    await h.dispatcher.drainProvisioning()
    expect(fixture.calls.slice(0, 4)).toEqual(['fence', 'preserve', 'reap:g0', 'provision:g1'])
    const events = await h.store.getEvents(slug)
    expect(events.some((event) => event.type === 'workspace.released')).toBe(true)
    // The only launch follows the next generation's provision.
    expect(h.launches).toEqual([slug])
    expect(events.filter((event) => event.type === 'workspace.provisioned')).toMatchObject([
      { payload: { ref: 'g1' } },
    ])
  })

  test('launch refuses a flagged workspace', async () => {
    const fixture = flaggedWorkspaceFixture()
    const h = harness({ workspaceProvider: fixture.provider })
    const slug = 'flagged-launch'
    await seedFlaggedWorkspace(h, slug, { attached: true })
    const launch = (
      h.dispatcher as unknown as {
        launch: (slug: string, launched: Set<string>) => Promise<LaunchRunnerResult>
      }
    ).launch.bind(h.dispatcher)
    expect(await launch(slug, new Set())).toBe('already-active')
    expect(h.launches).toEqual([])
  })
})

test('confirmed absent replacement records unknown additional inventory before cleanup', async () => {
  let reaped = false
  const provider: WorkspaceProvider = {
    name: 'absent-checkpoint-fixture',
    preservation: async () => {
      throw new Error('absent source must never be inspected')
    },
    recovery: {
      fence: async () => ({ outcome: 'absent' }),
      reap: async () => {
        const events = await h.store.getEvents(slug)
        const loss = events.find((event) => event.type === 'workspace.commits-lost')!
        expect(loss.payload).toMatchObject({
          inventory: 'additional-shas-unavailable',
          ref: 'source',
          phase: 'implement',
        })
        reaped = true
        return { outcome: 'absent', snapshots: { outcome: 'confirmed', deleted: 0 } }
      },
    },
    provision: async (input) => ({
      provider: 'absent-checkpoint-fixture',
      ref: 'replacement',
      path: '/replacement',
      branch: input.branch,
      base: { source: 'existing', sha: BASE_SHA },
    }),
    release: async () => {},
  }
  const h = harness({ workspaceProvider: provider })
  const slug = await seedBuild(h, { workspaceProvider: provider.name, workspaceRef: 'source' })
  await h.dispatcher.tick({ acceptNewWork: false })
  await h.dispatcher.drainProvisioning()
  expect(reaped).toBe(true)
  const types = (await h.store.getEvents(slug)).map((event) => event.type)
  expect(types.indexOf('workspace.fenced')).toBeLessThan(types.indexOf('workspace.commits-lost'))
  expect(types.indexOf('workspace.commits-lost')).toBeLessThan(types.indexOf('workspace.released'))
})

test('workspace preservation refuses a live execution lease before any provider operation', async () => {
  const { preserveWorkspaceBeforeRelease } = await import('./workspace-preservation')
  let calls = 0
  const provider: WorkspaceProvider = {
    name: 'live-checkpoint-fixture',
    preservation: async () => {
      calls++
      return { outcome: 'preserved', heads: [] }
    },
    recovery: {
      fence: async () => {
        calls++
        return { outcome: 'confirmed' }
      },
      reap: async () => {
        throw new Error('unexpected reap')
      },
    },
    provision: async () => {
      throw new Error('unexpected provision')
    },
    release: async () => {
      throw new Error('unexpected release')
    },
  }
  const h = harness({ workspaceProvider: provider })
  const slug = await seedBuild(h, { workspaceProvider: provider.name, workspaceRef: 'source' })
  await h.store.append(slug, {
    actor: DISPATCHER,
    type: 'execution.started',
    payload: { provider: provider.name, workspaceRef: 'source', instance: 'live' },
  })
  await h.store.claimLease(slug, 'live', 60_000)
  await expect(
    preserveWorkspaceBeforeRelease({
      store: h.store,
      slug,
      owner: provider,
      forge: h.forge,
      exec: async () => {
        throw new Error('unexpected Git')
      },
      reason: 'replacement',
      now: h.clock(),
    }),
  ).rejects.toThrow('lease is live')
  expect(calls).toBe(0)
  expect((await h.store.getEvents(slug)).some((event) => event.type === 'workspace.fenced')).toBe(
    false,
  )
})

describe('workspace preservation of a never-executed environment', () => {
  function recordingProvider(preserve: NonNullable<WorkspaceProvider['preservation']>) {
    const inputs: Parameters<typeof preserve>[0][] = []
    const provider: WorkspaceProvider = {
      name: 'never-executed-fixture',
      preservation: async (input) => {
        inputs.push(input)
        return preserve(input)
      },
      recovery: {
        fence: async () => ({ outcome: 'confirmed' }),
        reap: async () => {
          throw new Error('unexpected reap')
        },
      },
      provision: async () => {
        throw new Error('unexpected provision')
      },
      release: async () => {
        throw new Error('unexpected release')
      },
    }
    return { provider, inputs }
  }
  const sha = '9'.repeat(40)

  test('carries earlier preserved heads forward when the checkout has none', async () => {
    const { preserveWorkspaceBeforeRelease } = await import('./workspace-preservation')
    const { provider, inputs } = recordingProvider(async () => ({
      outcome: 'preserved',
      heads: [],
    }))
    const h = harness({ workspaceProvider: provider })
    const slug = await seedBuild(h, { workspaceProvider: provider.name, workspaceRef: 'source' })
    const head = {
      role: 'branch' as const,
      sha,
      remoteRef: `refs/autobuild/archive/${slug}/${sha}`,
      commits: [sha],
    }
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'workspace.commits-preserved',
      payload: {
        workspace: 1,
        execution: 0,
        ref: 'earlier',
        branch: `ab/${slug}`,
        phase: 'implement',
        round: 1,
        heads: [head],
      },
    })
    await preserveWorkspaceBeforeRelease({
      store: h.store,
      slug,
      owner: provider,
      forge: h.forge,
      exec: async () => {
        throw new Error('unexpected Git')
      },
      reason: 'replacement',
      now: h.clock(),
    })
    expect(inputs.map((input) => input.neverExecuted)).toEqual([true])
    const receipts = (await h.store.getEvents(slug)).filter(
      (event) => event.type === 'workspace.commits-preserved',
    )
    expect(receipts.at(-1)?.payload).toMatchObject({ ref: 'source', heads: [head] })
  })

  test('an executed environment stays strict and records no receipt on failure', async () => {
    const { preserveWorkspaceBeforeRelease } = await import('./workspace-preservation')
    const { provider, inputs } = recordingProvider(async () => {
      throw new Error(
        'workspace preservation git cat-file -e b5c4^{commit} failed: fatal: Not a valid object name',
      )
    })
    const h = harness({ workspaceProvider: provider })
    const slug = await seedBuild(h, { workspaceProvider: provider.name, workspaceRef: 'source' })
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'execution.started',
      payload: { provider: provider.name, workspaceRef: 'source', instance: 'ended' },
    })
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'execution.started',
      payload: { provider: provider.name, workspaceRef: 'other', instance: 'later' },
    })
    await expect(
      preserveWorkspaceBeforeRelease({
        store: h.store,
        slug,
        owner: provider,
        forge: h.forge,
        exec: async () => {
          throw new Error('unexpected Git')
        },
        reason: 'replacement',
        now: h.clock(),
      }),
    ).rejects.toThrow('cat-file')
    expect(inputs.map((input) => input.neverExecuted)).toEqual([false])
    expect(
      (await h.store.getEvents(slug)).some(
        (event) =>
          event.type === 'workspace.commits-preserved' || event.type === 'workspace.commits-lost',
      ),
    ).toBe(false)
  })
})

describe('node issue links (SPEC "Forge issue links")', () => {
  type Link = { issue: number; intent: 'closes' | 'refs' }
  async function seedNode(h: Harness, slug: string, target?: string, issueLinks?: Link[]) {
    await h.store.createBuild({ slug, repo: REPO, branch: `ab-node/${slug}` })
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'build.created',
      payload: {
        ticket: { source: 'fake', id: slug.toUpperCase() },
        repo: REPO,
        baseBranch: target === undefined ? 'main' : `ab-node/${target}`,
        kind: 'node',
        ...(target !== undefined
          ? { target: { build: target, ticket: { source: 'fake', id: target.toUpperCase() } } }
          : {}),
        ...(issueLinks !== undefined ? { issueLinks } : {}),
      },
    })
  }
  /** A leaf aimed at `node` whose PR the forge reports merged. */
  async function seedMergedChild(
    h: Harness,
    slug: string,
    node: string,
    number: number,
    issueLinks: Link[],
    downgrade?: number,
  ) {
    await h.store.createBuild({ slug, repo: REPO, branch: `ab/${slug}` })
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'build.created',
      payload: {
        ticket: { source: 'fake', id: slug.toUpperCase() },
        repo: REPO,
        baseBranch: `ab-node/${node}`,
        target: { build: node, ticket: { source: 'fake', id: node.toUpperCase() } },
        issueLinks,
      },
    })
    if (downgrade !== undefined)
      await h.store.append(slug, {
        actor: agentActor('implement', 's_1'),
        type: 'issue-link.downgraded',
        payload: { issue: downgrade, reason: 'only half' },
      })
    await h.store.append(slug, {
      actor: KERNEL,
      type: 'finalize.completed',
      payload: {
        pr: { number, url: `https://fake.forge/pr/${number}`, headSha: `head-${number}` },
      },
    })
    h.forge.setPrState(number, { state: 'merged', sha: `squash-${number}` })
  }
  const recorded = async (h: Harness, node: string) =>
    (await h.store.getEvents(node)).filter((event) => event.type === 'node.issue-links-recorded')

  test('a merged child records its effective links, with downgrades, once on its node', async () => {
    const h = harness()
    await seedNode(h, 'node-a')
    await seedMergedChild(
      h,
      'child-a',
      'node-a',
      11,
      [
        { issue: 820, intent: 'closes' },
        { issue: 824, intent: 'closes' },
      ],
      824,
    )
    await h.dispatcher.tick({ acceptNewWork: false })
    expect(reduceBuild(await h.store.getEvents('child-a')).status).toBe('done')
    expect((await recorded(h, 'node-a')).map((event) => event.payload)).toEqual([
      {
        build: 'child-a',
        issueLinks: [
          { issue: 820, intent: 'closes' },
          { issue: 824, intent: 'refs', downgraded: true },
        ],
      },
    ])
  })

  test('identical contributions each get a fact, and a crash retry never duplicates', async () => {
    const h = harness()
    await seedNode(h, 'node-a')
    const same: Link[] = [{ issue: 820, intent: 'closes' }]
    await seedMergedChild(h, 'child-a', 'node-a', 11, same)
    await seedMergedChild(h, 'child-b', 'node-a', 12, same)
    const append = h.store.append.bind(h.store)
    let crashed = false
    h.store.append = (async (slug: string, write: EventWrite) => {
      if (!crashed && slug === 'child-b' && write.type === 'build.completed') {
        crashed = true
        throw new Error('crash before completion')
      }
      return append(slug, write)
    }) as typeof h.store.append
    await h.dispatcher.tick({ acceptNewWork: false })
    expect(crashed).toBe(true)
    expect(reduceBuild(await h.store.getEvents('child-b')).status).not.toBe('done')
    h.clock.advance(120_000)
    await h.dispatcher.tick({ acceptNewWork: false })
    expect(reduceBuild(await h.store.getEvents('child-b')).status).toBe('done')
    expect((await recorded(h, 'node-a')).map((event) => event.payload)).toEqual([
      { build: 'child-a', issueLinks: same },
      { build: 'child-b', issueLinks: same },
    ])
    expect(reduceBuild(await h.store.getEvents('node-a')).nodeIssueLinks).toEqual({
      builds: ['child-a', 'child-b'],
      links: same,
    })
  })

  /** A root node whose PR is already open on the forge. */
  async function seedOpenNodePr(h: Harness, slug: string, issueLinks?: Link[]) {
    await seedNode(h, slug, undefined, issueLinks)
    const pr = await h.forge.openPr({
      workspacePath: '/repo',
      head: `ab-node/${slug}`,
      base: 'main',
      title: `Integration: ${slug}`,
      body: `Integration build ${slug}.`,
    })
    h.forge.setPrState(pr.number, { state: 'open', mergeable: null })
    await h.store.append(slug, { actor: DISPATCHER, type: 'pr.opened', payload: { pr } })
    return pr.number
  }
  const linkForge = () => {
    const forge = new FakeForge({ closesIssues: true })
    forge.seedBranch('main', BASE_SHA)
    return forge
  }

  test('a child landing after the node PR opened rewrites its keyword lines once', async () => {
    const h = harness({ forge: linkForge() })
    const number = await seedOpenNodePr(h, 'node-a')
    await seedMergedChild(h, 'child-a', 'node-a', 11, [{ issue: 820, intent: 'closes' }])
    await seedMergedChild(
      h,
      'child-b',
      'node-a',
      12,
      [
        { issue: 824, intent: 'closes' },
        { issue: 830, intent: 'closes' },
      ],
      824,
    )
    await h.dispatcher.tick({ acceptNewWork: false })
    h.clock.advance(120_000)
    await h.dispatcher.tick({ acceptNewWork: false })
    const union: Link[] = [
      { issue: 820, intent: 'closes' },
      { issue: 824, intent: 'refs' },
      { issue: 830, intent: 'closes' },
    ]
    expect(h.forge.issueLinkUpdates.at(-1)).toEqual({ number, issueLinks: union })
    expect(h.forge.opened[number - 1]!.body).toBe(
      'Integration build node-a.\n\nCloses #820\nRefs #824\nCloses #830',
    )
    expect(reduceBuild(await h.store.getEvents('node-a')).nodeIssueLinks?.published).toMatchObject({
      pr: number,
      issueLinks: union,
    })
    const calls = h.forge.issueLinkUpdates.length
    for (const elapsed of [10_000, 600_000, 120_000]) {
      h.clock.advance(elapsed)
      await h.dispatcher.tick({ acceptNewWork: false })
    }
    expect(h.forge.issueLinkUpdates).toHaveLength(calls)
  })

  test("an in-flight root PR published with only the union gains the node's own links once", async () => {
    const h = harness({ forge: linkForge() })
    const number = await seedOpenNodePr(h, 'node-a', [{ issue: 830, intent: 'closes' }])
    await seedMergedChild(h, 'child-a', 'node-a', 11, [{ issue: 820, intent: 'closes' }])
    // The union alone was confirmed before the change.
    await h.store.append('node-a', {
      actor: KERNEL,
      type: 'node.issue-links-recorded',
      payload: { build: 'child-a', issueLinks: [{ issue: 820, intent: 'closes' }] },
    })
    await h.store.append('node-a', {
      actor: DISPATCHER,
      type: 'node.issue-links-published',
      payload: { pr: number, issueLinks: [{ issue: 820, intent: 'closes' }] },
    })
    await h.dispatcher.tick({ acceptNewWork: false })
    const set: Link[] = [
      { issue: 820, intent: 'closes' },
      { issue: 830, intent: 'closes' },
    ]
    expect(h.forge.issueLinkUpdates).toEqual([{ number, issueLinks: set }])
    expect(h.forge.opened[number - 1]!.body).toBe(
      'Integration build node-a.\n\nCloses #820\nCloses #830',
    )
    for (const elapsed of [10_000, 600_000, 120_000]) {
      h.clock.advance(elapsed)
      await h.dispatcher.tick({ acceptNewWork: false })
    }
    expect(h.forge.issueLinkUpdates).toHaveLength(1)
  })

  test('a forge without the capability records the union and emits nothing', async () => {
    const h = harness()
    const number = await seedOpenNodePr(h, 'node-a', [{ issue: 830, intent: 'closes' }])
    await seedMergedChild(h, 'child-a', 'node-a', 11, [{ issue: 820, intent: 'closes' }])
    const report = await h.dispatcher.tick({ acceptNewWork: false })
    h.clock.advance(120_000)
    await h.dispatcher.tick({ acceptNewWork: false })
    expect(report.janitorFailed).toBe(0)
    expect(h.forge.updatePrIssueLinks).toBeUndefined()
    expect(h.forge.opened[number - 1]!.body).toBe('Integration build node-a.')
    const state = reduceBuild(await h.store.getEvents('node-a'))
    expect(state.nodeIssueLinks).toEqual({
      builds: ['child-a'],
      links: [{ issue: 820, intent: 'closes' }],
    })
  })

  test('a nested node passes its own links and union up, and its PR gets refs-only lines', async () => {
    const h = harness({ forge: linkForge() })
    const root = await seedOpenNodePr(h, 'node-a')
    await seedNode(h, 'node-b', 'node-a', [{ issue: 840, intent: 'closes' }])
    const nested = await h.forge.openPr({
      workspacePath: '/repo',
      head: 'ab-node/node-b',
      base: 'ab-node/node-a',
      title: 'Integration: node-b fixes #820',
      body: 'Integration build node-b.',
    })
    h.forge.setPrState(nested.number, { state: 'open', mergeable: null })
    await h.store.append('node-b', {
      actor: DISPATCHER,
      type: 'pr.opened',
      payload: { pr: nested },
    })
    await seedMergedChild(
      h,
      'child-b',
      'node-b',
      21,
      [
        { issue: 820, intent: 'closes' },
        { issue: 824, intent: 'closes' },
      ],
      824,
    )
    await h.dispatcher.tick({ acceptNewWork: false })
    h.clock.advance(120_000)
    await h.dispatcher.tick({ acceptNewWork: false })
    expect(reduceBuild(await h.store.getEvents('node-b')).nodeIssueLinks?.links).toEqual([
      { issue: 820, intent: 'closes' },
      { issue: 824, intent: 'refs', downgraded: true },
    ])
    const refsOnly: Link[] = [
      { issue: 820, intent: 'refs' },
      { issue: 824, intent: 'refs' },
      { issue: 840, intent: 'refs' },
    ]
    const nestedUpdates = () =>
      h.forge.issueLinkUpdates.filter((update) => update.number === nested.number)
    expect(nestedUpdates().at(-1)).toEqual({ number: nested.number, issueLinks: refsOnly })
    expect(h.forge.opened[nested.number - 1]).toMatchObject({
      title: 'Integration: node-b refs #820',
      body: 'Integration build node-b.\n\nRefs #820\nRefs #824\nRefs #840',
    })
    const synced = nestedUpdates().length
    for (const elapsed of [10_000, 600_000, 120_000]) {
      h.clock.advance(elapsed)
      await h.dispatcher.tick({ acceptNewWork: false })
    }
    expect(nestedUpdates()).toHaveLength(synced)
    h.forge.setPrState(nested.number, { state: 'merged', sha: 'squash-nested' })
    for (const elapsed of [120_000, 120_000]) {
      h.clock.advance(elapsed)
      await h.dispatcher.tick({ acceptNewWork: false })
    }
    expect((await recorded(h, 'node-a')).map((event) => event.payload)).toEqual([
      {
        build: 'node-b',
        issueLinks: [
          { issue: 820, intent: 'closes' },
          { issue: 824, intent: 'refs', downgraded: true },
          { issue: 840, intent: 'closes' },
        ],
      },
    ])
    expect(nestedUpdates()).toHaveLength(synced)
    expect(h.forge.issueLinkUpdates.at(-1)).toEqual({
      number: root,
      issueLinks: [
        { issue: 820, intent: 'closes' },
        { issue: 824, intent: 'refs' },
        { issue: 840, intent: 'closes' },
      ],
    })
  })
})

test('a kernel Git outage has bounded reads on fresh dispatchers at 100 and 100000 events', async () => {
  let spawns = 0
  const exec: Exec = async (args) => {
    if (args[0] === 'git') {
      spawns++
      throw new Error('Executable not found in $PATH: "git"')
    }
    return { stdout: '', stderr: '', exitCode: 0 }
  }
  const forge = new FakeForge()
  forge.seedBranch('main', BASE_SHA)
  // A forge that can snapshot needs a kernel repository for its node work.
  const dispatchForge = new Proxy(forge, {
    get(target, key) {
      if (key === 'snapshotBase') return async () => BASE_SHA
      const value = Reflect.get(target, key, target)
      return typeof value === 'function' ? value.bind(target) : value
    },
  })
  const origin = { dispatchForge, exec, repoOrigin: 'https://github.com/acme/repo' }
  const h = harness({ tickets: [readyTicket('N', { kind: 'node' })], forge, ...origin })
  forge.remoteBranches.set('main', BASE_SHA)
  await h.dispatcher.tick()
  const node = (await h.store.listBuilds())[0]!
  const { kernelGitOutageReadBudget } = await import('../testing/reduced-read-budget')
  await kernelGitOutageReadBudget({
    store: h.store as MemoryBuildStore,
    repo: REPO,
    slug: node.slug,
    advance: (ms) => h.clock.advance(ms),
    spawns: () => spawns,
    tick: () =>
      harness({
        store: h.store,
        clock: h.clock,
        wrapTickets: () => h.tickets,
        forge,
        ...origin,
      }).dispatcher.tick({ acceptNewWork: false }),
  })
  expect(
    (await h.store.getEvents(node.slug)).filter((event) => event.type.startsWith('build.janitor')),
  ).toEqual([])
}, 60_000)

test('head path facts cost the landing poll no git, artifact or event-row reads', async () => {
  const { headPathsLandingReadBudget } = await import('../testing/reduced-read-budget')
  const { headPathsWrite } = await import('../kernel/head-paths')
  const head = 'f'.repeat(40)
  // Path rules: a recorded head beyond the preview reads its complete paths
  // once while warming up and is decided under the protected rule, whose
  // consent a reconcile then revokes; an unrecorded head defers once.
  const pathRules = `
[[merge]]
paths = ["autobuild.toml"]
mode = "consent"

[[merge]]
within = ["docs/**"]
mode = "auto"

[[merge]]
mode = "consent"
`
  for (const toml of [undefined, pathRules]) {
    const vectors: Record<string, number>[] = []
    // A third variant keeps a recorded head red on the forge: the CI
    // observation adds no store request while the failure is unchanged.
    // Two more start from an ended execution; one left a finished verify
    // session open. Settled once in warm-up, it then adds no cost.
    const variants: { recorded: boolean; failing: boolean; ended?: 'quiet' | 'session' }[] = [
      { recorded: true, failing: false },
      { recorded: false, failing: false },
      ...(toml === undefined
        ? [
            { recorded: true, failing: true },
            { recorded: true, failing: false, ended: 'quiet' as const },
            { recorded: true, failing: false, ended: 'session' as const },
          ]
        : []),
    ]
    for (const { recorded, failing, ended } of variants) {
      const git: string[][] = []
      const exec: Exec = async (cmd) => {
        if (cmd[0] === 'git') git.push(cmd)
        return { stdout: `${BASE_SHA}\trefs/heads/main\n`, stderr: '', exitCode: 0 }
      }
      const h = harness({ exec, ...(toml === undefined ? {} : { toml }) })
      const slug = 'paths-budget'
      await h.tickets.create(
        { title: slug, body: CONFORMING_BODY, labels: [] },
        { requestedId: `T-${slug}` },
      )
      await seedBuild(h, { slug, ticketId: `T-${slug}` })
      await seedLoopsApproved(h, slug)
      if (recorded) {
        const { artifacts, makeEvent } = headPathsWrite(
          {
            version: 1,
            head,
            destination: 'e'.repeat(40),
            mergeBase: 'e'.repeat(40),
            paths: [
              'autobuild.toml',
              ...Array.from({ length: 149 }, (_, i) => `src/f${String(i).padStart(3, '0')}.ts`),
            ],
          },
          'finalize',
          KERNEL,
        )
        await h.store.appendWithArtifacts(slug, artifacts, makeEvent)
      }
      await h.store.append(slug, {
        actor: KERNEL,
        type: 'finalize.completed',
        payload: { pr: { ...PR, headSha: head } },
      })
      h.forge.setPrState(1, { state: 'open', mergeable: null })
      vectors.push(
        await headPathsLandingReadBudget({
          store: h.store as MemoryBuildStore,
          repo: REPO,
          slug,
          recorded,
          ...(toml === undefined
            ? {}
            : recorded
              ? { warm: 'landing.decided' as const, revokedConsent: true as const }
              : { warm: 'landing.deferred' as const }),
          advance: (ms) => h.clock.advance(ms),
          git: () => git,
          ...(failing
            ? { failingChecks: { set: (checks) => h.forge.setHeadChecks(head, checks) } }
            : {}),
          ...(ended ? { endedExecution: ended } : {}),
          tick: () =>
            harness({
              store: h.store,
              clock: h.clock,
              wrapTickets: () => h.tickets,
              forge: h.forge,
              exec,
              ...(toml === undefined ? {} : { toml }),
            }).dispatcher.tick({ acceptNewWork: false }),
        }),
      )
    }
    // A recorded fact, a pre-change log and an unchanged red head cost the
    // poll exactly the same.
    expect(vectors[0]).toEqual(vectors[1])
    if (vectors[2]) expect(vectors[2]).toEqual(vectors[0]!)
    if (vectors[4]) expect(vectors[4]).toEqual(vectors[3]!)
  }
}, 240_000)

test('a failing janitor costs fresh dispatchers the pinned requests at 100 and 100000 events', async () => {
  const h = harness()
  const slug = await seedAwaitingPr(h)
  const poll = h.forge.getPrState.bind(h.forge)
  h.forge.setPrState(1, { state: 'open', mergeable: null })
  let failing = false
  h.forge.getPrState = async (...args) => {
    if (failing) throw new Error('provider unavailable')
    return poll(...args)
  }
  const { janitorEscalationRequestBudget } = await import('../testing/reduced-read-budget')
  const result = await janitorEscalationRequestBudget({
    store: h.store as MemoryBuildStore,
    repo: REPO,
    slug,
    now: () => h.clock(),
    advance: (ms) => h.clock.advance(ms),
    failing: (value) => {
      failing = value
    },
    limitSeconds: 3600,
    attentionSeconds: 600,
    tick: () =>
      harness({
        store: h.store,
        clock: h.clock,
        wrapTickets: () => h.tickets,
        forge: h.forge,
      }).dispatcher.tick({ acceptNewWork: false }),
  })
  // Pinned from the implementation before janitor escalation existed, which
  // never escalated: each class is the failing tick at the same point in the
  // scenario. The threshold tick adds exactly the one escalation append.
  // After a write the view re-reads that build's record (`getBuild`), never
  // the whole roster again (#1435). Each fresh dispatcher's pass deposits its
  // janitor visit samples once, a write and never a read (#1481). Each pass
  // reads the wake head and the due index once; a build that came due has
  // its record and digest re-read once, after the head (#1493). Settlement,
  // ticket waits and the lease sweep read their duty queries. Named
  // discovery refreshes this changed build's record and saved digest after
  // the janitor writes; it never lists unrelated open builds.
  // Node admission also reads its open-node duty query (#1511).
  const failingTick = {
    append: 1,
    getBuild: 2,
    getLatestArtifactMeta: 1,
    getReducerValue: 15,
    getRepo: 4,
    getRepoBuildDigests: 1,
    getRepoWakeHead: 1,
    listBuilds: 1,
    listWorkBuilds: 5,
    putRepoArtifact: 1,
  }
  const firstTick = { ...failingTick, getBuild: 1 }
  expect(result.vectors).toEqual({
    // The first failure is visited by the forge safety poll, not as due.
    start: { ...firstTick, getReducerValue: 14 },
    preAttention: failingTick,
    attention: { ...failingTick, append: 2 },
    preLimit: failingTick,
    // An hour in, the default backstop also comes due: the pass records its
    // new time in one dispatcher-state write.
    threshold: {
      ...failingTick,
      append: 2,
      appendRepo: 1,
      getReducerValue: 16,
      listWorkBuilds: 6,
      getRepo: 5,
    },
    escalated: failingTick,
    // The recovering poll reaches the open-PR epilogue, whose forge CI read
    // pays the forge guard's constant cooldown check before and after the
    // call (two served repository reads, no event rows), like getPrState.
    recovery: {
      ...failingTick,
      getArtifact: 2,
      getReducerValue: 24,
      getRepo: 7,
    },
  })
  expect(result.escalations).toEqual([1, 1])
}, 240_000)

describe('native identity (AUT-812/AUT-821)', () => {
  const trailers = (body: string) =>
    body.split('\n').filter((line) => line.startsWith('Autobuild-Build:'))
  const enabledReceipts = (events: readonly AbEvent[]) =>
    events.filter((e) => e.type === 'landing.native-applied' && e.payload.enabled)

  /** A green, decided leaf without consent yet, so a human arm survives to
   * the authorized enable that adopts it. */
  async function decided() {
    const h = harness()
    const slug = await seedAwaitingPr(h)
    h.forge.setPrState(1, { state: 'open', mergeable: true })
    h.forge.setGatePresence(1, 'present')
    await h.dispatcher.tick({ acceptNewWork: false })
    expect((await h.store.getEvents(slug)).some((e) => e.type === 'landing.decided')).toBe(true)
    const options = { buildSlug: slug, baseBranch: 'main' }
    const consent = () =>
      h.store.append(slug, {
        actor: humanActor('operator'),
        type: 'build.auto-merge-requested',
        payload: {},
      })
    const poll = () => h.dispatcher.tick({ acceptNewWork: false })
    const events = () => h.store.getEvents(slug)
    return { ...h, slug, options, consent, poll, events }
  }

  /** A consented leaf armed and acknowledged through a normal poll. */
  async function acknowledged() {
    const h = await decided()
    await h.consent()
    await h.poll()
    expect(h.forge.armedAutoMerge(1)).toEqual(h.forge.expectedIdentity(1, h.options))
    expect(h.forge.armedAutoMerge(1)?.headline).toBe('Fake PR #1 (#1)')
    expect(enabledReceipts(await h.events())).toHaveLength(1)
    return h
  }

  test.each([
    ['merge-commit method', { method: 'MERGE' as const }],
    ['missing trailer', { body: '' }],
    ['wrong trailer', { body: 'Autobuild-Build: other-slug' }],
  ])('adoption replaces a %s request before acknowledging it', async (_name, override) => {
    const h = await decided()
    h.forge.armAutoMerge(1, { ...h.forge.expectedIdentity(1, h.options), ...override })
    expect(h.forge.armedAutoMerge(1)).toBeDefined()
    const before = (await h.events()).length
    await h.consent()
    await h.poll()
    // Replaced through the identity readback, not a cancel-and-re-enable.
    expect(h.forge.identityReads).toEqual([1])
    expect(h.forge.autoMergeCalls.some((call) => !call.enabled)).toBe(false)
    expect(h.forge.armedAutoMerge(1)).toEqual(h.forge.expectedIdentity(1, h.options))
    expect(trailers(h.forge.armedAutoMerge(1)!.body)).toEqual([`Autobuild-Build: ${h.slug}`])
    const written = (await h.events()).slice(before)
    const started = written.findIndex((e) => e.type === 'landing.native-enable-started')
    const receipts = enabledReceipts(written)
    expect(started).toBeGreaterThanOrEqual(0)
    expect(receipts).toHaveLength(1)
    expect(written.indexOf(receipts[0]!)).toBeGreaterThan(started)
    expect(receipts[0]!.payload).toMatchObject({ enableSeq: written[started]!.seq })
  })

  test('adoption acknowledges a matching request once without a mutation', async () => {
    const h = await decided()
    h.forge.armAutoMerge(1, h.forge.expectedIdentity(1, h.options))
    const calls = h.forge.autoMergeCalls.length
    const before = (await h.events()).length
    await h.consent()
    await h.poll()
    const written = (await h.events()).slice(before)
    expect(enabledReceipts(written)).toHaveLength(1)
    expect(written.some((e) => e.type === 'landing.native-enable-started')).toBe(false)
    expect(h.forge.autoMergeCalls.slice(calls)).toEqual([
      expect.objectContaining({ enabled: true, changed: false }),
    ])
    expect(h.forge.identityReads).toEqual([1])
  })

  test('revocation before the poll cancels an incompatible request without acknowledging it', async () => {
    const h = await decided()
    h.forge.armAutoMerge(1, { method: 'MERGE', headline: 'Merge', body: '' })
    await h.consent()
    await h.store.append(h.slug, {
      actor: humanActor('operator'),
      type: 'build.auto-merge-cancelled',
      payload: {},
    })
    await h.poll()
    expect(enabledReceipts(await h.events())).toHaveLength(0)
    expect(h.forge.isAutoMergeEnabled(1)).toBe(false)
    expect(h.forge.identityReads).toEqual([])
  })

  test('revocation during the repair defers without acknowledging the stale request', async () => {
    const h = await decided()
    const stale = { method: 'MERGE' as const, headline: 'Merge', body: '' }
    h.forge.armAutoMerge(1, stale)
    await h.consent()
    const realSet = h.forge.setAutoMerge.bind(h.forge)
    h.forge.setAutoMerge = async (path, number, enabled, options) =>
      realSet(
        path,
        number,
        enabled,
        options && {
          ...options,
          canApply: async () => {
            await h.store.append(h.slug, {
              actor: humanActor('operator'),
              type: 'build.auto-merge-cancelled',
              payload: {},
            })
            return (await options.canApply?.()) ?? true
          },
        },
      )
    await h.poll()
    expect(enabledReceipts(await h.events())).toHaveLength(0)
    expect(h.forge.autoMergeCalls.some((call) => call.enabled && call.changed)).toBe(false)
  })

  test('a gate failure before the repair records one deferral and no acknowledgement', async () => {
    const h = await decided()
    h.forge.armAutoMerge(1, { method: 'MERGE', headline: 'Merge', body: '' })
    h.forge.setGateProbeError(1, 'ruleset probe forbidden')
    const command = await h.consent()
    await h.poll()
    await h.poll()
    const events = await h.events()
    expect(enabledReceipts(events)).toHaveLength(0)
    expect(
      events.filter(
        (e) =>
          e.type === 'observation.recorded' &&
          e.payload.refs?.includes(`auto-merge-gate:pr:1:command:${command.seq}`),
      ),
    ).toHaveLength(1)
    expect(h.forge.armedAutoMerge(1)?.method).toBe('MERGE')
  })

  test('title and body edits after acknowledgement re-arm with fresh defaults', async () => {
    const h = await acknowledged()
    const trailer = `Autobuild-Build: ${h.slug}`
    const repair = async () => {
      const before = (await h.events()).length
      await h.poll()
      const written = (await h.events()).slice(before)
      expect(written.map((e) => e.type)).toEqual([
        'landing.native-enable-started',
        'landing.native-applied',
      ])
      expect(written[1]!.payload).toMatchObject({ enabled: true, enableSeq: written[0]!.seq })
      return h.forge.armedAutoMerge(1)!
    }

    const original = h.forge.armedAutoMerge(1)!
    h.forge.editPr(1, { title: 'Edited' })
    const titled = await repair()
    expect(titled.headline).toBe('Edited (#1)')
    expect(titled.body).toBe(original.body)
    expect(trailers(titled.body)).toEqual([trailer])

    h.forge.editPr(1, { body: 'New description' })
    const bodied = await repair()
    expect(bodied.headline).toBe('Edited (#1)')
    expect(bodied.body.startsWith('New description')).toBe(true)
    expect(bodied.body.trimEnd().endsWith(trailer)).toBe(true)
    expect(trailers(bodied.body)).toEqual([trailer])
  })

  test.each(['held', 'revoked', 'escalated'] as const)(
    '%s polls cancel without the identity readback',
    async (kind) => {
      const h = await acknowledged()
      if (kind === 'held')
        await h.store.append(h.slug, {
          actor: humanActor('operator'),
          type: 'build.hold-requested',
          payload: {},
        })
      else if (kind === 'revoked')
        await h.store.append(h.slug, {
          actor: humanActor('operator'),
          type: 'build.auto-merge-cancelled',
          payload: {},
        })
      else
        await h.store.append(h.slug, {
          actor: KERNEL,
          type: 'escalation.raised',
          payload: { id: 'e_unready', phase: 'implement', source: 'stall', question: 'why?' },
        })
      const reads = h.forge.identityReads.length
      await h.poll()
      await h.poll()
      expect(h.forge.identityReads).toHaveLength(reads)
      expect(h.forge.isAutoMergeEnabled(1)).toBe(false)
      expect(
        (await h.events()).findLast((e) => e.type === 'landing.native-applied')?.payload,
      ).toMatchObject({ enabled: false })
    },
  )

  test('maintenance adds one identity read and no store reads at 100 and 10000 events', async () => {
    const h = await acknowledged()
    const { nativeMaintenanceReadBudget } = await import('../testing/reduced-read-budget')
    const calls = h.forge.autoMergeCalls.length
    await nativeMaintenanceReadBudget({
      store: h.store as MemoryBuildStore,
      slug: h.slug,
      forge: h.forge,
      tick: () =>
        harness({
          store: h.store,
          clock: h.clock,
          wrapTickets: () => h.tickets,
          forge: h.forge,
        }).dispatcher.tick({ acceptNewWork: false }),
    })
    expect(h.forge.autoMergeCalls.slice(calls).some((call) => call.changed)).toBe(false)
  }, 60_000)
})

describe('gated landing when GitHub GraphQL is unavailable (AUT-1217)', () => {
  const typesOf = (events: readonly AbEvent[]) => events.map((event) => event.type)
  const ofType = (events: readonly AbEvent[], type: AbEvent['type']) =>
    events.filter((event) => event.type === type)

  /** A green, consented root leaf on a gated base whose GraphQL is refused. */
  async function gated(mergeState: 'BLOCKED' | 'CLEAN' = 'BLOCKED') {
    const h = harness()
    const slug = await seedAwaitingPr(h)
    await h.store.append(slug, {
      actor: humanActor('operator'),
      type: 'build.auto-merge-requested',
      payload: {},
    })
    h.forge.setPrState(1, { state: 'open', mergeable: true })
    h.forge.setPrHeadSha(1, PR.headSha)
    h.forge.setGatePresence(1, 'present')
    h.forge.setMergeStateStatus(1, mergeState)
    h.forge.setGraphqlUnavailable()
    const poll = () => h.dispatcher.tick({ acceptNewWork: false })
    const events = () => h.store.getEvents(slug)
    const hold = () =>
      h.store.append(slug, {
        actor: humanActor('operator'),
        type: 'build.hold-requested',
        payload: {},
      })
    return { ...h, slug, poll, events, hold }
  }

  test('polls quietly while blocked and squashes on the first clear tick', async () => {
    const h = await gated()
    await h.poll()
    const first = await h.events()
    expect(ofType(first, 'landing.polling-selected')).toHaveLength(1)
    expect(ofType(first, 'landing.native-enable-started')).toEqual([])
    expect(ofType(first, 'observation.recorded')).toEqual([])
    expect(h.forge.graphqlRequests).toBe(1)
    for (let i = 0; i < 3; i++) await h.poll()
    expect(await h.events()).toEqual(first)
    expect(h.forge.squashMergeCalls).toEqual([])
    expect(h.forge.pollingFastPath).toBe(3)
    expect(h.forge.graphqlRequests).toBe(1)

    h.forge.setMergeStateStatus(1, 'CLEAN')
    await h.poll()
    expect(h.forge.squashMergeCalls).toEqual([
      {
        workspacePath: `/ws/ab/${h.slug}`,
        number: 1,
        expectedHeadSha: PR.headSha,
        buildSlug: h.slug,
      },
    ])
    expect(await h.poll()).toMatchObject({ merged: 1 })
    const done = await h.events()
    expect(typesOf(done)).toContain('pr.merged')
    expect(typesOf(done)).toContain('build.completed')
    expect(ofType(done, 'landing.human-merge-required')).toEqual([])
  })

  test('consent revoked before the clear tick, or inside the guarded squash, merges nothing', async () => {
    const before = await gated()
    await before.poll()
    await before.hold()
    before.forge.setMergeStateStatus(1, 'CLEAN')
    await before.poll()
    await before.poll()
    expect(before.forge.squashMergeCalls).toEqual([])

    const inside = await gated()
    await inside.poll()
    inside.forge.setMergeStateStatus(1, 'CLEAN')
    const squash = inside.forge.squashMerge.bind(inside.forge)
    inside.forge.squashMerge = async (...args) => {
      // Consent is withdrawn after the dispatcher's own check.
      await inside.hold()
      return squash(...args)
    }
    await inside.poll()
    expect(inside.forge.squashMergeCalls).toEqual([])
    expect(ofType(await inside.events(), 'landing.human-merge-required')).toEqual([])
  })

  test('a head that moved after verification is never merged', async () => {
    const h = await gated()
    await h.poll()
    h.forge.setPrHeadSha(1, 'moved-head')
    h.forge.setMergeStateStatus(1, 'CLEAN')
    await h.poll()
    await h.poll()
    expect(h.forge.squashMergeCalls).toEqual([])
  })

  test('a blocked PR on a base with merge-queue activity settles on its first tick', async () => {
    const h = await gated()
    h.forge.setMergeQueue(1, 'activity')
    await h.poll()
    const settled = await h.events()
    expect(ofType(settled, 'landing.polling-selected')).toEqual([])
    expect(ofType(settled, 'landing.human-merge-required').map((e) => e.payload)).toMatchObject([
      { cause: 'merge-queue-activity' },
    ])
    const calls = h.forge.autoMergeCalls.length
    const graphql = h.forge.graphqlRequests
    for (let i = 0; i < 3; i++) await h.poll()
    expect(h.forge.autoMergeCalls).toHaveLength(calls)
    expect(h.forge.pollingFastPath).toBe(0)
    expect(h.forge.graphqlRequests).toBe(graphql)
    expect(await h.events()).toEqual(settled)
  })

  test.each([
    ['merge-queue-rule', 'main requires its merge queue'],
    ['merge-queue-activity', 'merge-queue merges'],
    ['merge-refused', 'Pull Request is not mergeable'],
  ] as const)('%s settles once, stops landing, and records a human merge', async (cause, text) => {
    const h = await gated('CLEAN')
    if (cause === 'merge-refused') h.forge.setMergeRefusal(1, 'Pull Request is not mergeable')
    else h.forge.setMergeQueue(1, cause === 'merge-queue-rule' ? 'rule' : 'activity')
    await h.poll()
    const settled = await h.events()
    const facts = ofType(settled, 'landing.human-merge-required')
    expect(facts.map((e) => e.payload)).toMatchObject([{ cause }])
    if (cause === 'merge-refused')
      expect(facts[0]!.payload).toMatchObject({ detail: 'Pull Request is not mergeable' })
    const reason = mergeDecision(settled, new Date(0))?.reason ?? ''
    expect(reason).toStartWith('Awaiting a human merge')
    if (cause !== 'merge-queue-rule') expect(reason).toContain(text)
    expect(h.forge.squashMergeCalls).toEqual([])

    const calls = h.forge.autoMergeCalls.length
    const fast = h.forge.pollingFastPath
    const graphql = h.forge.graphqlRequests
    const activity = h.forge.activityReads
    for (let i = 0; i < 3; i++) await h.poll()
    expect(h.forge.autoMergeCalls).toHaveLength(calls)
    expect(h.forge.pollingFastPath).toBe(fast)
    expect(h.forge.graphqlRequests).toBe(graphql)
    expect(h.forge.activityReads).toBe(activity)
    expect(h.forge.squashMergeCalls).toEqual([])
    expect(await h.events()).toEqual(settled)

    // A human merges on GitHub: recorded like any human forge merge.
    h.forge.setPrState(1, { state: 'merged', sha: 'human-squash' })
    expect(await h.poll()).toMatchObject({ merged: 1 })
    const done = await h.events()
    expect(typesOf(done)).toContain('pr.merged')
    expect(ofType(done, 'landing.forge-merged')).toEqual([])
    expect(
      ofType(done, 'observation.recorded').some((e) =>
        (e.payload as { refs?: string[] }).refs?.includes('landing-contrary-to-policy'),
      ),
    ).toBe(false)
  })

  test('a pre-merge "no longer clear" refusal does not settle, and the next clear tick merges', async () => {
    const h = await gated('CLEAN')
    const squash = h.forge.squashMerge.bind(h.forge)
    let raced = false
    h.forge.squashMerge = async (...args) => {
      if (!raced) {
        raced = true
        // GitHub stops reporting the PR clear between inspection and merge.
        h.forge.setMergeStateStatus(1, 'BLOCKED')
        try {
          return await squash(...args)
        } finally {
          h.forge.setMergeStateStatus(1, 'CLEAN')
        }
      }
      return squash(...args)
    }
    await h.poll()
    // An ordinary janitor failure with its usual backoff, not a settlement.
    const failed = await h.events()
    expect(ofType(failed, 'landing.human-merge-required')).toEqual([])
    expect(ofType(failed, 'build.janitor-attempt-failed').map((e) => e.payload)).toMatchObject([
      { message: expect.stringContaining('no longer reported clear') },
    ])
    expect(h.forge.squashMergeCalls).toEqual([])
    h.clock.advance(60_000)
    await h.poll()
    expect(h.forge.squashMergeCalls).toHaveLength(1)
    expect(ofType(await h.events(), 'landing.human-merge-required')).toEqual([])
  })

  test('quiet polling costs one PR read and no store growth at 100 and 10000 events', async () => {
    const h = await gated()
    await h.poll()
    const selected = ofType(await h.events(), 'landing.polling-selected')[0]!
    const { gatedPollingReadBudget } = await import('../testing/reduced-read-budget')
    await gatedPollingReadBudget({
      store: h.store as MemoryBuildStore,
      slug: h.slug,
      forge: h.forge,
      tick: () =>
        harness({
          store: h.store,
          clock: h.clock,
          wrapTickets: () => h.tickets,
          forge: h.forge,
        }).dispatcher.tick({ acceptNewWork: false }),
      settle: () =>
        h.store.append(h.slug, {
          actor: DISPATCHER,
          type: 'landing.human-merge-required',
          payload: {
            ...(selected.payload as EventPayload<'landing.polling-selected'>),
            cause: 'merge-queue-activity',
            detail: 'GitHub reports merge-queue merges on main',
          },
        }),
    })
  }, 60_000)
})

describe('capacity counts builds running work, not builds parked for a merge decision', () => {
  const VERIFY_TOML = [
    '[commands]',
    'run = "true"',
    '[verify]',
    'steps = ["unit"]',
    '[verify.unit]',
    'kind = "check"',
    'command = "run"',
  ].join('\n')
  /** A green build at `awaiting-pr` on its own PR, with every verify step passed. */
  async function ticketed(h: Harness, slug: string, remote = false): Promise<void> {
    await h.tickets.create(
      { title: slug, body: CONFORMING_BODY, labels: [] },
      { requestedId: `T-${slug}` },
    )
    await seedBuild(h, {
      slug,
      ticketId: `T-${slug}`,
      ...(remote ? { workspaceProvider: 'remote-test', workspaceRef: `sandbox-${slug}` } : {}),
    })
  }
  async function parkedBuild(
    h: Harness,
    slug: string,
    number: number,
    remote = false,
  ): Promise<string> {
    await ticketed(h, slug, remote)
    await seedLoopsApproved(h, slug)
    await h.store.append(slug, {
      actor: KERNEL,
      type: 'verify.started',
      payload: { step: 'unit', attempt: 1 },
    })
    await h.store.append(slug, {
      actor: KERNEL,
      type: 'verify.completed',
      payload: { step: 'unit', attempt: 1, pass: true },
    })
    const pr = { number, url: `https://fake.forge/pr/${number}`, headSha: 'head-1' }
    await h.store.append(slug, { actor: KERNEL, type: 'finalize.completed', payload: { pr } })
    h.forge.setPrState(number, { state: 'open', mergeable: true })
    return slug
  }
  /** An unfinished build whose runner holds a live lease. */
  async function busyBuild(h: Harness, slug: string): Promise<string> {
    await ticketed(h, slug)
    await h.store.claimLease(slug, `runner-${slug}`, 600_000)
    return slug
  }
  async function finish(h: Harness, slug: string): Promise<void> {
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'build.completed',
      payload: { outcome: 'merged' },
    })
    await h.store.releaseLease(slug, `runner-${slug}`)
  }
  const types = async (h: Harness, slug: string) =>
    (await h.store.getEvents(slug)).map((event) => event.type)
  const settlements = async (h: Harness, slug: string) =>
    (await types(h, slug)).filter((type) => type === 'pipeline.settled').length
  const failures = async (h: Harness, slug: string) =>
    (await types(h, slug)).filter((type) =>
      [
        'dispatch.failed',
        'escalation.raised',
        'build.janitor-attempt-failed',
        'runner.infrastructure-failed',
        'workspace.released',
      ].includes(type),
    )
  const claimOnLaunch = (slug: string, store: BuildStore) =>
    store.claimLease(slug, `runner-${slug}`, 600_000).then(() => undefined)
  const slotWait = async (h: Harness, slug: string) =>
    (
      await listOperatorBuilds({ store: h.store, repo: REPO, scope: 'active', now: h.clock() })
    ).find((summary) => summary.slug === slug)?.slotWait

  for (const variant of ['consent', 'held', 'consented'] as const)
    test(`a parked build (${variant}) holds no slot once settled and a ready ticket takes it`, async () => {
      const h = harness({ toml: VERIFY_TOML })
      const slug = await parkedBuild(h, 'parked', 2)
      if (variant === 'held')
        await h.store.append(slug, {
          actor: humanActor('operator'),
          type: 'build.hold-requested',
          payload: {},
        })
      if (variant === 'consented') {
        const state = (await readBuildFacts(h.store, slug)).value.state
        await h.store.append(slug, {
          actor: humanActor('operator'),
          type: 'build.land-requested',
          payload: { decisionSeq: state.landing?.decision?.seq ?? state.lastSeq },
        })
        // The forge has not applied the merge yet.
        h.forge.setPrState(2, { state: 'open', mergeable: null })
      }
      // Before the first sweep nothing records settlement, so the slot stays occupied.
      expect(epilogueLeaf((await readBuildFacts(h.store, slug)).value.state)).toBe(false)
      h.tickets.add(readyTicket('T-next'))
      const report = await h.dispatcher.tick()
      expect(await settlements(h, slug)).toBe(1)
      expect(report.dispatched).toBe(1)
      expect((await h.store.listBuilds()).map((record) => record.slug)).toHaveLength(2)
      expect(h.launches).not.toContain(slug)
      for (let tick = 0; tick < 3; tick++) {
        h.clock.advance(60_000)
        await h.dispatcher.tick()
      }
      expect(await settlements(h, slug)).toBe(1)
      expect(await failures(h, slug)).toEqual([])
    })

  test('a conflicted parked build waits for a slot ahead of normal claims, then goes first', async () => {
    const h = harness({ toml: VERIFY_TOML, onLaunch: claimOnLaunch })
    const parked = await parkedBuild(h, 'a-parked', 2)
    const busy = await busyBuild(h, 'b-busy')
    await h.dispatcher.tick()
    expect(await settlements(h, parked)).toBe(1)

    h.forge.setPrState(2, { state: 'open', mergeable: false })
    h.tickets.add(readyTicket('T-next'))
    for (let tick = 0; tick < 3; tick++) {
      h.clock.advance(60_000)
      const report = await h.dispatcher.tick()
      expect(report.dispatched).toBe(0)
      expect(report.dispatchFailed).toBe(0)
      expect(report.janitorFailed).toBe(0)
    }
    expect((await types(h, parked)).filter((type) => type === 'pr.conflicted')).toHaveLength(1)
    expect(h.launches).toEqual([])
    expect(await failures(h, parked)).toEqual([])
    expect(await slotWait(h, parked)).toBe('reconcile')
    expect(await h.store.listBuilds()).toHaveLength(2)

    await finish(h, busy)
    h.clock.advance(60_000)
    const freed = await h.dispatcher.tick()
    expect(h.launches).toEqual([parked])
    expect(freed.dispatched).toBe(0)
    expect(await h.store.listBuilds()).toHaveLength(2)
    expect(await slotWait(h, parked)).toBeUndefined()
  })

  test('a reopened parked build waits for a slot, cancels armed auto-merge and keeps its PR', async () => {
    const h = harness({ toml: VERIFY_TOML, onLaunch: claimOnLaunch })
    const parked = await parkedBuild(h, 'a-parked', 2)
    const busy = await busyBuild(h, 'b-busy')
    await h.dispatcher.tick()
    expect(await settlements(h, parked)).toBe(1)
    // An armed native auto-merge, then the operator sends the build back.
    h.forge.setPrState(2, { state: 'open', mergeable: null, nativeAutoMerge: true })
    await h.store.append(parked, {
      actor: DISPATCHER,
      type: 'landing.native-applied',
      payload: { enabled: true },
    })
    await controlBuild({
      store: h.store,
      repo: REPO,
      slug: parked,
      user: 'operator',
      action: { kind: 'reopen', feedback: 'rename the flag' },
    })
    const reopenSeq = (await h.store.getEvents(parked)).at(-1)!.seq

    h.tickets.add(readyTicket('T-next'))
    h.clock.advance(60_000)
    expect((await h.dispatcher.tick()).dispatched).toBe(0)
    expect(h.launches).toEqual([])
    expect(await slotWait(h, parked)).toBe('reopen')
    expect(h.forge.autoMergeCalls.filter((call) => call.number === 2 && !call.enabled)).not.toEqual(
      [],
    )
    const after = (await h.store.getEvents(parked)).filter((e) => e.seq > reopenSeq)
    expect(after).toContainEqual(
      expect.objectContaining({ type: 'landing.native-applied', payload: { enabled: false } }),
    )
    expect(after.map((e) => e.type)).not.toContain('pipeline.settled')
    expect(await failures(h, parked)).toEqual([])

    await finish(h, busy)
    h.clock.advance(60_000)
    expect((await h.dispatcher.tick()).dispatched).toBe(0)
    expect(h.launches).toEqual([parked])
    expect(h.forge.closePrCalls).toEqual([])
    const state = (await readBuildFacts(h.store, parked)).value.state
    expect(state.prState).toBe('open')
    expect(state.status).toBe('running')
    expect(await h.store.listBuilds()).toHaveLength(2)
  })

  test('a parked build whose target moved waits to re-verify ahead of normal claims', async () => {
    const h = harness({ toml: VERIFY_TOML, onLaunch: claimOnLaunch })
    const parked = await parkedBuild(h, 'a-parked', 2)
    const busy = await busyBuild(h, 'b-busy')
    await h.dispatcher.tick()
    expect(await settlements(h, parked)).toBe(1)
    const moved = 'c'.repeat(40)
    h.forge.seedBranch('main', moved)
    await h.store.append(parked, {
      actor: DISPATCHER,
      type: 'target.moved',
      payload: { branch: 'main', sha: moved },
    })
    h.tickets.add(readyTicket('T-next'))
    h.clock.advance(60_000)
    expect((await h.dispatcher.tick()).dispatched).toBe(0)
    expect(h.launches).toEqual([])
    expect(await slotWait(h, parked)).toBe('verification')
    expect(await failures(h, parked)).toEqual([])

    await finish(h, busy)
    h.clock.advance(60_000)
    expect((await h.dispatcher.tick()).dispatched).toBe(0)
    expect(h.launches).toEqual([parked])
  })

  for (const variant of ['reconcile', 'paused-then-resumed'] as const)
    test(`a reconciled parked build (${variant}) waits to re-verify and settles again once verified`, async () => {
      const h = harness({ toml: VERIFY_TOML, onLaunch: claimOnLaunch })
      const parked = await parkedBuild(h, 'a-parked', 2)
      const busy = await busyBuild(h, 'b-busy')
      await h.dispatcher.tick()
      expect(await settlements(h, parked)).toBe(1)
      await h.store.append(parked, {
        actor: DISPATCHER,
        type: 'pr.conflicted',
        payload: { baseSha: 'base-old' },
      })
      await h.store.append(parked, {
        actor: KERNEL,
        type: 'reconcile.started',
        payload: { attempt: 1, baseSha: 'base-old' },
      })
      await h.store.append(parked, {
        actor: agentActor('reconcile', 's_reconcile'),
        type: 'reconcile.completed',
        payload: { mergeCommit: 'merge-1', artifact: { kind: 'reconcile-notes', rev: 0 } },
      })
      if (variant === 'paused-then-resumed') {
        await h.store.append(parked, { actor: KERNEL, type: 'build.paused', payload: {} })
        h.clock.advance(60_000)
        await h.dispatcher.tick()
        // A paused build writes no settlement and requests nothing.
        expect(await settlements(h, parked)).toBe(1)
        expect(await slotWait(h, parked)).toBeUndefined()
        await h.store.append(parked, { actor: KERNEL, type: 'build.resumed', payload: {} })
      }
      h.tickets.add(readyTicket('T-next'))
      for (let tick = 0; tick < 2; tick++) {
        h.clock.advance(60_000)
        expect((await h.dispatcher.tick()).dispatched).toBe(0)
      }
      expect(h.launches).toEqual([])
      expect(await settlements(h, parked)).toBe(1)
      expect(await slotWait(h, parked)).toBe('verification')
      expect(await failures(h, parked)).toEqual([])

      await finish(h, busy)
      h.clock.advance(60_000)
      expect((await h.dispatcher.tick()).dispatched).toBe(0)
      expect(h.launches).toEqual([parked])
      // The runner re-verifies and exits at awaiting-pr.
      await h.store.append(parked, {
        actor: KERNEL,
        type: 'verify.started',
        payload: { step: 'unit', attempt: 2 },
      })
      await h.store.append(parked, {
        actor: KERNEL,
        type: 'verify.completed',
        payload: { step: 'unit', attempt: 2, pass: true },
      })
      await h.store.releaseLease(parked, `runner-${parked}`)
      h.clock.advance(60_000)
      expect((await h.dispatcher.tick()).dispatched).toBe(1)
      expect(await settlements(h, parked)).toBe(2)
      expect(await slotWait(h, parked)).toBeUndefined()
    })

  test('a pending abort on a parked build launches its runner at full capacity', async () => {
    const h = harness({ toml: VERIFY_TOML, onLaunch: claimOnLaunch })
    const parked = await parkedBuild(h, 'a-parked', 2)
    await busyBuild(h, 'b-busy')
    await h.dispatcher.tick()
    expect(await settlements(h, parked)).toBe(1)
    await h.store.append(parked, {
      actor: humanActor('operator'),
      type: 'build.abort-requested',
      payload: {},
    })
    h.clock.advance(60_000)
    await h.dispatcher.tick()
    expect(h.launches).toEqual([parked])
  })

  test('a build between finalize.completed and its post-steps keeps its slot when interrupted; paused or blocked frees it', async () => {
    const toml = `${VERIFY_TOML}\n[finalize]\nsteps = ["notes"]\n[finalize.notes]\nkind = "check"\ncommand = "run"\n`
    for (const variant of ['paused', 'blocked', 'interrupted'] as const) {
      const h = harness({ toml, onLaunch: claimOnLaunch })
      const slug = await parkedBuild(h, 'a-finalizing', 2)
      if (variant === 'paused')
        await h.store.append(slug, { actor: KERNEL, type: 'build.paused', payload: {} })
      if (variant === 'blocked') {
        await firstRunEnded(h, slug)
        await h.store.append(slug, {
          actor: KERNEL,
          type: 'escalation.raised',
          payload: { id: 'e_1', phase: 'finalize', source: 'stall', question: 'why?' },
        })
      }
      h.tickets.add(readyTicket('T-next'))
      const waiting = variant !== 'interrupted'
      expect((await h.dispatcher.tick()).dispatched).toBe(waiting ? 1 : 0)
      expect(await settlements(h, slug)).toBe(0)
      expect(await slotWait(h, slug)).toBeUndefined()
      expect(await h.store.listBuilds()).toHaveLength(waiting ? 2 : 1)
      // An interrupted unfinished build is relaunched without admission.
      expect(h.launches.includes(slug)).toBe(!waiting)
    }
  })

  test('a settled build that is then paused frees its slot', async () => {
    const h = harness({ toml: VERIFY_TOML })
    const slug = await parkedBuild(h, 'a-parked', 2)
    await h.dispatcher.tick()
    expect(await settlements(h, slug)).toBe(1)
    await h.store.append(slug, { actor: KERNEL, type: 'build.paused', payload: {} })
    h.tickets.add(readyTicket('T-next'))
    h.clock.advance(60_000)
    expect((await h.dispatcher.tick()).dispatched).toBe(1)
  })

  /** A recovery-capable provider whose reaps and releases are counted. */
  function remoteHarness(effects: string[], execution?: WorkspaceProvider['buildExecution']) {
    const provider = {
      ...continuationProvider(effects),
      ...(execution ? { buildExecution: execution } : {}),
    }
    const recovery = provider.recovery!
    const reap = recovery.reap.bind(recovery)
    recovery.reap = async (...args) => {
      effects.push('reap')
      return reap(...args)
    }
    provider.release = async () => {
      effects.push('release')
    }
    return harness({
      toml: VERIFY_TOML,
      workspaceProvider: provider,
      onLaunch: claimOnLaunch,
      opts: { leaseTtlMs: 0 },
    })
  }
  async function lostExecution(h: Harness, slug: string): Promise<void> {
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'execution.started',
      payload: {
        instance: `lost-${slug}`,
        provider: 'remote-test',
        workspaceRef: `sandbox-${slug}`,
      },
    })
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'execution.ended',
      payload: { instance: `lost-${slug}`, workspaceRef: `sandbox-${slug}`, outcome: 'lost' },
    })
  }
  const released = async (h: Harness, slug: string) =>
    (await types(h, slug)).filter((type) => type === 'workspace.released').length

  test('a finished parked build keeps its lost remote workspace until it is admitted or merges', async () => {
    const effects: string[] = []
    const h = remoteHarness(effects)
    const consent = await parkedBuild(h, 'a-consent', 2, true)
    const held = await parkedBuild(h, 'b-held', 3, true)
    await h.store.append(held, {
      actor: humanActor('operator'),
      type: 'build.hold-requested',
      payload: {},
    })
    for (const slug of [consent, held]) await lostExecution(h, slug)
    // Includes the tick that first writes settlement.
    for (let tick = 0; tick < 3; tick++) {
      await h.dispatcher.tick()
      await h.dispatcher.drainProvisioning()
      h.clock.advance(60_000)
    }
    expect(await settlements(h, consent)).toBe(1)
    expect(await settlements(h, held)).toBe(1)
    expect(effects).toEqual([])
    expect(h.launches).toEqual([])
    expect(await released(h, consent)).toBe(0)
    expect(await released(h, held)).toBe(0)

    // Admitted recovery work fences and replaces the stale environment first.
    h.forge.setPrState(2, { state: 'open', mergeable: false })
    await h.dispatcher.tick()
    await h.dispatcher.drainProvisioning()
    expect(effects).toEqual(['reap', 'provision'])
    expect(await released(h, consent)).toBe(1)
    expect(h.launches).toEqual([consent])
    expect(await failures(h, held)).toEqual([])

    // The held build's workspace is released on merge, as before.
    h.forge.setPrState(3, { state: 'merged', sha: 'squash-1' })
    h.clock.advance(60_000)
    await h.dispatcher.tick()
    expect(await released(h, held)).toBe(1)
    expect(await types(h, held)).toContain('build.completed')
  })

  test('a re-verifying parked build keeps its slot past lease expiry while its execution runs', async () => {
    const effects: string[] = []
    let observes = 0
    const h = remoteHarness(effects, {
      async start() {
        throw new Error('must not launch')
      },
      async observe() {
        observes++
        return { state: 'running' }
      },
    })
    const running = await parkedBuild(h, 'a-running', 2, true)
    const waiting = await parkedBuild(h, 'b-waiting', 3, true)
    await h.dispatcher.tick()
    expect(await settlements(h, running)).toBe(1)
    expect(await settlements(h, waiting)).toBe(1)
    expect(await reportedSlot(h, running)).toEqual({ state: 'none' })

    // A admitted for its reconcile, now re-verifying on a provider-confirmed
    // execution whose lease expires.
    await h.store.append(running, {
      actor: DISPATCHER,
      type: 'slot.admitted',
      payload: { request: 'reconcile' },
    })
    await h.store.append(running, {
      actor: KERNEL,
      type: 'reconcile.started',
      payload: { attempt: 1, baseSha: 'base-old' },
    })
    await h.store.append(running, {
      actor: agentActor('reconcile', 's_reconcile'),
      type: 'reconcile.completed',
      payload: { mergeCommit: 'merge-1', artifact: { kind: 'reconcile-notes', rev: 0 } },
    })
    await h.store.append(running, {
      actor: DISPATCHER,
      type: 'execution.started',
      payload: {
        instance: 'remote-1',
        provider: 'remote-test',
        workspaceRef: `sandbox-${running}`,
        commandId: 'cmd-1',
      },
    })
    await h.store.claimLease(running, 'runner-remote', 100)
    h.clock.advance(60_000)
    h.forge.setPrState(3, { state: 'open', mergeable: false })
    h.tickets.add(readyTicket('T-next'))
    for (let tick = 0; tick < 2; tick++) {
      const report = await h.dispatcher.tick()
      await h.dispatcher.drainProvisioning()
      expect(report.dispatched).toBe(0)
      h.clock.advance(60_000)
    }
    expect(observes).toBeGreaterThan(0)
    expect(h.launches).toEqual([])
    expect(effects).toEqual([])
    expect(await slotWait(h, waiting)).toBe('reconcile')
    expect(await reportedSlot(h, waiting)).toEqual({ state: 'requested', request: 'reconcile' })
    expect(await reportedSlot(h, running)).toEqual({ state: 'held' })
    expect(await failures(h, waiting)).toEqual([])

    // The runner re-verifies; provider-proved completion ends the execution and frees the slot.
    await h.store.append(running, {
      actor: KERNEL,
      type: 'verify.started',
      payload: { step: 'unit', attempt: 2 },
    })
    await h.store.append(running, {
      actor: KERNEL,
      type: 'verify.completed',
      payload: { step: 'unit', attempt: 2, pass: true },
    })
    await h.store.append(running, {
      actor: DISPATCHER,
      type: 'execution.ended',
      payload: {
        instance: 'remote-1',
        workspaceRef: `sandbox-${running}`,
        outcome: 'completed',
        exitCode: 0,
      },
    })
    await h.dispatcher.tick()
    await h.dispatcher.drainProvisioning()
    expect(await settlements(h, running)).toBe(2)
    expect(h.launches).toEqual([waiting])
  })

  test('a settled build that is then paused keeps its workspace; an unfinished paused build is still reaped', async () => {
    const effects: string[] = []
    const h = remoteHarness(effects)
    const finished = await parkedBuild(h, 'a-finished', 2, true)
    await lostExecution(h, finished)
    await h.dispatcher.tick()
    expect(await settlements(h, finished)).toBe(1)
    await h.store.append(finished, { actor: KERNEL, type: 'build.paused', payload: {} })
    h.clock.advance(60_000)
    await h.dispatcher.tick()
    expect(effects).toEqual([])
    expect(await released(h, finished)).toBe(0)

    await ticketed(h, 'b-unfinished', true)
    await lostExecution(h, 'b-unfinished')
    await h.store.append('b-unfinished', { actor: KERNEL, type: 'build.paused', payload: {} })
    h.clock.advance(60_000)
    await h.dispatcher.tick()
    expect(effects).toEqual(['reap'])
    expect(await released(h, 'b-unfinished')).toBe(1)
    expect(await released(h, finished)).toBe(0)
  })

  test("an ended execution's session on a finished build is settled without a slot, reap or provisioning", async () => {
    const effects: string[] = []
    const h = remoteHarness(effects)
    const first = await parkedBuild(h, 'a-orphan', 2, true)
    const second = await parkedBuild(h, 'b-orphan', 3, true)
    await busyBuild(h, 'c-busy')
    await h.dispatcher.tick()
    expect(await settlements(h, first)).toBe(1)
    expect(await settlements(h, second)).toBe(1)
    for (const slug of [first, second]) {
      // An open, unsuspended session left by an execution that has ended.
      await h.store.append(slug, {
        actor: KERNEL,
        type: 'session.started',
        payload: {
          session: `orphan-${slug}`,
          role: 'verify',
          runner: 'scripted',
          phase: 'verify:e2e',
          round: 1,
        },
      })
      await lostExecution(h, slug)
    }
    h.tickets.add(readyTicket('T-next'))
    h.clock.advance(60_000)
    expect((await h.dispatcher.tick()).dispatched).toBe(0)
    await h.dispatcher.drainProvisioning()
    // Every slot is taken, yet both sessions are settled in place: no runner,
    // reap or provisioning is needed to close them.
    expect(effects).toEqual([])
    expect(h.launches).toEqual([])
    for (const slug of [first, second]) {
      expect((await readBuildFacts(h.store, slug)).value.state.sessions.open).toEqual([])
      expect(await types(h, slug)).not.toContain('workspace.provision-started')
      expect(await failures(h, slug)).toEqual([])
    }
  })

  // SPEC §12 "Slot admission order": urgent parked work, urgent claims,
  // normal parked work, normal claims. None of these seed `urgentWaiting`:
  // the tick discovers urgent demand itself.
  describe('slot admission order', () => {
    /** Settled and conflicted before any tick, so no scan fact exists yet. */
    async function conflictedParked(h: Harness, slug: string, number: number): Promise<string> {
      await parkedBuild(h, slug, number)
      const state = (await readBuildFacts(h.store, slug)).value.state
      await h.store.append(slug, {
        actor: DISPATCHER,
        type: 'pipeline.settled',
        payload: { cycle: settlementKey(state) },
      })
      h.forge.setPrState(number, { state: 'open', mergeable: false })
      return slug
    }
    const latestScan = async (h: Harness) => {
      const events = h.store.getRepoEvents ? await h.store.getRepoEvents(REPO).catch(() => []) : []
      const scan = events.findLast((event) => event.type === 'dispatcher.ticket-scan-completed')
      return scan?.type === 'dispatcher.ticket-scan-completed' ? scan.payload : undefined
    }
    const buildFor = async (h: Harness, ticket: string) =>
      (await h.store.listBuilds()).find((record) => record.ticket?.id === ticket)?.slug
    const setPriority = (h: Harness, slug: string, priority: TicketPriority) =>
      h.store.append(slug, {
        actor: humanActor('operator'),
        type: 'build.priority-set',
        payload: prioritySetPayload(priority),
      })
    const scans = (h: Harness) => {
      let calls = 0
      return {
        wrapTickets: (source: FakeTicketSource) => {
          const listReady = source.listReady.bind(source)
          source.listReady = async (...args: Parameters<typeof listReady>) => {
            calls++
            return listReady(...args)
          }
          return source
        },
        calls: () => calls,
        h,
      }
    }

    test('cold start: an urgent ticket takes the free slot ahead of a normal reconcile', async () => {
      const h = harness({ toml: VERIFY_TOML, onLaunch: claimOnLaunch })
      const parked = await conflictedParked(h, 'a-parked', 2)
      h.tickets.add(readyTicket('U1', { priority: 'urgent' }))
      expect(await latestScan(h)).toBeUndefined()
      const report = await h.dispatcher.tick()
      expect(report.dispatched).toBe(1)
      const urgent = await buildFor(h, 'U1')
      expect(urgent).toBeDefined()
      expect(h.launches).toEqual([urgent!])
      expect(await slotWait(h, parked)).toBe('reconcile')
      expect(await failures(h, parked)).toEqual([])
      // The urgent build records its ticket's priority.
      expect((await readBuildFacts(h.store, urgent!)).value.state.priority).toBe('urgent')

      // No starvation: the slot the urgent build frees goes to the parked
      // build in the same tick's post-dispatch pass.
      await finish(h, urgent!)
      h.clock.advance(60_000)
      await h.dispatcher.tick()
      expect(h.launches).toEqual([urgent!, parked])
    })

    for (const variant of ['zero prior demand', 'intervening observation scan'] as const)
      test(`${variant}: the tick that frees a slot lists the urgent ticket first`, async () => {
        const h = harness({ toml: VERIFY_TOML, onLaunch: claimOnLaunch })
        const parked = await parkedBuild(h, 'a-parked', 2)
        const busy = await busyBuild(h, 'b-busy')
        await h.dispatcher.tick()
        expect(await settlements(h, parked)).toBe(1)
        expect((await latestScan(h))?.urgentWaiting).toBeUndefined()
        h.forge.setPrState(2, { state: 'open', mergeable: false })
        h.tickets.add(readyTicket('U1', { priority: 'urgent' }))
        if (variant === 'intervening observation scan') {
          h.clock.advance(60_000)
          await h.dispatcher.observeReady()
          expect((await latestScan(h))?.mode).toBe('observation')
        }
        await finish(h, busy)
        h.clock.advance(1_000)
        await h.dispatcher.tick()
        const urgent = await buildFor(h, 'U1')
        expect(urgent).toBeDefined()
        expect(h.launches).toEqual([urgent!])
        expect(await slotWait(h, parked)).toBe('reconcile')
      })

    test('with no urgent work a deferred parked build takes the slot in the same tick, ahead of normal claims', async () => {
      const h = harness({ toml: VERIFY_TOML, onLaunch: claimOnLaunch })
      const parked = await conflictedParked(h, 'a-parked', 2)
      h.tickets.add(readyTicket('N1'))
      const report = await h.dispatcher.tick()
      expect(h.launches).toEqual([parked])
      expect(report.dispatched).toBe(0)
      expect(await buildFor(h, 'N1')).toBeUndefined()
      expect(report.janitorDiagnostics).toEqual([])
    })

    test('a work deadline that passes before deferred admission admits and reads nothing', async () => {
      const work = new AbortController()
      const h = harness({
        toml: VERIFY_TOML,
        onLaunch: claimOnLaunch,
        // The ready listing is the last transport call before deferred
        // admission; the invocation's work deadline passes during it.
        wrapTickets: (source) => {
          const listReady = source.listReady.bind(source)
          source.listReady = async (...args: Parameters<typeof listReady>) => {
            work.abort()
            return listReady(...args)
          }
          return source
        },
      })
      const parked = await conflictedParked(h, 'a-parked', 2)
      h.tickets.add(readyTicket('N1'))
      const getBuild = h.store.getBuild.bind(h.store)
      // Reads once the deadline passed; earlier record refreshes are the
      // listing's, not deferred admission's.
      const reads: string[] = []
      h.store.getBuild = async (slug) => {
        if (work.signal.aborted) reads.push(slug)
        return getBuild(slug)
      }
      await h.dispatcher.tick({ workSignal: work.signal })
      expect(h.launches).toEqual([])
      expect(reads).not.toContain(parked)
      // The parked build stays durable work for the next invocation.
      h.clock.advance(60_000)
      await h.dispatcher.tick()
      expect(h.launches).toEqual([parked])
    })

    test('urgent parked work goes ahead of normal parked work, whichever is visited first', async () => {
      const h = harness({ toml: VERIFY_TOML, onLaunch: claimOnLaunch })
      const normal = await conflictedParked(h, 'a-normal', 2)
      const urgent = await conflictedParked(h, 'z-urgent', 3)
      await setPriority(h, urgent, 'urgent')
      await h.dispatcher.tick()
      expect(h.launches).toEqual([urgent])
      expect(await slotWait(h, normal)).toBe('reconcile')
      const summaries = await listOperatorBuilds({
        store: h.store,
        repo: REPO,
        scope: 'active',
        now: h.clock(),
      })
      expect(summaries.find((summary) => summary.slug === urgent)?.priority).toBe('urgent')
      expect(summaries.find((summary) => summary.slug === normal)).not.toHaveProperty('priority')
    })

    test('ab priority on a waiting build flips the order on the next tick', async () => {
      const h = harness({ toml: VERIFY_TOML, onLaunch: claimOnLaunch })
      const first = await conflictedParked(h, 'a-first', 2)
      const second = await conflictedParked(h, 'b-second', 3)
      const busy = await busyBuild(h, 'c-busy')
      await h.dispatcher.tick()
      expect(h.launches).toEqual([])
      await controlBuild({
        store: h.store,
        repo: REPO,
        slug: second,
        user: 'operator',
        action: { kind: 'priority', priority: 'urgent' },
      })
      await finish(h, busy)
      h.clock.advance(60_000)
      await h.dispatcher.tick()
      expect(h.launches).toEqual([second])
      expect(await slotWait(h, first)).toBe('reconcile')
      expect(await failures(h, first)).toEqual([])
    })

    test('an urgent ticket blocked on a dependency never holds back normal parked work', async () => {
      const h = harness({ toml: VERIFY_TOML, onLaunch: claimOnLaunch })
      const parked = await conflictedParked(h, 'a-parked', 2)
      h.tickets.add(readyTicket('U1', { priority: 'urgent', blockedBy: ['B1'] }))
      h.tickets.add(readyTicket('B1', { state: 'Triage' }))
      const report = await h.dispatcher.tick()
      expect(report.dependencyBlocked).toBe(1)
      expect(h.launches).toEqual([parked])
      expect((await latestScan(h))?.urgentWaiting).toBeUndefined()
    })

    test('an urgent ticket that cannot fit is recorded as urgent demand for status surfaces', async () => {
      const h = harness({ toml: VERIFY_TOML, onLaunch: claimOnLaunch })
      const urgent = await conflictedParked(h, 'a-urgent', 2)
      await setPriority(h, urgent, 'urgent')
      h.tickets.add(readyTicket('U1', { priority: 'urgent' }))
      await h.dispatcher.tick()
      // Tier 1 took the only slot; the urgent claim waits as demand.
      expect(h.launches).toEqual([urgent])
      expect(await buildFor(h, 'U1')).toBeUndefined()
      expect((await latestScan(h))?.urgentWaiting).toBe(1)
    })

    test('with intake off nothing defers and normal parked work is admitted in the sweep', async () => {
      const counted = scans(harness())
      const h = harness({
        toml: VERIFY_TOML,
        onLaunch: claimOnLaunch,
        wrapTickets: counted.wrapTickets,
      })
      const parked = await conflictedParked(h, 'a-parked', 2)
      h.tickets.add(readyTicket('U1', { priority: 'urgent' }))
      await h.dispatcher.tick({ acceptNewWork: false })
      expect(h.launches).toEqual([parked])
      expect(counted.calls()).toBe(0)
    })

    test('an incomplete urgent evaluation launches no deferred normal waiter', async () => {
      const h = harness({
        toml: VERIFY_TOML,
        onLaunch: claimOnLaunch,
        wrapTickets: (source) => {
          source.listReady = async () => {
            throw new Error('listing unavailable')
          }
          return source
        },
      })
      const parked = await conflictedParked(h, 'a-parked', 2)
      await expect(h.dispatcher.tick()).rejects.toThrow('listing unavailable')
      expect(h.launches).toEqual([])
      expect(await failures(h, parked)).toEqual([])
    })

    test('an observation scan never authorizes a deferred normal launch', async () => {
      const h = harness({ toml: VERIFY_TOML, onLaunch: claimOnLaunch })
      const parked = await conflictedParked(h, 'a-parked', 2)
      await h.dispatcher.observeReady()
      // The admission scan is not due on its own, and the forced one fails.
      const listReady = h.tickets.listReady.bind(h.tickets)
      h.tickets.listReady = async () => {
        throw new Error('listing unavailable')
      }
      await expect(h.dispatcher.tick()).rejects.toThrow('listing unavailable')
      expect(h.launches).toEqual([])
      h.tickets.listReady = listReady
      h.clock.advance(1_000)
      await h.dispatcher.tick()
      expect(h.launches).toEqual([parked])
    })

    test('capacity, backpressure, node admission and carries read slot candidates, never the fleet (#1511)', async () => {
      const { slotCandidateReadBudget } = await import('../testing/reduced-read-budget')
      await slotCandidateReadBudget()
    }, 120_000)

    test('waiting parked builds and a refused deferred launch keep idle ticks bounded', async () => {
      const { slotAdmissionReadBudget } = await import('../testing/reduced-read-budget')
      let calls = 0
      const h = harness({
        toml: VERIFY_TOML,
        // Only the busy build holds a lease; parked launches are refused
        // leases, so a deferred build defers again on every tick.
        onLaunch: (slug, store) => (slug === 'c-busy' ? claimOnLaunch(slug, store) : undefined),
        launchResult: 'already-active',
        wrapTickets: (source) => {
          const listReady = source.listReady.bind(source)
          source.listReady = async (...args: Parameters<typeof listReady>) => {
            calls++
            return listReady(...args)
          }
          return source
        },
      })
      const normal = await conflictedParked(h, 'a-normal', 2)
      const urgent = await conflictedParked(h, 'b-urgent', 3)
      await setPriority(h, urgent, 'urgent')
      const busy = await busyBuild(h, 'c-busy')
      await h.dispatcher.tick()
      expect(h.launches).toEqual([])
      await slotAdmissionReadBudget({
        store: h.store as MemoryBuildStore,
        slug: normal,
        tick: () => h.dispatcher.tick(),
        listed: () => calls,
        launched: () => h.launches.length,
        advance: () => h.clock.advance(5_000),
        advanceDue: () => h.clock.advance(60_000),
        free: async () => {
          await finish(h, busy)
          await h.store.append(urgent, {
            actor: DISPATCHER,
            type: 'build.completed',
            payload: { outcome: 'merged' },
          })
        },
      })
      // Admitted, the normal build holds its slot and its refused launch is
      // retried; nothing else ever launches.
      expect(new Set(h.launches)).toEqual(new Set([normal]))
    }, 120_000)

    test('a low waiter on a source without priority defers with one forced listing, idle ticks bounded', async () => {
      const { slotAdmissionReadBudget } = await import('../testing/reduced-read-budget')
      let calls = 0
      const h = harness({
        toml: VERIFY_TOML,
        onLaunch: (slug, store) => (slug === 'c-busy' ? claimOnLaunch(slug, store) : undefined),
        launchResult: 'already-active',
        wrapTickets: (source) => {
          const listReady = source.listReady.bind(source)
          source.listReady = async (...args: Parameters<typeof listReady>) => {
            calls++
            return listReady(...args)
          }
          // Without the capability, a low waiter still yields to normal claims.
          return new Proxy(source, {
            get: (target, key, receiver) =>
              key === 'priority' ? false : Reflect.get(target, key, receiver),
          })
        },
      })
      const low = await conflictedParked(h, 'a-low', 2)
      await setPriority(h, low, 'low')
      const busy = await busyBuild(h, 'c-busy')
      await h.dispatcher.tick()
      expect(h.launches).toEqual([])
      await slotAdmissionReadBudget({
        store: h.store as MemoryBuildStore,
        slug: low,
        tick: () => h.dispatcher.tick(),
        listed: () => calls,
        launched: () => h.launches.length,
        advance: () => h.clock.advance(5_000),
        advanceDue: () => h.clock.advance(60_000),
        free: () => finish(h, busy),
      })
      expect(new Set(h.launches)).toEqual(new Set([low]))
    }, 120_000)

    test('an answered build and a paused build waiting behind a busy one keep idle ticks bounded', async () => {
      const { slotAdmissionReadBudget } = await import('../testing/reduced-read-budget')
      let calls = 0
      const h = harness({
        toml: VERIFY_TOML,
        onLaunch: (slug, store) => (slug === 'c-busy' ? claimOnLaunch(slug, store) : undefined),
        launchResult: 'already-active',
        wrapTickets: (source) => {
          const listReady = source.listReady.bind(source)
          source.listReady = async (...args: Parameters<typeof listReady>) => {
            calls++
            return listReady(...args)
          }
          return source
        },
      })
      const answered = await answeredLeaf(h, 'a-answered')
      await ticketed(h, 'b-paused')
      await h.store.append('b-paused', { actor: KERNEL, type: 'build.paused', payload: {} })
      const busy = await busyBuild(h, 'c-busy')
      await h.dispatcher.tick()
      expect(h.launches).toEqual([])
      expect(await slotWait(h, answered)).toBe('resume')
      await slotAdmissionReadBudget({
        store: h.store as MemoryBuildStore,
        slug: answered,
        tick: () => h.dispatcher.tick(),
        listed: () => calls,
        launched: () => h.launches.length,
        advance: () => h.clock.advance(5_000),
        advanceDue: () => h.clock.advance(60_000),
        free: () => finish(h, busy),
      })
      expect(new Set(h.launches)).toEqual(new Set([answered]))
      expect(await admissions(h, 'b-paused')).toBe(0)
    }, 120_000)

    /** A leaf blocked on a question that an operator then answered: it holds
     * no slot until admitted (SPEC §12 "What holds a slot"). */
    async function answeredLeaf(h: Harness, slug: string, lease?: string): Promise<string> {
      await ticketed(h, slug)
      await firstRunEnded(h, slug)
      if (lease !== undefined) await h.store.claimLease(slug, lease, 120_000)
      await h.store.append(slug, {
        actor: KERNEL,
        type: 'escalation.raised',
        payload: { id: `esc-${slug}`, phase: 'implement', source: 'stall', question: 'why?' },
      })
      await h.store.append(slug, {
        actor: humanActor('operator'),
        type: 'escalation.answered',
        payload: { id: `esc-${slug}`, answer: 'retry', resolution: 'retry' },
      })
      return slug
    }
    const admissions = async (h: Harness, slug: string) =>
      (await types(h, slug)).filter((type) => type === 'slot.admitted').length

    test('a waiter recorded idle while blocked is admitted once answered and a slot frees (#1511)', async () => {
      const h = harness({ toml: VERIFY_TOML, onLaunch: claimOnLaunch })
      const busy = await busyBuild(h, 'b-busy')
      const slug = 'a-blocked'
      await ticketed(h, slug)
      await firstRunEnded(h, slug)
      await h.store.append(slug, {
        actor: KERNEL,
        type: 'escalation.raised',
        payload: { id: `esc-${slug}`, phase: 'implement', source: 'stall', question: 'why?' },
      })
      await h.dispatcher.tick()
      const rules = Reflect.get(h.dispatcher, 'slotRules') as string
      const candidates = async () =>
        (await h.store.listWorkBuilds(REPO, { slotCandidates: rules })).map(({ slug }) => slug)
      expect(await candidates()).not.toContain(slug)
      // The answer moves the build, which erases its verdict.
      await h.store.append(slug, {
        actor: humanActor('operator'),
        type: 'escalation.answered',
        payload: { id: `esc-${slug}`, answer: 'retry', resolution: 'retry' },
      })
      expect(await candidates()).toContain(slug)
      h.clock.advance(60_000)
      await h.dispatcher.tick()
      expect(h.launches).toEqual([])
      expect(await slotWait(h, slug)).toBe('resume')
      await finish(h, busy)
      h.clock.advance(60_000)
      await h.dispatcher.tick()
      expect(h.launches).toEqual([slug])
      expect(await admissions(h, slug)).toBe(1)
    })

    test('a node recorded idle that comes to need verification is admitted (#1511)', async () => {
      const h = harness({ toml: VERIFY_TOML, onLaunch: claimOnLaunch })
      const slug = 'node'
      const ref = { source: 'fake', id: `T-${slug}`, title: slug }
      await h.store.createBuild({ slug, repo: REPO, ticket: ref, branch: `ab-node/${slug}` })
      h.forge.seedBranch(`ab-node/${slug}`, BASE_SHA)
      await h.store.append(slug, {
        actor: DISPATCHER,
        type: 'build.created',
        payload: { ticket: ref, repo: REPO, baseBranch: 'main', kind: 'node' },
      })
      await h.store.append(slug, {
        actor: DISPATCHER,
        type: 'node.opened',
        payload: { sha: BASE_SHA },
      })
      const view = Reflect.get(h.dispatcher, 'store') as RepoViewStore
      const call = (method: string, ...args: unknown[]) =>
        (Reflect.get(h.dispatcher, method) as (...a: unknown[]) => Promise<unknown>).apply(
          h.dispatcher,
          args,
        )
      const rules = Reflect.get(h.dispatcher, 'slotRules') as string
      const candidates = async () =>
        (await h.store.listWorkBuilds(REPO, { slotCandidates: rules })).map(({ slug }) => slug)
      await view.refresh()
      await call('capacityBuilds')
      expect(await candidates()).not.toContain(slug)
      // A verification cycle is new runner work: its events erase the verdict.
      const head = 'c'.repeat(40)
      await h.store.append(slug, {
        actor: DISPATCHER,
        type: 'integration.observed',
        payload: { openChildren: [], diagnostics: [], contributions: ['child'] },
      })
      await h.store.append(slug, {
        actor: DISPATCHER,
        type: 'node.compared',
        payload: { headSha: head, parentSha: BASE_SHA, ahead: 1 },
      })
      await h.store.append(slug, {
        actor: DISPATCHER,
        type: 'integration.prepared',
        payload: { id: 'cycle', head, parent: BASE_SHA, config: '{"verify":{"steps":["unit"]}}' },
      })
      expect(await candidates()).toContain(slug)
      expect(await reportedSlot(h, slug)).toEqual({ state: 'requested', request: 'verification' })
      // Node admission, with this pass's claims already evaluated.
      Reflect.set(h.dispatcher, 'admissionBoundary', false)
      await view.refresh()
      await call('admitWaitingNodes', emptyTickReport(), new Set(), {})
      expect(await admissions(h, slug)).toBe(1)
    })

    test('a store without the duty filters fails capacity reads, never lists the fleet (#1511)', async () => {
      const h = harness({ toml: VERIFY_TOML, onLaunch: claimOnLaunch })
      await answeredLeaf(h, 'a-answered')
      const store = h.store as MemoryBuildStore
      const listWorkBuilds = store.listWorkBuilds.bind(store)
      store.listWorkBuilds = async (repo, query) => {
        if (query && ('slotCandidates' in query || 'openPr' in query || 'node' in query))
          throw new BuildFeedUnsupportedError('workBuildFilters')
        return listWorkBuilds(repo, query)
      }
      const { memoryStoreRequestCounter } = await import('../testing/reduced-read-budget')
      const toml = `${VERIFY_TOML}\n[policy]\nmaxOpenPrs = 5\n`
      const dispatcher = harness({ store, clock: h.clock, toml }).dispatcher
      const view = Reflect.get(dispatcher, 'store') as RepoViewStore
      await view.refresh()
      const counters = [memoryStoreRequestCounter(store), memoryStoreRequestCounter(view)]
      const call = (method: string, ...args: unknown[]) =>
        (Reflect.get(dispatcher, method) as (...a: unknown[]) => Promise<unknown>).apply(
          dispatcher,
          args,
        )
      for (const run of [
        () => call('capacityBuilds'),
        () => call('withOpenPrBuilds', [], new Set(), false),
        () => call('admitWaitingNodes', emptyTickReport(), new Set(), {}),
      ])
        await expect(run()).rejects.toBeInstanceOf(BuildFeedUnsupportedError)
      for (const counter of counters) {
        const vector = counter.vector()
        for (const name of ['listBuilds', 'listOpenBuilds', 'getRepoBuildDigests'])
          expect([name, vector[name] ?? 0]).toEqual([name, 0])
        counter.restore()
      }
      // A whole tick fails before it admits anything.
      await expect(dispatcher.tick()).rejects.toBeInstanceOf(BuildFeedUnsupportedError)
      expect(await admissions(h, 'a-answered')).toBe(0)
      expect(h.launches).toEqual([])
    })

    test('answering escalations never raises occupancy; a freed slot admits one, urgent first', async () => {
      const h = harness({ toml: `capacity = 2\n${VERIFY_TOML}`, onLaunch: claimOnLaunch })
      const busy = await busyBuild(h, 'a-busy')
      await busyBuild(h, 'b-busy')
      const answered = [
        await answeredLeaf(h, 'c-answered'),
        await answeredLeaf(h, 'd-answered'),
        await answeredLeaf(h, 'e-answered'),
      ]
      await setPriority(h, 'e-answered', 'urgent')
      h.clock.advance(60_000)
      await h.dispatcher.tick()
      expect(h.launches).toEqual([])
      for (const slug of answered) {
        expect(await admissions(h, slug)).toBe(0)
        expect(await slotWait(h, slug)).toBe('resume')
      }
      expect(await reportedSlot(h, 'e-answered')).toEqual({
        state: 'requested',
        request: 'resume',
        priority: 'urgent',
      })
      expect(await reportedSlot(h, 'a-busy')).toEqual({ state: 'held' })
      await finish(h, busy)
      h.clock.advance(60_000)
      await h.dispatcher.tick()
      expect(h.launches).toEqual(['e-answered'])
      expect(await admissions(h, 'e-answered')).toBe(1)
      expect(await reportedSlot(h, 'e-answered')).toEqual({ state: 'held' })
      for (const slug of ['c-answered', 'd-answered']) {
        expect(await admissions(h, slug)).toBe(0)
        expect(await slotWait(h, slug)).toBe('resume')
        expect(await reportedSlot(h, slug)).toEqual({ state: 'requested', request: 'resume' })
      }
    })

    test('the reported slot state follows a leaf from claim to settlement, as admission counts it (#1341)', async () => {
      const h = harness({ toml: VERIFY_TOML, onLaunch: claimOnLaunch })
      const leaf = 'a-leaf'
      await ticketed(h, leaf)
      // Claimed: admitted by its build.created.
      expect(await reportedSlot(h, leaf)).toEqual({ state: 'held' })
      await firstRunEnded(h, leaf)
      await h.store.append(leaf, {
        actor: KERNEL,
        type: 'escalation.raised',
        payload: { id: 'esc-leaf', phase: 'implement', source: 'stall', question: 'why?' },
      })
      expect(await reportedSlot(h, leaf)).toEqual({ state: 'none' })
      await h.store.append(leaf, {
        actor: humanActor('operator'),
        type: 'escalation.answered',
        payload: { id: 'esc-leaf', answer: 'retry', resolution: 'retry' },
      })
      expect(await reportedSlot(h, leaf)).toEqual({ state: 'requested', request: 'resume' })
      h.clock.advance(60_000)
      await h.dispatcher.tick()
      expect(await admissions(h, leaf)).toBe(1)
      expect(await reportedSlot(h, leaf)).toEqual({ state: 'held' })
      // Finished but unsettled it keeps its slot; settled, it waits on the
      // merge decision and holds none.
      const parked = await parkedBuild(h, 'b-parked', 2)
      expect(await reportedSlot(h, parked)).toEqual({ state: 'held' })
      await h.dispatcher.tick()
      expect(await settlements(h, parked)).toBe(1)
      expect(await reportedSlot(h, parked)).toEqual({ state: 'none' })
    })

    // A bare lease is no launch record and no execution: it carries nothing.
    test('a bare lease from before the answer does not keep the slot (f_43f94fec)', async () => {
      const h = harness({ toml: VERIFY_TOML, onLaunch: claimOnLaunch })
      await busyBuild(h, 'a-busy')
      const leaf = await answeredLeaf(h, 'b-answered', 'runner-old')
      h.tickets.add(readyTicket('T-next'))
      expect((await h.dispatcher.tick()).dispatched).toBe(0)
      expect(await slotWait(h, leaf)).toBe('resume')
      // Past its old lease, and on a fresh dispatcher, it is still a waiter.
      h.clock.advance(180_000)
      const fresh = harness({
        toml: VERIFY_TOML,
        clock: h.clock,
        store: h.store,
        tickets: [readyTicket('T-next')],
        onLaunch: claimOnLaunch,
      })
      expect((await fresh.dispatcher.tick()).dispatched).toBe(0)
      expect([...h.launches, ...fresh.launches]).toEqual([])
      expect(await admissions(h, leaf)).toBe(0)
      expect(await slotWait(h, leaf)).toBe('resume')
    })

    test('admission is durable: a fresh dispatcher relaunches an admitted leaf before a claim (f_1b47afee)', async () => {
      // The launch writes nothing: a dispatcher that crashed after admitting
      // the leaf but before any runner attached.
      const h = harness({ toml: VERIFY_TOML })
      const leaf = await answeredLeaf(h, 'a-answered')
      h.clock.advance(60_000)
      await h.dispatcher.tick()
      expect(h.launches).toEqual([leaf])
      expect(await admissions(h, leaf)).toBe(1)
      const launched = await types(h, leaf)
      expect(launched.slice(launched.indexOf('slot.admitted'))).not.toContain('execution.started')
      h.clock.advance(15 * 60_000)
      const fresh = harness({
        toml: VERIFY_TOML,
        clock: h.clock,
        store: h.store,
        tickets: [readyTicket('T-next')],
        onLaunch: claimOnLaunch,
      })
      await fresh.dispatcher.tick()
      expect(await buildFor(fresh, 'T-next')).toBeUndefined()
      expect(fresh.launches).toEqual([leaf])
      expect(await admissions(fresh, leaf)).toBe(1)
      expect(await slotWait(fresh, leaf)).toBeUndefined()
    })

    // #1348: a question does not stop work Autobuild started, so the build
    // keeps the slot that work holds, through its answer.
    const STAGE_TOML = [
      '[commands]',
      'run = "true"',
      '[verify]',
      'steps = [["unit", "docs", "types"]]',
      ...['unit', 'docs', 'types'].flatMap((step) => [
        `[verify.${step}]`,
        'kind = "check"',
        'command = "run"',
      ]),
    ].join('\n')
    const executionStarted = (h: Harness, slug: string, instance: string) =>
      h.store.append(slug, {
        actor: DISPATCHER,
        type: 'execution.started',
        payload: { provider: 'fake', workspaceRef: `/ws/ab/${slug}`, instance },
      })
    const executionEnded = (h: Harness, slug: string, instance: string) =>
      h.store.append(slug, {
        actor: DISPATCHER,
        type: 'execution.ended',
        payload: { instance, workspaceRef: `/ws/ab/${slug}`, outcome: 'completed' },
      })
    /** A leaf mid-verification on a working runner, with one stage member's
     * question open while its siblings run. */
    async function verifyingWithQuestion(h: Harness, slug: string): Promise<void> {
      await ticketed(h, slug)
      await seedLoopsApproved(h, slug)
      await h.store.claimLease(slug, `runner-${slug}`, 600_000)
      await executionStarted(h, slug, 'i1')
      for (const step of ['unit', 'docs', 'types'])
        await h.store.append(slug, {
          actor: KERNEL,
          type: 'verify.started',
          payload: { step, attempt: 1 },
        })
      await h.store.append(slug, {
        actor: KERNEL,
        type: 'session.started',
        payload: {
          session: 's_types',
          role: 'verify',
          runner: 'scripted',
          phase: 'verify:types',
          round: 1,
        },
      })
      await h.store.append(slug, {
        actor: agentActor('verify:types', 's_types'),
        type: 'escalation.raised',
        payload: {
          id: `esc-${slug}`,
          phase: 'verify:types',
          round: 1,
          source: 'agent',
          question: 'which fixture?',
        },
      })
    }
    const answerQuestion = (h: Harness, slug: string) =>
      h.store.append(slug, {
        actor: humanActor('operator'),
        type: 'escalation.answered',
        payload: { id: `esc-${slug}`, answer: 'the old one', resolution: 'guidance' },
      })

    test('a parallel verify question keeps the slot through a replacement runner and the answer (#1348)', async () => {
      const h = harness({ toml: STAGE_TOML, onLaunch: claimOnLaunch })
      const leaf = 'a-verifying'
      await verifyingWithQuestion(h, leaf)
      h.tickets.add(readyTicket('T-next'))
      const held = async () => {
        await h.dispatcher.tick()
        expect(await reportedSlot(h, leaf)).toEqual({ state: 'held' })
        expect(await slotWait(h, leaf)).toBeUndefined()
        expect(await buildFor(h, 'T-next')).toBeUndefined()
      }
      await held()
      // The runner dies with the siblings unfinished: the relaunch is a
      // holding launch, recorded once.
      await executionEnded(h, leaf, 'i1')
      await h.store.releaseLease(leaf, `runner-${leaf}`)
      h.clock.advance(60_000)
      await held()
      expect(h.launches).toEqual([leaf])
      expect(await admissions(h, leaf)).toBe(1)
      await executionStarted(h, leaf, 'i2')
      for (const step of ['unit', 'docs'])
        await h.store.append(leaf, {
          actor: KERNEL,
          type: 'verify.completed',
          payload: { step, attempt: 1, pass: true },
        })
      await held()
      await answerQuestion(h, leaf)
      await held()
      expect(await admissions(h, leaf)).toBe(1)
      // Answered while carried, it was never released: its next launch is a
      // holding one, recorded once like every real launch.
      await executionEnded(h, leaf, 'i2')
      await h.store.releaseLease(leaf, `runner-${leaf}`)
      await held()
      expect(h.launches).toEqual([leaf, leaf])
      expect(await admissions(h, leaf)).toBe(2)
    })

    test('a restarted dispatcher re-attempting a running build records no launch', async () => {
      const h = harness({ toml: VERIFY_TOML, onLaunch: claimOnLaunch })
      const leaf = 'a-running'
      await ticketed(h, leaf)
      await h.store.claimLease(leaf, `runner-${leaf}`, 600_000)
      await executionStarted(h, leaf, 'i1')
      await h.dispatcher.tick({ resumeCurrent: true })
      expect(await admissions(h, leaf)).toBe(0)
      // So a question it stops on later releases the slot.
      await h.store.append(leaf, {
        actor: KERNEL,
        type: 'escalation.raised',
        payload: { id: 'esc', phase: 'implement', source: 'stall', question: 'why?' },
      })
      await executionEnded(h, leaf, 'i1')
      expect(await reportedSlot(h, leaf)).toEqual({ state: 'none' })
    })

    test('an acknowledgement launch records nothing and takes no slot', async () => {
      const h = harness({ toml: VERIFY_TOML, onLaunch: claimOnLaunch })
      const leaf = 'a-blocked'
      await ticketed(h, leaf)
      await firstRunEnded(h, leaf)
      await h.store.append(leaf, {
        actor: KERNEL,
        type: 'escalation.raised',
        payload: { id: 'esc', phase: 'implement', source: 'stall', question: 'why?' },
      })
      await h.store.append(leaf, {
        actor: humanActor('operator'),
        type: 'build.pause-requested',
        payload: {},
      })
      h.tickets.add(readyTicket('T-next'))
      await h.dispatcher.tick()
      expect(h.launches).toContain(leaf)
      expect(await admissions(h, leaf)).toBe(0)
      expect(await buildFor(h, 'T-next')).toBeDefined()
    })

    test('a build answered while its runner works keeps idle ticks bounded (#1348)', async () => {
      const { runnerRetainedSlotReadBudget } = await import('../testing/reduced-read-budget')
      let calls = 0
      const h = harness({
        toml: `capacity = 2\n${STAGE_TOML}`,
        onLaunch: claimOnLaunch,
        wrapTickets: (source) => {
          const listReady = source.listReady.bind(source)
          source.listReady = async (...args: Parameters<typeof listReady>) => {
            calls++
            return listReady(...args)
          }
          return source
        },
      })
      const leaf = 'a-retained'
      await verifyingWithQuestion(h, leaf)
      await answerQuestion(h, leaf)
      await busyBuild(h, 'b-busy')
      await runnerRetainedSlotReadBudget({
        store: h.store as MemoryBuildStore,
        slug: leaf,
        tick: () => h.dispatcher.tick(),
        listed: () => calls,
        launched: () => h.launches.length,
        advance: () => h.clock.advance(5_000),
        advanceDue: () => h.clock.advance(60_000),
        held: async () => (await reportedSlot(h, leaf))?.state === 'held',
      })
      expect(await admissions(h, leaf)).toBe(0)
    }, 120_000)

    // Five tiers: manual starts, urgent parked work, urgent claims (urgent
    // starts first), normal parked work, normal claims (normal starts first).
    describe('operator start requests', () => {
      const requestStart = (h: Harness, id: string, priority?: StartTier) =>
        requestTicketStart({
          store: h.store,
          repo: REPO,
          source: h.tickets,
          id,
          user: 'operator',
          ...(priority !== undefined ? { priority } : {}),
        })
      const builtPriority = async (h: Harness, slug: string) =>
        (await readBuildFacts(h.store, slug)).value.state.priority
      const pending = async (h: Harness) =>
        Object.values((await readRepositoryFacts(h.store, REPO, true)).value.ticketStarts.pending)

      for (const [parkedPriority, startPriority, startWins] of [
        ['urgent', 'manual', true],
        ['urgent', 'urgent', false],
        ['normal', 'urgent', true],
        ['normal', 'normal', false],
      ] as const)
        test(`${parkedPriority} parked work and a ${startPriority} start: ${startWins ? 'the start' : 'the parked build'} takes the slot`, async () => {
          const h = harness({ toml: VERIFY_TOML, onLaunch: claimOnLaunch })
          const parked = await conflictedParked(h, 'a-parked', 2)
          if (parkedPriority === 'urgent') await setPriority(h, parked, 'urgent')
          h.tickets.add(readyTicket('S1'))
          await requestStart(h, 'S1', startPriority)
          await h.dispatcher.tick({ acceptNewWork: false })
          const started = await buildFor(h, 'S1')
          if (startWins) {
            expect(started).toBeDefined()
            expect(h.launches).toEqual([started!])
            expect(await slotWait(h, parked)).toBe('reconcile')
            // Only an explicit urgent start makes the build urgent.
            expect(await builtPriority(h, started!)).toBe(
              startPriority === 'urgent' ? 'urgent' : undefined,
            )
          } else {
            expect(started).toBeUndefined()
            expect(h.launches).toEqual([parked])
            expect(await pending(h)).toMatchObject([{ priority: startPriority }])
          }
          expect(await failures(h, parked)).toEqual([])
        })

      for (const [startPriority, startWins] of [
        ['manual', true],
        ['urgent', true],
        ['normal', false],
      ] as const)
        test(`intake on, an urgent ready ticket and a ${startPriority} start: ${startWins ? 'the start' : 'the urgent ticket'} is claimed`, async () => {
          const h = harness({ toml: VERIFY_TOML, onLaunch: claimOnLaunch })
          h.tickets.add(readyTicket('U1', { priority: 'urgent' }))
          h.tickets.add(readyTicket('S1'))
          await requestStart(h, 'S1', startPriority)
          await h.dispatcher.tick()
          const started = await buildFor(h, 'S1')
          const urgent = await buildFor(h, 'U1')
          expect((await h.store.listBuilds()).length).toBe(1)
          if (startWins) {
            expect(urgent).toBeUndefined()
            expect(await builtPriority(h, started!)).toBe(
              startPriority === 'urgent' ? 'urgent' : undefined,
            )
            return
          }
          expect(started).toBeUndefined()
          expect(await builtPriority(h, urgent!)).toBe('urgent')
          expect(await pending(h)).toMatchObject([{ priority: 'normal' }])
          // The freed slot goes to the normal start ahead of ready order.
          await finish(h, urgent!)
          h.tickets.add(readyTicket('N1'))
          h.clock.advance(60_000)
          await h.dispatcher.tick()
          expect(await buildFor(h, 'S1')).toBeDefined()
          expect(await buildFor(h, 'N1')).toBeUndefined()
        })

      test('intake on, a normal ready ticket waits behind a normal start', async () => {
        const h = harness({ toml: VERIFY_TOML, onLaunch: claimOnLaunch })
        h.tickets.add(readyTicket('N1'))
        h.tickets.add(readyTicket('S1'))
        await requestStart(h, 'S1', 'normal')
        await h.dispatcher.tick()
        expect(await buildFor(h, 'S1')).toBeDefined()
        expect(await buildFor(h, 'N1')).toBeUndefined()
        expect(await pending(h)).toEqual([])
      })

      test('two free slots: a manual and an urgent start both start in one tick', async () => {
        const h = harness({ toml: `capacity = 2\n${VERIFY_TOML}`, onLaunch: claimOnLaunch })
        h.tickets.add(readyTicket('S1'))
        h.tickets.add(readyTicket('S2'))
        await requestStart(h, 'S1', 'manual')
        await requestStart(h, 'S2', 'urgent')
        await h.dispatcher.tick({ acceptNewWork: false })
        expect(await buildFor(h, 'S1')).toBeDefined()
        expect(await buildFor(h, 'S2')).toBeDefined()
        expect(await pending(h)).toEqual([])
      })

      test('a re-request with another priority keeps the request and moves its tier', async () => {
        const h = harness({ toml: VERIFY_TOML, onLaunch: claimOnLaunch })
        const parked = await conflictedParked(h, 'a-parked', 2)
        const busy = await busyBuild(h, 'b-busy')
        h.tickets.add(readyTicket('S1'))
        const first = await requestStart(h, 'S1', 'normal')
        await h.dispatcher.tick({ acceptNewWork: false })
        expect(h.launches).toEqual([])
        const second = await requestStart(h, 'S1', 'urgent')
        expect(second).toMatchObject({ updated: true, request: first.request })
        expect(await pending(h)).toMatchObject([{ seq: first.request, priority: 'urgent' }])
        await finish(h, busy)
        h.clock.advance(60_000)
        await h.dispatcher.tick({ acceptNewWork: false })
        const started = await buildFor(h, 'S1')
        expect(h.launches).toEqual([started!])
        expect(await slotWait(h, parked)).toBe('reconcile')
        expect(await builtPriority(h, started!)).toBe('urgent')
      })

      const level = async (h: Harness, ticket: string) => {
        const slug = await buildFor(h, ticket)
        return slug === undefined
          ? undefined
          : buildPriority((await readBuildFacts(h.store, slug)).value.state)
      }

      test('a high or low start takes its slot through an ordinary tick and sets the level', async () => {
        const h = harness({ toml: `capacity = 2\n${VERIFY_TOML}`, onLaunch: claimOnLaunch })
        h.tickets.add(readyTicket('S1'))
        h.tickets.add(readyTicket('S2'))
        await requestStart(h, 'S1', 'high')
        await requestStart(h, 'S2', 'low')
        expect(await pending(h)).toMatchObject([
          { priority: 'normal', level: 'high' },
          { priority: 'normal', level: 'low' },
        ])
        await h.dispatcher.tick()
        expect(await level(h, 'S1')).toBe('high')
        expect(await level(h, 'S2')).toBe('low')
        expect(await pending(h)).toEqual([])
      })

      test("a manual start takes its ticket's level; an explicit normal start of an urgent ticket is normal", async () => {
        const h = harness({ toml: `capacity = 2\n${VERIFY_TOML}`, onLaunch: claimOnLaunch })
        h.tickets.add(readyTicket('S1', { priority: 'high' }))
        h.tickets.add(readyTicket('S2', { priority: 'urgent' }))
        await requestStart(h, 'S1', 'manual')
        await requestStart(h, 'S2', 'normal')
        await h.dispatcher.tick({ acceptNewWork: false })
        expect(await level(h, 'S1')).toBe('high')
        expect(await level(h, 'S2')).toBe('normal')
      })

      test('free slots: each level claims its start requests, oldest first, before its ready tickets', async () => {
        const h = harness({ toml: `capacity = 8\n${VERIFY_TOML}`, onLaunch: claimOnLaunch })
        // Listed low first, so the source's order alone would invert every level.
        h.tickets.add(readyTicket('L1', { priority: 'low' }))
        h.tickets.add(readyTicket('SL'))
        h.tickets.add(readyTicket('N1'))
        h.tickets.add(readyTicket('SN'))
        h.tickets.add(readyTicket('H1', { priority: 'high' }))
        h.tickets.add(readyTicket('SH2'))
        h.tickets.add(readyTicket('SH1'))
        h.tickets.add(readyTicket('U1', { priority: 'urgent' }))
        for (const [id, tier] of [
          ['SH1', 'high'],
          ['SH2', 'high'],
          ['SN', 'normal'],
          ['SL', 'low'],
        ] as const)
          await requestStart(h, id, tier)
        await h.dispatcher.tick()
        expect(h.tickets.claims).toEqual(['U1', 'SH1', 'SH2', 'H1', 'SN', 'N1', 'SL', 'L1'])
        expect(await level(h, 'SH2')).toBe('high')
        expect(await level(h, 'SL')).toBe('low')
        expect(await pending(h)).toEqual([])
      })

      test('two free slots: a high start is claimed before an earlier-listed high ticket', async () => {
        const h = harness({ toml: `capacity = 2\n${VERIFY_TOML}`, onLaunch: claimOnLaunch })
        h.tickets.add(readyTicket('H1', { priority: 'high' }))
        h.tickets.add(readyTicket('S1'))
        await requestStart(h, 'S1', 'high')
        await h.dispatcher.tick()
        expect(h.tickets.claims).toEqual(['S1', 'H1'])
      })

      test('one slot: urgent claims, then a high start, then high ready tickets', async () => {
        const h = harness({ toml: VERIFY_TOML, onLaunch: claimOnLaunch })
        h.tickets.add(readyTicket('U1', { priority: 'urgent' }))
        h.tickets.add(readyTicket('H1', { priority: 'high' }))
        h.tickets.add(readyTicket('S1'))
        await requestStart(h, 'S1', 'high')
        await h.dispatcher.tick()
        expect((await h.store.listBuilds()).map((record) => record.ticket?.id)).toEqual(['U1'])
        await finish(h, (await buildFor(h, 'U1'))!)
        h.clock.advance(60_000)
        await h.dispatcher.tick()
        expect(await level(h, 'S1')).toBe('high')
        expect(await buildFor(h, 'H1')).toBeUndefined()
      })

      test('one slot: a low start waits for a normal ready ticket and normal parked work', async () => {
        const h = harness({ toml: VERIFY_TOML, onLaunch: claimOnLaunch })
        const parked = await conflictedParked(h, 'a-parked', 2)
        h.tickets.add(readyTicket('N1'))
        h.tickets.add(readyTicket('S1'))
        await requestStart(h, 'S1', 'low')
        await h.dispatcher.tick()
        // The normal parked build goes first, then the normal claim, then the start.
        expect(h.launches).toEqual([parked])
        await finish(h, parked)
        h.clock.advance(60_000)
        await h.dispatcher.tick()
        expect(await buildFor(h, 'N1')).toBeDefined()
        expect(await buildFor(h, 'S1')).toBeUndefined()
        await finish(h, (await buildFor(h, 'N1'))!)
        h.clock.advance(60_000)
        await h.dispatcher.tick()
        expect(await level(h, 'S1')).toBe('low')
      })

      test('one slot: a high start goes ahead of a deferred normal parked build', async () => {
        const h = harness({ toml: VERIFY_TOML, onLaunch: claimOnLaunch })
        const parked = await conflictedParked(h, 'a-parked', 2)
        h.tickets.add(readyTicket('S1'))
        await requestStart(h, 'S1', 'high')
        await h.dispatcher.tick()
        const started = await buildFor(h, 'S1')
        expect(h.launches).toEqual([started!])
        expect(await slotWait(h, parked)).toBe('reconcile')
      })
    })

    describe('four priority levels', () => {
      const requestStart = (h: Harness, id: string, priority: StartTier) =>
        requestTicketStart({
          store: h.store,
          repo: REPO,
          source: h.tickets,
          id,
          user: 'operator',
          priority,
        })
      const withoutCapability = (source: FakeTicketSource) =>
        new Proxy(source, {
          get: (target, key, receiver) =>
            key === 'priority' ? false : Reflect.get(target, key, receiver),
        })

      test('one free slot goes to each tier in admission order', async () => {
        const h = harness({ toml: VERIFY_TOML, onLaunch: claimOnLaunch })
        const parked: Record<string, string> = {}
        for (const [index, priority] of (['urgent', 'high', 'normal', 'low'] as const).entries()) {
          parked[priority] = await conflictedParked(h, `p-${priority}`, index + 2)
          if (priority !== 'normal') await setPriority(h, parked[priority], priority)
        }
        h.tickets.add(readyTicket('L1', { priority: 'low' }))
        h.tickets.add(readyTicket('N1'))
        h.tickets.add(readyTicket('H1', { priority: 'high' }))
        h.tickets.add(readyTicket('U1', { priority: 'urgent' }))
        h.tickets.add(readyTicket('M1', { priority: 'low' }))
        await requestStart(h, 'M1', 'manual')
        const order: string[] = []
        for (let step = 0; step < 9; step++) {
          const before = h.launches.length
          h.clock.advance(60_000)
          await h.dispatcher.tick()
          const admitted = h.launches.slice(before)
          expect(admitted).toHaveLength(1)
          const record = await h.store.getBuild(admitted[0]!)
          order.push(record!.slug.startsWith('p-') ? record!.slug : record!.ticket!.id)
          await finish(h, admitted[0]!)
        }
        expect(order).toEqual([
          'M1',
          'p-urgent',
          'U1',
          'p-high',
          'H1',
          'p-normal',
          'N1',
          'p-low',
          'L1',
        ])
      })

      for (const capability of [true, false])
        test(`a low reconcile waits while a gate-passing normal ticket is ready${capability ? '' : ' on a source without priority'}`, async () => {
          const h = harness({
            toml: VERIFY_TOML,
            onLaunch: claimOnLaunch,
            ...(capability ? {} : { wrapTickets: withoutCapability }),
          })
          const parked = await conflictedParked(h, 'a-low', 2)
          await setPriority(h, parked, 'low')
          h.tickets.add(readyTicket('N1'))
          await h.dispatcher.tick()
          const claimed = await buildFor(h, 'N1')
          expect(h.launches).toEqual([claimed!])
          expect(await slotWait(h, parked)).toBe('reconcile')
          await finish(h, claimed!)
          h.clock.advance(60_000)
          await h.dispatcher.tick()
          expect(h.launches).toEqual([claimed!, parked])
        })

      test('a dependency-blocked high ticket reserves nothing for lower parked work', async () => {
        const h = harness({ toml: VERIFY_TOML, onLaunch: claimOnLaunch })
        const parked = await conflictedParked(h, 'a-low', 2)
        await setPriority(h, parked, 'low')
        h.tickets.add(readyTicket('H1', { priority: 'high', blockedBy: ['B1'] }))
        h.tickets.add(readyTicket('B1', { state: 'Triage' }))
        const report = await h.dispatcher.tick()
        expect(report.dependencyBlocked).toBe(1)
        expect(h.launches).toEqual([parked])
        expect(await latestScan(h)).not.toHaveProperty('highWaiting')
      })

      test('a saturated high ticket is recorded as demand only while lower work waits', async () => {
        const h = harness({ toml: VERIFY_TOML, onLaunch: claimOnLaunch })
        const busy = await busyBuild(h, 'c-busy')
        h.tickets.add(readyTicket('H1', { priority: 'high' }))
        await h.dispatcher.tick()
        expect(await latestScan(h)).not.toHaveProperty('highWaiting')
        await conflictedParked(h, 'a-normal', 2)
        h.clock.advance(60_000)
        await h.dispatcher.tick()
        expect((await latestScan(h))?.highWaiting).toBe(1)
        expect(h.launches).toEqual([])
        await finish(h, busy)
      })

      // A tick reads eight late-tier start requests (SPEC §12). Nine high
      // requests leave R9 unread: a barrier at high for that tick, whichever
      // stage would admit the subject. Slots are free for everything.
      describe('an unread high start request holds back lower-level admission', () => {
        type Kind = 'claim' | 'leaf' | 'node' | 'proposer'
        const requests = Array.from({ length: 9 }, (_, i) => `R${i + 1}`)
        const read = requests.slice(0, 8)
        /** A node with an accepted objective at `level`: with no baseline it
         * waits to measure one, with one it waits to propose. */
        const optimizationNode = async (h: Harness, level: TicketPriority, baseline: boolean) => {
          const slug = 'subject'
          h.forge.seedBranch(`ab-node/${slug}`, BASE_SHA)
          await h.store.createBuild({ slug, repo: REPO, branch: `ab-node/${slug}` })
          await h.store.append(slug, {
            actor: DISPATCHER,
            type: 'build.created',
            payload: {
              ticket: { source: 'fake', id: 'NODE' },
              repo: REPO,
              baseBranch: 'main',
              kind: 'node',
              ...createdPriorityFields(level),
            },
          })
          await h.store.append(slug, {
            actor: DISPATCHER,
            type: 'optimization.objective-accepted',
            payload: {
              objective: commandObjective(),
              revision: 1,
              harnessPin: BASE_SHA,
              specRev: 0,
            },
          })
          await h.store.append(slug, {
            actor: DISPATCHER,
            type: 'node.opened',
            payload: { sha: BASE_SHA },
          })
          if (baseline)
            await h.store.append(slug, {
              actor: KERNEL,
              type: 'optimization.baseline-measured',
              payload: {
                revision: 1,
                head: BASE_SHA,
                harnessPin: BASE_SHA,
                samples: 5,
                median: 50,
                spread: 1,
              },
            })
          return slug
        }
        /** The subject of one kind at `level`; returns what its launch records. */
        const seed = async (h: Harness, kind: Kind, level: TicketPriority): Promise<string> => {
          if (kind === 'claim') {
            h.tickets.add(readyTicket('S', { priority: level }))
            return 'S'
          }
          if (kind !== 'leaf') return optimizationNode(h, level, kind === 'proposer')
          const slug = await conflictedParked(h, 'subject', 2)
          if (level !== 'normal') await setPriority(h, slug, level)
          return slug
        }
        // Relative to the barrier, urgent is higher, high the same level and
        // normal lower. Each row: the first launches of tick 1 and of tick 2.
        // A claim at high waits behind R9; waiting work at high keeps its
        // place ahead of high claims; nothing at normal is admitted. Waiting
        // work launches as it is admitted, claims once the tick has claimed.
        const rows: [Kind, TicketPriority, string[], string[]][] = []
        for (const kind of ['claim', 'leaf', 'node', 'proposer'] as const) {
          const waiting = kind !== 'claim'
          rows.push([kind, 'urgent', ['S', ...read], ['R9']])
          rows.push([kind, 'high', waiting ? ['S', ...read] : read, waiting ? ['R9'] : ['R9', 'S']])
          rows.push([kind, 'normal', read, waiting ? ['S', 'R9'] : ['R9', 'S']])
        }
        for (const [kind, level, tick1, tick2] of rows)
          test(`a ${level} ${kind}: ${tick1.join(' ')} | ${tick2.join(' ')}`, async () => {
            const gets: string[] = []
            const h = harness({
              toml: `capacity = 16\n${VERIFY_TOML}`,
              onLaunch: claimOnLaunch,
              wrapTickets: (source) => {
                const get = source.get.bind(source)
                source.get = async (id) => {
                  gets.push(id)
                  return get(id)
                }
                return source
              },
            })
            for (const id of requests) {
              h.tickets.add(readyTicket(id))
              await requestStart(h, id, 'high')
            }
            const subject = await seed(h, kind, level)
            const seen = new Set<string>()
            const tick = async () => {
              gets.length = 0
              const from = h.launches.length
              await h.dispatcher.tick()
              const admitted: string[] = []
              for (const slug of h.launches.slice(from)) {
                if (seen.has(slug)) continue
                seen.add(slug)
                admitted.push(slug === subject ? 'S' : (await h.store.getBuild(slug))!.ticket!.id)
              }
              return { admitted, requestGets: gets.filter((id) => requests.includes(id)) }
            }
            // One read per request the allowance covers; R9 is never read.
            expect(await tick()).toEqual({ admitted: tick1, requestGets: read })
            h.clock.advance(60_000)
            const next = await tick()
            expect(next.admitted).toEqual(tick2)
            expect(next.requestGets.filter((id) => id === 'R9')).toEqual(['R9'])
          })
      })
    })
  })
})

// ── Ticket waits (SPEC §11 "Ticket waits") ───────────────────────────────────

describe('dispatcher — ticket waits', () => {
  const WAITER = 'waits-on-b'

  function waitHarness(tickets: Ticket[] = [], toml = 'capacity = 1\n') {
    return harness({
      toml,
      tickets: [
        readyTicket('A', { state: 'In Progress' }),
        readyTicket('B', { state: 'Backlog' }),
        readyTicket('DONE', { state: 'Done' }),
        ...tickets,
      ],
    })
  }

  /** A running leaf whose plan session declared a wait and ended. */
  async function seedWaiter(h: Harness, tickets = ['B']): Promise<void> {
    await seedBuild(h, { slug: WAITER, ticketId: 'A' })
    await h.store.append(WAITER, {
      actor: KERNEL,
      type: 'plan.started',
      payload: { round: 1 },
    })
    await h.store.append(WAITER, {
      actor: KERNEL,
      type: 'session.started',
      payload: { session: 's_plan', role: 'plan', runner: 'scripted', phase: 'plan', round: 1 },
    })
    await h.store.append(WAITER, {
      actor: agentActor('plan', 's_plan'),
      type: 'wait.requested',
      payload: { id: 'wait_1', phase: 'plan', round: 1, tickets, reason: 'needs the B schema' },
    })
    await h.store.append(WAITER, {
      actor: KERNEL,
      type: 'session.ended',
      payload: {
        session: 's_plan',
        outcome: 'reclaimed',
        reclaimedBy: { instance: 'old', resumedFromSeq: 0 },
      },
    })
    // Its runner stops on the declaration.
    await firstRunEnded(h, WAITER)
  }

  const waitEvents = async (h: Harness) =>
    (await h.store.getEvents(WAITER)).filter((event) => event.type.startsWith('wait.'))

  test('acceptance adds the blockers, enters the wait and frees the slot in the same tick', async () => {
    const h = waitHarness([readyTicket('C')])
    await seedWaiter(h)
    const report = await h.dispatcher.tick()
    const entered = (await waitEvents(h)).find((event) => event.type === 'wait.entered')
    expect(entered?.payload).toMatchObject({
      id: 'wait_1',
      escalation: expect.stringMatching(/^esc_/),
      tickets: [{ source: 'fake', id: 'B' }],
      reason: 'needs the B schema',
      question: expect.stringContaining('Waiting on B to complete: needs the B schema.'),
    })
    expect((await h.tickets.get('A'))?.blockedBy).toEqual(['B'])
    // Capacity 1: the waiting leaf holds no slot, so C is claimed at once.
    expect(report.dispatched).toBe(1)
    expect(h.tickets.claims).toEqual(['C'])
    expect(h.launches).not.toContain(WAITER)
    const state = (await readBuildFacts(h.store, WAITER)).value.state
    expect(state.status).toBe('blocked')
    expect(state.openEscalations.map((escalation) => escalation.id)).toEqual([
      (entered!.payload as { escalation: string }).escalation,
    ])
  })

  for (const [name, tickets, cause, offending] of [
    ['an unknown ticket', ['B', 'NOPE'], 'unknown-ticket', ['NOPE']],
    ['a completed ticket', ['B', 'DONE'], 'completed', ['DONE']],
    ['the build’s own ticket', ['A'], 'own-ticket', ['A']],
  ] as const) {
    test(`${name} is refused with nothing written to the ticket`, async () => {
      const h = waitHarness()
      await seedWaiter(h, [...tickets])
      await h.dispatcher.tick()
      const events = await waitEvents(h)
      expect(events.map((event) => event.type)).toEqual(['wait.requested', 'wait.refused'])
      expect(events[1]?.payload).toMatchObject({ id: 'wait_1', cause, tickets: offending })
      if (cause === 'completed')
        expect(events[1]?.payload).toMatchObject({
          message: 'already completed: DONE; continue without waiting on them',
        })
      expect((await h.tickets.get('A'))?.blockedBy).toBeUndefined()
      expect(h.tickets.blockerAdds).toEqual([])
      expect((await readBuildFacts(h.store, WAITER)).value.state.status).toBe('running')
    })
  }

  /** An implement session whose wait awaits the remote publication of its commits. */
  async function seedPublishingWaiter(h: Harness, slug = WAITER, ticketId = 'A') {
    await seedBuild(h, { slug, ticketId })
    const actor = agentActor('implement', `s_${slug}`)
    const publication = { branch: `ab/${slug}`, base: 'a'.repeat(40), sha: 'b'.repeat(40) }
    const request = await h.store.append(slug, {
      actor,
      type: 'publication.requested',
      payload: { operation: 'wait', id: `wait_${slug}`, ...publication },
    })
    await h.store.append(slug, {
      actor,
      type: 'wait.requested',
      payload: {
        id: `wait_${slug}`,
        phase: 'implement',
        round: 1,
        tickets: ['B'],
        reason: 'needs the B schema',
        publication: { ...publication, settlement: 'requested' },
      },
    })
    return { request, publication }
  }

  test('a wait is entered only after its commits are published; a lost publication refuses it', async () => {
    const reads: string[] = []
    const make = () =>
      harness({
        toml: 'capacity = 1\n',
        tickets: [
          readyTicket('A', { state: 'In Progress' }),
          readyTicket('B', { state: 'Backlog' }),
        ],
        wrapTickets(source) {
          const get = source.get.bind(source)
          source.get = async (id) => {
            reads.push(id)
            return get(id)
          }
          return source
        },
      })
    const h = make()
    const { publication } = await seedPublishingWaiter(h)
    await h.dispatcher.tick()
    expect((await waitEvents(h)).map((event) => event.type)).toEqual(['wait.requested'])
    expect(reads).not.toContain('B')
    const fresh = () =>
      harness({
        store: h.store,
        clock: h.clock,
        forge: h.forge,
        workspaceProvider: h.workspaces,
        wrapTickets: () => h.tickets,
        toml: 'capacity = 1\n',
      }).dispatcher
    await fresh().tick({ acceptNewWork: false })
    expect((await waitEvents(h)).map((event) => event.type)).toEqual(['wait.requested'])
    expect(reads).not.toContain('B')
    await h.store.append(WAITER, {
      actor: DISPATCHER,
      type: 'wait.published',
      payload: { id: `wait_${WAITER}`, sha: publication.sha },
    })
    await fresh().tick({ acceptNewWork: false })
    expect((await waitEvents(h)).map((event) => event.type)).toEqual([
      'wait.requested',
      'wait.published',
      'wait.entered',
    ])

    const lost = make()
    const seeded = await seedPublishingWaiter(lost, 'waits-lost')
    await lost.store.append('waits-lost', {
      actor: DISPATCHER,
      type: 'publication.lost',
      payload: {
        request: seeded.request.seq,
        operation: 'wait',
        branch: seeded.publication.branch,
        sha: seeded.publication.sha,
        reason: 'workspace released with the publication uncompleted',
      },
    })
    await lost.dispatcher.tick()
    const refused = (await lost.store.getEvents('waits-lost')).find(
      (event) => event.type === 'wait.refused',
    )
    expect(refused?.payload).toMatchObject({ cause: 'publication-lost', tickets: ['B'] })
    expect((await lost.tickets.get('A'))?.blockedBy).toBeUndefined()
    // The refusal routes back to implement as its guidance.
    const { state } = (await readBuildFacts(lost.store, 'waits-lost')).value
    expect(waitGuidance(state)).toEqual([
      expect.objectContaining({ id: 'wait_waits-lost', phase: 'implement' }),
    ])
  })

  test('a retry after a lost append does not duplicate blockers', async () => {
    const h = waitHarness()
    await seedWaiter(h)
    await h.tickets.addBlocker('A', 'B')
    const adds = h.tickets.blockerAdds.length
    await h.dispatcher.tick()
    expect(h.tickets.blockerAdds).toHaveLength(adds)
    expect((await h.tickets.get('A'))?.blockedBy).toEqual(['B'])
    expect((await waitEvents(h)).map((event) => event.type)).toContain('wait.entered')
  })

  test('a ticket-source failure writes nothing, reports a diagnostic and retries', async () => {
    let failing = true
    const h = harness({
      toml: 'capacity = 1\n',
      tickets: [readyTicket('A', { state: 'In Progress' }), readyTicket('B', { state: 'Backlog' })],
      wrapTickets(source) {
        const get = source.get.bind(source)
        source.get = async (id) => {
          if (failing && id === 'B') throw new Error('source offline')
          return get(id)
        }
        return source
      },
    })
    const fresh = () =>
      harness({
        store: h.store,
        clock: h.clock,
        forge: h.forge,
        workspaceProvider: h.workspaces,
        wrapTickets: () => h.tickets,
        toml: 'capacity = 1\n',
      }).dispatcher
    await seedWaiter(h)
    await h.store.claimLease(WAITER, 'still-running', 365 * 24 * 3_600_000)
    const report = await h.dispatcher.tick()
    expect(report.janitorDiagnostics).toContainEqual(
      expect.stringContaining(`build ${WAITER}: ticket wait wait_1 not checked — source offline`),
    )
    expect((await waitEvents(h)).map((event) => event.type)).toEqual(['wait.requested'])
    // No new wake: the request must remain owed despite a healthy lease
    // and janitor watermark advancement, even in a fresh process.
    await fresh().tick({ acceptNewWork: false })
    expect((await waitEvents(h)).map((event) => event.type)).toEqual(['wait.requested'])
    failing = false
    await fresh().tick({ acceptNewWork: false })
    expect((await waitEvents(h)).map((event) => event.type)).toEqual([
      'wait.requested',
      'wait.entered',
    ])
  })

  /** Enter the seeded wait and return its escalation id. */
  async function enterWait(h: Harness, tickets = ['B']): Promise<string> {
    await seedWaiter(h, tickets)
    await h.dispatcher.tick()
    const entered = (await waitEvents(h)).find((event) => event.type === 'wait.entered')
    expect(entered).toBeDefined()
    return (entered!.payload as { escalation: string }).escalation
  }

  const unresolvableRaises = async (h: Harness) =>
    (await h.store.getEvents(WAITER)).filter(
      (event) =>
        event.type === 'escalation.raised' &&
        (event.payload as { policyCause?: string }).policyCause === 'wait-unresolvable',
    )

  test('every waited ticket completing ends the wait within one tick, ahead of normal claims', async () => {
    const h = waitHarness()
    await enterWait(h)
    await h.tickets.transition('B', 'Done')
    h.tickets.add(readyTicket('D'))
    h.clock.advance(10_000)
    await h.dispatcher.tick()
    const ended = (await waitEvents(h)).find((event) => event.type === 'wait.ended')
    expect(ended?.actor).toEqual(DISPATCHER)
    expect(ended?.payload).toMatchObject({
      id: 'wait_1',
      cause: 'automatic',
      message: 'all waited tickets completed: B',
    })
    // Capacity 1: the resuming leaf takes the slot ahead of D.
    expect(h.launches).toContain(WAITER)
    expect(h.tickets.claims).not.toContain('D')
    const state = (await readBuildFacts(h.store, WAITER)).value.state
    expect(state.wait?.ended?.cause).toBe('automatic')
    expect(state.openEscalations).toEqual([])
  })

  test('a partially completed wait stays in place', async () => {
    const h = waitHarness([readyTicket('C', { state: 'Backlog' })])
    await enterWait(h, ['B', 'C'])
    await h.tickets.transition('B', 'Done')
    for (let tick = 0; tick < 3; tick++) {
      h.clock.advance(10_000)
      await h.dispatcher.tick()
    }
    expect((await waitEvents(h)).map((event) => event.type)).toEqual([
      'wait.requested',
      'wait.entered',
    ])
    expect(await unresolvableRaises(h)).toEqual([])
    expect((await readBuildFacts(h.store, WAITER)).value.state.status).toBe('blocked')
  })

  for (const [name, settle, why] of [
    [
      'rejected',
      (h: Harness) => h.tickets.transition('B', 'Canceled'),
      'B was rejected (state "Canceled")',
    ],
    [
      'deleted',
      async (h: Harness) => h.tickets.remove('B'),
      'B no longer exists in the fake ticket source',
    ],
  ] as const) {
    test(`a ${name} waited ticket raises one ordinary escalation; its answer resumes the phase`, async () => {
      const h = waitHarness(
        [],
        'capacity = 1\n[tickets]\nsource = "file"\nrejectedState = "Canceled"\n',
      )
      const waitEscalation = await enterWait(h)
      await settle(h)
      h.tickets.add(readyTicket('D'))
      for (let tick = 0; tick < 3; tick++) {
        h.clock.advance(10_000)
        await h.dispatcher.tick()
      }
      const raises = await unresolvableRaises(h)
      expect(raises).toHaveLength(1)
      expect(raises[0]?.actor).toEqual(DISPATCHER)
      expect(raises[0]?.payload).toMatchObject({
        phase: 'plan',
        round: 1,
        source: 'policy',
        refs: ['B'],
        question: expect.stringContaining(why),
      })
      expect((await waitEvents(h)).map((event) => event.type)).not.toContain('wait.ended')
      const state = (await readBuildFacts(h.store, WAITER)).value.state
      expect(state.status).toBe('blocked')
      expect(state.wait?.ended?.cause).toBe('unresolvable')
      expect(state.openEscalations.map((escalation) => escalation.id)).toEqual([
        (raises[0]!.payload as { id: string }).id,
      ])
      expect(state.answeredEscalations.map((escalation) => escalation.id)).toEqual([waitEscalation])
      // The blocked build holds the only slot: D is not claimed.
      expect(h.tickets.claims).not.toContain('D')
      await h.store.append(WAITER, {
        actor: humanActor('aron'),
        type: 'escalation.answered',
        payload: {
          id: (raises[0]!.payload as { id: string }).id,
          answer: 'proceed without B',
          resolution: 'guidance',
        },
      })
      h.clock.advance(10_000)
      await h.dispatcher.tick()
      expect(h.launches).toContain(WAITER)
      expect(await unresolvableRaises(h)).toHaveLength(1)
    })
  }

  test('a dependency-read failure writes nothing, reports once and releases next tick', async () => {
    let failing = false
    const h = harness({
      toml: 'capacity = 1\n',
      tickets: [readyTicket('A', { state: 'In Progress' }), readyTicket('B', { state: 'Backlog' })],
      wrapTickets(source) {
        const states = source.dependencyStates.bind(source)
        source.dependencyStates = async (ids) => {
          if (failing && ids.includes('B')) throw new Error('source offline')
          return states(ids)
        }
        return source
      },
    })
    await enterWait(h)
    failing = true
    await h.tickets.transition('B', 'Done')
    h.clock.advance(10_000)
    const report = await h.dispatcher.tick()
    expect(report.janitorDiagnostics).toContainEqual('ticket waits not checked — source offline')
    expect((await waitEvents(h)).map((event) => event.type)).not.toContain('wait.ended')
    failing = false
    h.clock.advance(10_000)
    await h.dispatcher.tick()
    expect((await waitEvents(h)).at(-1)).toMatchObject({
      type: 'wait.ended',
      payload: { cause: 'automatic' },
    })
  })

  test('two waiting builds share one batched dependency read per tick', async () => {
    const h = waitHarness([
      readyTicket('E', { state: 'In Progress' }),
      readyTicket('C', { state: 'Backlog' }),
    ])
    await seedWaiter(h)
    await seedBuild(h, { slug: 'waits-on-c', ticketId: 'E' })
    await h.store.append('waits-on-c', {
      actor: agentActor('plan', 's_c'),
      type: 'wait.requested',
      payload: { id: 'wait_c', phase: 'plan', round: 1, tickets: ['C', 'B'], reason: 'r' },
    })
    await h.dispatcher.tick()
    const before = h.tickets.dependencyQueries.length
    h.clock.advance(10_000)
    await h.dispatcher.tick()
    const waitQueries = h.tickets.dependencyQueries
      .slice(before)
      .filter((ids) => ids.includes('B') || ids.includes('C'))
    expect(waitQueries).toHaveLength(1)
    expect([...waitQueries[0]!].sort()).toEqual(['B', 'C'])
  })

  /** A leaf whose e2e verifier waited on B, then cleanly restacked onto a
   * moved target when the wait ended: its next decision re-verifies. */
  async function seedResumedVerifyWaiter(h: Harness, slug: string, ticketId: string) {
    await seedBuild(h, { slug, ticketId })
    const append = (write: EventWrite) => h.store.append(slug, write)
    await append({ actor: KERNEL, type: 'plan.started', payload: { round: 1 } })
    await append({
      actor: agentActor('plan', `s_plan_${slug}`),
      type: 'plan.completed',
      payload: { round: 1, artifact: { kind: 'plan', rev: 0 } },
    })
    await append({
      actor: agentActor('plan-review', `s_pr_${slug}`),
      type: 'plan-review.verdict',
      payload: {
        round: 1,
        verdict: 'approve',
        findings: [],
        artifact: { kind: 'plan-review', rev: 0 },
      },
    })
    await append({ actor: KERNEL, type: 'implement.started', payload: { round: 1 } })
    await append({
      actor: agentActor('implement', `s_impl_${slug}`),
      type: 'implement.completed',
      payload: {
        round: 1,
        commits: { base: leafTransaction.oldBase, head: leafTransaction.oldHead },
        artifact: { kind: 'implement-notes', rev: 0 },
      },
    })
    const approved = await append({
      actor: agentActor('code-review', `s_cr_${slug}`),
      type: 'code-review.verdict',
      payload: {
        round: 1,
        verdict: 'approve',
        findings: [],
        artifact: { kind: 'code-review', rev: 0 },
      },
    })
    await append({
      actor: KERNEL,
      type: 'restack.completed',
      payload: { ...leafTransaction, cycle: approved.seq, headSha: 'e'.repeat(40) },
    })
    await append({ actor: KERNEL, type: 'verify.started', payload: { step: 'unit', attempt: 1 } })
    await append({
      actor: KERNEL,
      type: 'verify.completed',
      payload: { step: 'unit', attempt: 1, outcome: 'pass' },
    })
    await append({ actor: KERNEL, type: 'verify.started', payload: { step: 'e2e', attempt: 1 } })
    await append({
      actor: agentActor('verify:e2e', `s_e2e_${slug}`),
      type: 'wait.requested',
      payload: { id: `wait_${slug}`, phase: 'verify:e2e', round: 1, tickets: ['B'], reason: 'r' },
    })
    await append({
      actor: DISPATCHER,
      type: 'wait.entered',
      payload: {
        id: `wait_${slug}`,
        escalation: `esc_${slug}`,
        tickets: [{ source: 'fake', id: 'B' }],
        reason: 'r',
        question: 'Waiting on B to complete: r.',
      },
    })
    const ended = await append({
      actor: humanActor('aron'),
      type: 'wait.ended',
      payload: { id: `wait_${slug}`, cause: 'operator', message: 'B landed' },
    })
    const moved = await append({
      actor: DISPATCHER,
      type: 'target.moved',
      payload: { branch: 'main', sha: 'f'.repeat(40) },
    })
    const tx = {
      ...leafTransaction,
      id: `rs-${slug}`,
      trigger: 'wait-resume' as const,
      cycle: ended.seq,
      observation: moved.seq,
      oldBase: leafTransaction.targetBase,
      oldHead: 'e'.repeat(40),
      targetBase: 'f'.repeat(40),
    }
    await append({ actor: KERNEL, type: 'restack.prepared', payload: tx })
    await append({
      actor: KERNEL,
      type: 'restack.replayed',
      payload: { id: tx.id, conflicted: false },
    })
    await append({
      actor: KERNEL,
      type: 'restack.publish-intended',
      payload: { ...tx, headSha: '9'.repeat(40) },
    })
    return append({
      actor: KERNEL,
      type: 'restack.completed',
      payload: { ...tx, headSha: '9'.repeat(40) },
    })
  }

  test('idle ticks over waiting leaves stay bounded at 100 and 100,000 events', async () => {
    const clock = manualClock()
    const store = new MemoryBuildStore({ clock })
    const source = new FakeTicketSource([
      readyTicket('A', { state: 'In Progress' }),
      readyTicket('E', { state: 'In Progress' }),
      readyTicket('F', { state: 'In Progress' }),
      readyTicket('G', { state: 'In Progress' }),
      readyTicket('H', { state: 'In Progress' }),
      readyTicket('B', { state: 'Backlog' }),
    ])
    let waitCalls = 0
    let releaseBatches = 0
    const get = source.get.bind(source)
    source.get = async (id) => {
      if (id === 'B') waitCalls++
      return get(id)
    }
    const states = source.dependencyStates.bind(source)
    source.dependencyStates = async (ids) => {
      if (ids.includes('B')) releaseBatches++
      else waitCalls++
      return states(ids)
    }
    const addBlocker = source.addBlocker.bind(source)
    source.addBlocker = async (...args) => {
      waitCalls++
      return addBlocker(...args)
    }
    const make = () => harness({ store, clock, toml: 'capacity = 1\n', wrapTickets: () => source })
    const h = make()
    // F holds the only slot with a live runner, so the ended wait keeps waiting.
    await seedBuild(h, { slug: 'busy', ticketId: 'F' })
    await store.claimLease('busy', 'runner-busy', 24 * 60 * 60_000)
    // A third leaf's wait awaits the publication of its commits.
    await seedPublishingWaiter(h, 'waiter-publishing', 'G')
    // A fourth leaf resumed from a verifier wait onto a moved target, and must
    // re-verify; the occupied slot keeps it from launching.
    const resumedAt = (await seedResumedVerifyWaiter(h, 'waiter-resumed', 'H')).seq
    const verifyConfig = parseConfig(
      withReadyState(
        'capacity = 1\n[commands]\ntest = "bun test"\n[verify]\nsteps = ["unit", "e2e"]\n' +
          '[verify.unit]\nkind = "check"\ncommand = "test"\n' +
          '[verify.e2e]\nkind = "agent"\nskill = "ab-verify-e2e"\n',
      ),
    )
    for (const [slug, ticketId] of [
      ['waiter-open', 'A'],
      ['waiter-ended', 'E'],
    ] as const) {
      await seedBuild(h, { slug, ticketId })
      await store.append(slug, {
        actor: agentActor('plan', `s_${slug}`),
        type: 'wait.requested',
        payload: { id: `wait_${slug}`, phase: 'plan', round: 1, tickets: ['B'], reason: 'r' },
      })
    }
    await h.dispatcher.tick()
    const ended = (await readBuildFacts(store, 'waiter-ended')).value.state
    await store.append('waiter-ended', {
      actor: humanActor('aron'),
      type: 'escalation.answered',
      payload: { id: ended.openEscalations[0]!.id, answer: 'B landed', resolution: 'guidance' },
    })
    await ticketWaitIdleReadBudget({
      store,
      slugs: ['waiter-open', 'waiter-ended', 'waiter-publishing', 'waiter-resumed'],
      dispatcher: () => make().dispatcher,
      waitCalls: () => waitCalls,
      releaseBatches: () => releaseBatches,
      advance: () => clock.advance(60_000),
      // The status surfaces an operator polls show the wait at the same bound.
      surfaces: async () => {
        const summaries = await listOperatorBuilds({
          store,
          repo: REPO,
          scope: 'active',
          now: clock(),
        })
        const open = summaries.find((summary) => summary.slug === 'waiter-open')
        expect(open?.wait?.state).toBe('waiting')
        expect(open?.waitOnly).toBe(true)
        const record = (await store.listBuilds()).find((build) => build.slug === 'waiter-open')!
        const facts = (await readBuildFacts(store, 'waiter-open')).value
        const row = projectBuildFromFacts(
          record,
          facts.state,
          facts,
          parseConfig(withReadyState('capacity = 1\n')),
        )
        expect(row?.status).toBe('waiting')
        expect(row?.wait?.tickets).toEqual(['B'])
        // A wait-only build is not attention: `ab wait --for attention`
        // stays pending until its timeout, at the same bound.
        let time = 0
        const woke: string[] = []
        const waited = await abWait({
          targetRepo: REPO,
          env: {},
          exec: async (args) =>
            args[1] === 'remote'
              ? { stdout: '', stderr: 'no origin', exitCode: 2 }
              : { stdout: `${REPO}/.git\n${REPO}/.git\n${REPO}\n`, stderr: '', exitCode: 0 },
          storeRef: '/budget',
          openStore: () => store,
          slugs: ['waiter-open'],
          forValues: ['attention'],
          json: true,
          timeout: '2',
          now: () => new Date(time),
          delay: async () => {
            time += 1000
          },
          stdout: (line) => woke.push(line),
          stderr: () => {},
        })
        expect(waited).toBe(3)
        // The timeout record carries only a resume cursor.
        expect(woke.map((line) => Object.keys(JSON.parse(line)))).toEqual([['cursor']])
        // The resumed leaf's reduced facts carry the new cycle boundary.
        const resumed = (await readBuildFacts(store, 'waiter-resumed')).value
        expect(resumed.log.waitResumeVerifyBoundary).toBe(resumedAt)
        expect(resumed.state.verify.cycleSince).toBe(resumedAt)
        expect(decideNextFromFacts(resumed.state, resumed.log, verifyConfig)).toEqual({
          kind: 'run-check',
          step: 'unit',
          command: 'bun test',
          attempt: 2,
        })
      },
    })
    const final = (await readBuildFacts(store, 'waiter-ended')).value.state
    expect(final.wait?.ended?.cause).toBe('operator')
    expect(final.wait?.resumedSeq).toBeUndefined()
    expect((await readBuildFacts(store, 'waiter-open')).value.state.status).toBe('blocked')
    const publishing = (await readBuildFacts(store, 'waiter-publishing')).value.state
    expect(publishing.waitRequest?.outcome).toBeUndefined()
  }, 60_000)

  test('a waiting leaf is neither reaped nor relaunched; answered, it resumes ahead of intake', async () => {
    const h = waitHarness([readyTicket('C')])
    await seedWaiter(h)
    await h.dispatcher.tick()
    expect(h.tickets.claims).toEqual(['C'])
    for (let tick = 0; tick < 2; tick++) {
      h.clock.advance(10 * 60_000)
      await h.dispatcher.tick()
    }
    expect(h.launches).not.toContain(WAITER)
    expect(h.workspaces.releases).toEqual([])
    const escalation = (await readBuildFacts(h.store, WAITER)).value.state.openEscalations[0]!.id
    await h.store.append(WAITER, {
      actor: humanActor('aron'),
      type: 'escalation.answered',
      payload: { id: escalation, answer: 'B landed', resolution: 'guidance' },
    })
    h.tickets.add(readyTicket('D'))
    // C still holds the only slot: the resuming leaf waits, and D is not claimed.
    h.clock.advance(10 * 60_000)
    expect((await h.dispatcher.tick()).dispatched).toBe(0)
    expect(h.launches).not.toContain(WAITER)
    const [c] = (await h.store.listBuilds()).filter((build) => build.slug !== WAITER)
    await h.store.append(c!.slug, {
      actor: DISPATCHER,
      type: 'build.completed',
      payload: { outcome: 'merged' },
    })
    h.clock.advance(10 * 60_000)
    expect((await h.dispatcher.tick()).dispatched).toBe(0)
    expect(h.launches).toContain(WAITER)
    expect(h.tickets.claims).not.toContain('D')
  })
})

/** A recovery-capable provider for a node's verification workspace whose
 * provisions follow a script: the incident's first call never settles until
 * the test says so, the second finds the half-created `g0` and raises
 * `cleanup-required`, and later calls provision `g${generation}`. */
function scriptedNodeWorkspaceFixture(
  opts: {
    reap?: () => Promise<never>
    preservation?: () => Promise<never>
    provisioned?: number
  } = {},
) {
  const calls: string[] = []
  let provisions = opts.provisioned ?? 0
  let settleFirst: ((error: unknown) => void) | undefined
  const provider: WorkspaceProvider = {
    name: 'flagged-fixture',
    preservation: async () => {
      calls.push('preserve')
      if (opts.preservation) return opts.preservation()
      return { outcome: 'absent' }
    },
    recovery: {
      fence: async () => {
        calls.push('fence')
        return { outcome: 'confirmed' }
      },
      reap: async (handle) => {
        calls.push(`reap:${handle.ref}`)
        if (opts.reap) return opts.reap()
        return { outcome: 'confirmed', snapshots: { outcome: 'confirmed', deleted: 0 } }
      },
    },
    provision: async (input) => {
      provisions++
      calls.push(`provision:${provisions}:g${input.generation ?? 0}`)
      if (provisions === 1)
        return new Promise<never>((_, reject) => {
          settleFirst = reject
        })
      if (provisions === 2)
        throw new WorkspaceCleanupRequired(
          {
            provider: 'flagged-fixture',
            ref: 'g0',
            path: '/vercel/sandbox/workspace',
            branch: input.branch,
            base: { source: 'existing', sha: BASE_SHA },
          },
          new Error('provisioned marker missing'),
        )
      return {
        provider: 'flagged-fixture',
        ref: `g${input.generation ?? 0}`,
        path: '/vercel/sandbox/workspace',
        branch: input.branch,
        base: { source: 'existing', sha: BASE_SHA },
      }
    },
    release: async () => {},
  }
  return { provider, calls, settleFirst: (error: unknown) => settleFirst?.(error) }
}

describe('a node flagged cleanup-required is replaced like a leaf (#995)', () => {
  const toml = [
    '[commands]',
    'test = "true"',
    '[verify]',
    'steps = ["unit"]',
    '[verify.unit]',
    'kind = "check"',
    'command = "test"',
  ].join('\n')

  /** An opened node with a current verification cycle on `fixture`. */
  async function openNodeWithVerification(fixture: { provider: WorkspaceProvider }, extra = '') {
    const clock = manualClock()
    const store = new MemoryBuildStore({ clock })
    const tickets = new FakeTicketSource([readyTicket('N', { kind: 'node' })])
    const forge = new FakeForge()
    forge.seedBranch('main', BASE_SHA)
    forge.remoteBranches.set('main', BASE_SHA)
    const workspaceOf: Record<string, string | undefined> = {}
    const launchedAt: string[] = []
    const build = () =>
      harness({
        store,
        clock,
        toml: `${toml}\n${extra}`,
        wrapTickets: () => tickets,
        dispatchForge: forge,
        forge,
        workspaceProvider: fixture.provider,
        opts: { leaseTtlMs: 120_000 },
        onLaunch: async (slug) => {
          const facts = (await readBuildFacts(store, slug)).value
          workspaceOf[slug] = facts.workspace?.ref
          launchedAt.push(`${slug}@${facts.workspace?.ref}`)
        },
      })
    const opener = build()
    await opener.dispatcher.tick()
    await opener.dispatcher.tick({ acceptNewWork: false })
    const slug = (await store.listBuilds())[0]!.slug
    const { integrationConfig } = await import('../kernel/integration-state')
    const before = (await readBuildFacts(store, slug)).value.state
    expect(before.kind).toBe('node')
    await store.append(slug, {
      actor: DISPATCHER,
      type: 'integration.observed',
      payload: { openChildren: [], diagnostics: [], contributions: ['merged-child'] },
    })
    await store.append(slug, {
      actor: DISPATCHER,
      type: 'integration.prepared',
      payload: {
        id: 'cycle',
        head: before.nodeComparison!.headSha,
        parent: before.nodeComparison!.parentSha,
        config: integrationConfig(parseConfig(withReadyState(`${toml}\n${extra}`))),
      },
    })
    return { clock, store, slug, build, launchedAt }
  }

  const types = async (store: BuildStore, slug: string) =>
    (await store.getEvents(slug)).map((event) => event.type)

  test('teardown abandonment, then cleanup-required, then a fresh generation runs verification', async () => {
    const fixture = scriptedNodeWorkspaceFixture()
    const { clock, store, slug, build, launchedAt } = await openNodeWithVerification(fixture)
    const a = build()
    for (let i = 0; i < 5 && !fixture.calls.length; i++) {
      clock.advance(30_000)
      await a.dispatcher.tick({ acceptNewWork: false })
    }
    expect(fixture.calls).toEqual(['provision:1:g0'])
    await a.dispatcher.stopProvisioning()
    const abandoned = (await store.getEvents(slug)).filter((e) => e.type === 'dispatch.failed')
    expect(abandoned.at(-1)?.payload).toMatchObject({
      error: expect.stringContaining('abandoned at dispatcher teardown'),
    })
    // The dead process's continuation exits without writing any facts.
    fixture.settleFirst(new RepositoryAuthorityLapsed())
    await a.dispatcher.drainProvisioning()

    const b = build()
    for (let i = 0; i < 20 && !launchedAt.length; i++) {
      clock.advance(30_000)
      await b.dispatcher.tick({ acceptNewWork: false })
      await b.dispatcher.drainProvisioning()
    }
    const events = await store.getEvents(slug)
    const flaggedAt = events.findIndex((e) => e.type === 'workspace.cleanup-required')
    expect(flaggedAt).toBeGreaterThan(0)
    // Adopting a teardown abandonment that must be replaced is uncharged.
    expect(events.some((e) => e.type === 'infrastructure.failed')).toBe(false)
    const after = events.slice(flaggedAt).map((e) => e.type)
    const order = [
      'workspace.fenced',
      'infrastructure.cleanup-attempted',
      'workspace.released',
      'workspace.provision-started',
      'workspace.provisioned',
    ].map((type) => after.indexOf(type as (typeof after)[number]))
    expect(order.every((index) => index >= 0)).toBe(true)
    expect([...order].sort((x, y) => x - y)).toEqual(order)
    expect(
      events.find((e, i) => i > flaggedAt && e.type === 'workspace.released')?.payload,
    ).toMatchObject({
      reason: 'replacement',
    })
    expect(
      events.filter((e, i) => i > flaggedAt && e.type === 'workspace.provision-started').at(-1)
        ?.payload,
    ).toMatchObject({ generation: 1 })
    expect(events.filter((e) => e.type === 'workspace.provisioned').at(-1)?.payload).toMatchObject({
      ref: 'g1',
    })
    expect(fixture.calls.indexOf('reap:g0')).toBeLessThan(fixture.calls.indexOf('provision:3:g1'))
    expect(launchedAt).toEqual([`${slug}@g1`])
  })

  /** Append the tail the incident left on the node: an adopted provision
   * that found the half-created `g0`, then the retryable failure. */
  async function seedIncidentTail(store: BuildStore, slug: string, maxAttempts = 5) {
    await store.append(slug, {
      actor: DISPATCHER,
      type: 'workspace.provision-started',
      payload: { provider: 'flagged-fixture', branch: `ab/${slug}`, generation: 0 },
    })
    await store.append(slug, {
      actor: DISPATCHER,
      type: 'workspace.cleanup-required',
      payload: {
        provider: 'flagged-fixture',
        ref: 'g0',
        path: '/vercel/sandbox/workspace',
        remote: true,
        branch: `ab/${slug}`,
        base: { source: 'existing', sha: BASE_SHA },
      },
    })
    await recordInfrastructureFailure(
      { store, ids: sequentialIds() },
      {
        slug,
        events: (await readBuildFacts(store, slug)).value,
        maxAttempts,
        provider: 'flagged-fixture',
        workspaceRef: 'g0',
        instance: 'dispatcher-recovery',
        operation: 'provision',
        error: new Error('workspace g0 requires dispatcher-authorized cleanup'),
        cleanupPending: true,
      },
    )
    await store.append(slug, {
      actor: DISPATCHER,
      type: 'dispatch.failed',
      payload: { stage: 'workspace', attempt: 2, error: 'workspace g0 requires cleanup' },
    })
  }

  test('a node already stuck with cleanupPending recovers on a fresh dispatcher', async () => {
    const fixture = scriptedNodeWorkspaceFixture({ provisioned: 2 })
    const { clock, store, slug, build, launchedAt } = await openNodeWithVerification(fixture)
    await seedIncidentTail(store, slug)
    expect((await readBuildFacts(store, slug)).value.workspace?.ref).toBe('g0')
    const dispatcher = build().dispatcher
    for (let i = 0; i < 20 && !launchedAt.length; i++) {
      clock.advance(30_000)
      await dispatcher.tick({ acceptNewWork: false })
      await dispatcher.drainProvisioning()
    }
    expect(fixture.calls).toEqual(['fence', 'preserve', 'reap:g0', 'provision:3:g1'])
    const tail = await types(store, slug)
    const flaggedAt = tail.indexOf('workspace.cleanup-required')
    for (const type of [
      'workspace.fenced',
      'infrastructure.cleanup-attempted',
      'workspace.released',
      'workspace.provisioned',
    ] as const)
      expect(tail.indexOf(type, flaggedAt)).toBeGreaterThan(flaggedAt)
    expect(launchedAt).toEqual([`${slug}@g1`])
  })

  test('a node whose stale-workspace cleanup keeps failing ends in operator attention', async () => {
    const fixture = scriptedNodeWorkspaceFixture({
      provisioned: 2,
      reap: async () => {
        throw new Error('sandbox delete failed: 503')
      },
    })
    const { clock, store, slug, build, launchedAt } = await openNodeWithVerification(
      fixture,
      '[policy]\nmaxInfrastructureAttempts = 3',
    )
    await seedIncidentTail(store, slug, 3)
    const dispatcher = build().dispatcher
    const escalated = async () =>
      (await store.getEvents(slug)).some((event) => event.type === 'escalation.raised')
    for (let i = 0; i < 20 && !(await escalated()); i++) {
      clock.advance(30_000)
      await dispatcher.tick({ acceptNewWork: false })
      await dispatcher.drainProvisioning()
    }
    const events = await store.getEvents(slug)
    const raised = events.filter((event) => event.type === 'escalation.raised')
    expect(raised).toHaveLength(1)
    expect(raised[0]!.payload).toMatchObject({
      policyCause: 'infrastructure-failure-limit',
      question: expect.stringContaining('maxInfrastructureAttempts (3) exhausted'),
    })
    expect(
      events
        .filter((event) => event.type === 'infrastructure.failed')
        .map((event) => (event.payload as { attempt: number }).attempt),
    ).toEqual([1, 2, 3])
    expect(fixture.calls.filter((call) => call.startsWith('provision'))).toEqual([])
    expect(launchedAt).toEqual([])
    expect((await readBuildFacts(store, slug)).value.state.openEscalations).toHaveLength(1)
    // The open escalation stops the node paths from retrying a replacement;
    // the generic sweep's `blocked` reap of an escalated build is its own.
    const seen = events.length
    for (let i = 0; i < 5; i++) {
      clock.advance(30_000)
      await dispatcher.tick({ acceptNewWork: false })
      await dispatcher.drainProvisioning()
    }
    const later = (await store.getEvents(slug)).slice(seen)
    expect(
      later.filter(
        (event) =>
          event.type === 'workspace.commits-lost' &&
          String((event.payload as { reason?: string }).reason).startsWith('replacement'),
      ),
    ).toEqual([])
    expect(later.some((event) => event.type === 'workspace.provision-started')).toBe(false)
    expect(launchedAt).toEqual([])
  })

  test('node flagged workspace replacement read budget stays bounded at 100 and 100,000 events', async () => {
    const fixture = scriptedNodeWorkspaceFixture({
      provisioned: 2,
      preservation: async () => {
        throw new Error('chdir /vercel/sandbox/workspace: no such file or directory')
      },
    })
    const { clock, store, slug, build, launchedAt } = await openNodeWithVerification(
      fixture,
      '[policy]\nmaxInfrastructureAttempts = 1000',
    )
    await seedIncidentTail(store, slug, 1000)
    await flaggedWorkspaceSweepReadBudget({
      store: store as MemoryBuildStore,
      slug,
      dispatcher: () => build().dispatcher,
      advance: () => clock.advance(10 * 60_000),
      effects: () => ({
        reaps: fixture.calls.filter((call) => call.startsWith('reap')).length,
        launches: launchedAt.length,
      }),
    })
    // Preservation fails before any reap; nothing is provisioned or launched.
    expect(fixture.calls.filter((call) => call !== 'fence' && call !== 'preserve')).toEqual([])
    expect(launchedAt).toEqual([])
  }, 60_000)
})

describe('the dispatcher admits and decides optimization measurements (SPEC §13.1.1)', () => {
  const NODE = 'opt-node'
  const PIN = 'a'.repeat(40)
  const CANDIDATE = 'c'.repeat(40)
  const metric = {
    kind: 'command' as const,
    command: 'bun bench.ts',
    direction: 'minimize' as const,
    samples: 3,
    harness: ['bench/**'],
  }
  const objective = (command = metric.command) => ({
    purpose: 'faster search',
    metric: { ...metric, command },
    target: { epsilon: { absolute: 2 } },
    budget: { maxAttempts: 10 },
    stop: { mode: 'abort' as const },
    proposer: { concurrency: 1 },
  })

  async function seedNode(store: BuildStore, forge: FakeForge): Promise<void> {
    forge.seedBranch(`ab-node/${NODE}`, PIN)
    await store.createBuild({ slug: NODE, repo: REPO, branch: `ab-node/${NODE}` })
    await store.append(NODE, {
      actor: DISPATCHER,
      type: 'build.created',
      payload: {
        ticket: { source: 'fake', id: 'NODE' },
        repo: REPO,
        baseBranch: 'main',
        kind: 'node',
      },
    })
    await store.append(NODE, {
      actor: DISPATCHER,
      type: 'optimization.objective-accepted',
      payload: { objective: objective(), revision: 1, harnessPin: PIN, specRev: 0 },
    })
    await store.append(NODE, { actor: DISPATCHER, type: 'node.opened', payload: { sha: PIN } })
    await store.append(NODE, {
      actor: KERNEL,
      type: 'optimization.baseline-measured',
      payload: { revision: 1, head: PIN, harnessPin: PIN, samples: 3, median: 50, spread: 0.5 },
    })
  }

  /** A green attempt parked at `awaiting-pr` with no runner. */
  async function parkedAttempt(h: Harness, slug: string, number: number): Promise<string> {
    await h.tickets.create(
      { title: slug, body: CONFORMING_BODY, labels: [] },
      { requestedId: `T-${slug}` },
    )
    await seedBuild(h, { slug, ticketId: `T-${slug}` })
    await seedLoopsApproved(h, slug)
    const pr = { number, url: `https://fake.forge/pr/${number}`, headSha: 'head-1' }
    await h.store.append(slug, { actor: KERNEL, type: 'finalize.completed', payload: { pr } })
    h.forge.setPrState(number, { state: 'open', mergeable: true })
    return slug
  }

  async function sample(
    store: BuildStore,
    slug: string,
    request: string,
    medians = { baseline: 50, candidate: 47 },
  ): Promise<void> {
    await store.append(slug, {
      actor: DISPATCHER,
      type: 'attempt.measurement-requested',
      payload: {
        id: request,
        node: NODE,
        candidate: CANDIDATE,
        baseline: PIN,
        harnessPin: PIN,
        revision: 1,
        metric,
      },
    })
    await store.append(slug, {
      actor: KERNEL,
      type: 'attempt.sampled',
      payload: {
        request,
        candidate: CANDIDATE,
        baseline: PIN,
        harnessPin: PIN,
        revision: 1,
        samples: 3,
        medians,
        report: { kind: 'measurement-samples', rev: 0 },
      },
    })
  }

  const decisions = async (store: BuildStore, slug: string) =>
    (await store.getEvents(slug)).filter(
      (event) =>
        event.type === 'attempt.measured' ||
        (event.type === 'escalation.raised' && event.payload.policyCause === 'measurement-failed'),
    )

  test('records attempt.measured against the node’s current epsilon and spread, once', async () => {
    const h = harness()
    await seedNode(h.store, h.forge)
    const slug = await parkedAttempt(h, 'attempt-a1', 1)
    await sample(h.store, slug, 'm1')
    // Revised while the samples ran: ε 2 → 4 turns a delta of 3 into no improvement.
    await h.store.append(NODE, {
      actor: humanActor('ada'),
      type: 'optimization.objective-revised',
      payload: { changes: { epsilon: { absolute: 4 } }, revision: 2 },
    })
    h.clock.advance(10 * 60_000)
    await h.dispatcher.tick({ acceptNewWork: false })
    const [measured, ...rest] = await decisions(h.store, slug)
    expect(rest).toEqual([])
    expect(measured).toMatchObject({
      actor: DISPATCHER,
      type: 'attempt.measured',
      payload: {
        request: 'm1',
        candidate: CANDIDATE,
        baseline: PIN,
        harnessPin: PIN,
        revision: 1,
        samples: 3,
        medians: { baseline: 50, candidate: 47 },
        delta: 3,
        decision: 'no-improvement',
        spread: 0.5,
        report: { kind: 'measurement-samples', rev: 0 },
      },
    })
    h.clock.advance(10 * 60_000)
    await h.dispatcher.tick({ acceptNewWork: false })
    expect(await decisions(h.store, slug)).toHaveLength(1)
  })

  test('a new ruler after sampling raises measurement-failed instead, and only once', async () => {
    const h = harness()
    await seedNode(h.store, h.forge)
    const slug = await parkedAttempt(h, 'attempt-a1', 1)
    await sample(h.store, slug, 'm1')
    await h.store.append(NODE, {
      actor: DISPATCHER,
      type: 'optimization.objective-accepted',
      payload: {
        objective: objective('bun bench-v2.ts'),
        revision: 2,
        harnessPin: 'b'.repeat(40),
        specRev: 1,
      },
    })
    h.clock.advance(10 * 60_000)
    await h.dispatcher.tick({ acceptNewWork: false })
    const [raised, ...rest] = await decisions(h.store, slug)
    expect(rest).toEqual([])
    expect(raised).toMatchObject({
      actor: DISPATCHER,
      type: 'escalation.raised',
      payload: {
        phase: 'measurement',
        source: 'policy',
        policyCause: 'measurement-failed',
        question: expect.stringContaining('older than the current ruler (revision 2)'),
      },
    })
    const id = (raised!.payload as { id: string }).id
    await h.store.append(slug, {
      actor: humanActor('ada'),
      type: 'escalation.answered',
      payload: { id, answer: 'noted', resolution: 'guidance' },
    })
    for (let tick = 0; tick < 2; tick++) {
      h.clock.advance(10 * 60_000)
      await h.dispatcher.tick({ acceptNewWork: false })
    }
    expect(await decisions(h.store, slug)).toHaveLength(1)
    const state = (await readBuildFacts(h.store, slug)).value.state
    expect(state.attemptMeasurement?.refused).toBe('m1')
  })

  test('a baseline workspace is retained for a pending proposer and released after both owners finish', async () => {
    const h = harness()
    h.forge.seedBranch(`ab-node/${NODE}`, PIN)
    await h.store.createBuild({ slug: NODE, repo: REPO, branch: `ab-node/${NODE}` })
    await h.store.append(NODE, {
      actor: DISPATCHER,
      type: 'build.created',
      payload: {
        ticket: { source: 'fake', id: 'NODE' },
        repo: REPO,
        baseBranch: 'main',
        kind: 'node',
      },
    })
    await h.store.append(NODE, {
      actor: DISPATCHER,
      type: 'optimization.objective-accepted',
      payload: { objective: objective(), revision: 1, harnessPin: PIN, specRev: 0 },
    })
    await h.store.append(NODE, { actor: DISPATCHER, type: 'node.opened', payload: { sha: PIN } })
    await h.dispatcher.tick({ acceptNewWork: false })
    expect(h.launches).toEqual([NODE])
    const types = async () => (await h.store.getEvents(NODE)).map((event) => event.type)
    expect(await types()).toContain('workspace.provisioned')
    await h.store.append(NODE, {
      actor: KERNEL,
      type: 'optimization.baseline-measured',
      payload: { revision: 1, head: PIN, harnessPin: PIN, samples: 3, median: 50, spread: 0.5 },
    })
    h.clock.advance(10 * 60_000)
    await h.dispatcher.tick({ acceptNewWork: false })
    expect(await types()).not.toContain('workspace.released')
    expect(await types()).toContain('optimization.proposal-requested')
    const proposal = (await readBuildFacts(h.store, NODE)).value.state.optimization!.proposal!
    await h.store.append(NODE, {
      actor: DISPATCHER,
      type: 'optimization.attempts-proposed',
      payload: { request: proposal.id, proposals: [], reason: 'No further strategies' },
    })
    await h.store.append(NODE, {
      actor: DISPATCHER,
      type: 'optimization.stopped',
      payload: { cause: 'operator', mode: 'abort' },
    })
    h.clock.advance(10 * 60_000)
    await h.dispatcher.tick({ acceptNewWork: false })
    expect(await types()).toContain('workspace.released')
  })

  test('a normal node admitted for its measurement relaunches ahead of urgent waiting work', async () => {
    const h = harness({ toml: 'capacity = 1\n' })
    const openNode = async (slug: string) => {
      h.forge.seedBranch(`ab-node/${slug}`, PIN)
      await h.store.createBuild({ slug, repo: REPO, branch: `ab-node/${slug}` })
      await h.store.append(slug, {
        actor: DISPATCHER,
        type: 'build.created',
        payload: {
          ticket: { source: 'fake', id: slug.toUpperCase() },
          repo: REPO,
          baseBranch: 'main',
          kind: 'node',
        },
      })
      await h.store.append(slug, {
        actor: DISPATCHER,
        type: 'optimization.objective-accepted',
        payload: { objective: objective(), revision: 1, harnessPin: PIN, specRev: 0 },
      })
      await h.store.append(slug, { actor: DISPATCHER, type: 'node.opened', payload: { sha: PIN } })
    }
    await openNode(NODE)
    await h.dispatcher.tick({ acceptNewWork: false })
    expect(h.launches).toEqual([NODE])
    expect((await h.store.getEvents(NODE)).map((event) => event.type)).toContain(
      'workspace.provisioned',
    )

    // The launched session never claimed its lease; the node's durable
    // admission keeps the only slot (SPEC §12). Urgent work now waits for it.
    expect(
      (await h.store.getEvents(NODE))
        .filter((event) => event.type === 'slot.admitted')
        .map((event) => event.payload),
    ).toEqual([{ request: 'verification', need: `measure:baseline:1:${PIN}` }])
    const urgent = 'opt-urgent'
    await openNode(urgent)
    await h.store.append(urgent, {
      actor: humanActor('operator'),
      type: 'build.priority-set',
      payload: { priority: 'urgent' },
    })
    // Priority orders free slots only: node admission admits the holder at
    // once, without reserving its slot for the urgent node, which waits.
    const admission = (
      h.dispatcher as unknown as {
        nodeAdmission: (slug: string) => Promise<'admit' | 'wait' | 'defer'>
      }
    ).nodeAdmission.bind(h.dispatcher)
    expect(await admission(NODE)).toBe('admit')
    expect(await admission(urgent)).toBe('wait')
    h.clock.advance(10 * 60_000)
    await h.dispatcher.tick({ acceptNewWork: false })
    expect(h.launches).toEqual([NODE, NODE])
    expect((await h.store.getEvents(urgent)).map((event) => event.type)).not.toContain(
      'workspace.provisioned',
    )
    // The relaunch needed no new admission.
    expect(
      (await h.store.getEvents(NODE)).filter((event) => event.type === 'slot.admitted'),
    ).toHaveLength(1)
  })

  test('a verification admission whose provisioning fails still counts before proposers are admitted', async () => {
    const h = harness({ toml: 'capacity = 1\n' })
    const open = async (slug: string) => {
      h.forge.seedBranch(`ab-node/${slug}`, PIN)
      await h.store.createBuild({ slug, repo: REPO, branch: `ab-node/${slug}` })
      const append = (type: string, payload: object, actor: object = DISPATCHER) =>
        h.store.append(slug, { actor, type, payload } as never)
      await append('build.created', {
        ticket: { source: 'fake', id: slug.toUpperCase() },
        repo: REPO,
        baseBranch: 'main',
        kind: 'node',
      })
      await append('optimization.objective-accepted', {
        objective: objective(),
        revision: 1,
        harnessPin: PIN,
        specRev: 0,
      })
      await append('node.opened', { sha: PIN })
      return append
    }
    await open('a-measure')
    const propose = await open('z-propose')
    await propose(
      'optimization.baseline-measured',
      { revision: 1, head: PIN, harnessPin: PIN, samples: 3, median: 50, spread: 0.5 },
      KERNEL,
    )
    await propose('optimization.proposal-requested', {
      id: 'req-z',
      head: PIN,
      room: 1,
      budgetUsed: { attempts: 0, hours: 0 },
    })
    const provision = h.workspaces.provision.bind(h.workspaces)
    h.workspaces.provision = async (request) => {
      if (request.branch === 'ab-node/a-measure') throw new Error('provider unavailable')
      return provision(request)
    }
    await h.dispatcher.tick({ acceptNewWork: false })
    const admitted = []
    for (const slug of ['a-measure', 'z-propose'])
      if ((await h.store.getEvents(slug)).some((event) => event.type === 'slot.admitted'))
        admitted.push(slug)
    expect(admitted).toEqual(['a-measure'])
    expect(h.launches).not.toContain('z-propose')
  })

  describe('node runners an older dispatcher launched (version transition, SPEC §15)', () => {
    const NEED = { request: 'verification' as const, need: `measure:baseline:1:${PIN}` }
    /** A measurement node whose runner an older dispatcher launched with no
     * admission, at capacity 1, with an urgent ready ticket and a manual
     * start request waiting. `afterRunner` requests a pause it has not
     * acknowledged. */
    async function legacy(opts: { afterRunner?: 'pause' } = {}) {
      const h = harness({
        toml: 'capacity = 1\n',
        tickets: [
          readyTicket('U1', { title: 'Urgent work', priority: 'urgent' }),
          readyTicket('M1', { title: 'Manual start' }),
        ],
      })
      h.forge.seedBranch(`ab-node/${NODE}`, PIN)
      await h.store.createBuild({ slug: NODE, repo: REPO, branch: `ab-node/${NODE}` })
      const append = (type: string, payload: object, actor: object = DISPATCHER) =>
        h.store.append(NODE, { actor, type, payload } as never)
      await append('build.created', {
        ticket: { source: 'fake', id: 'NODE' },
        repo: REPO,
        baseBranch: 'main',
        kind: 'node',
      })
      await append('optimization.objective-accepted', {
        objective: objective(),
        revision: 1,
        harnessPin: PIN,
        specRev: 0,
      })
      await append('node.opened', { sha: PIN })
      await append('workspace.provisioned', {
        provider: 'fake',
        ref: `/ws/ab-node/${NODE}`,
        branch: `ab-node/${NODE}`,
        base: { source: 'remote', sha: PIN },
      })
      await append('execution.started', {
        provider: 'fake',
        workspaceRef: `/ws/ab-node/${NODE}`,
        instance: 'old',
      })
      await h.store.claimLease(NODE, 'old-runner', 60_000)
      if (opts.afterRunner === 'pause')
        await append('build.pause-requested', {}, humanActor('operator'))
      await requestTicketStart({
        store: h.store,
        repo: REPO,
        source: h.tickets,
        id: 'M1',
        user: 'operator',
      })
      const admissions = async () =>
        (await h.store.getEvents(NODE))
          .filter((event) => event.type === 'slot.admitted')
          .map((event) => event.payload)
      const claimed = async () =>
        (await h.store.listBuilds())
          .filter((record) => record.slug !== NODE)
          .map((record) => record.ticket?.id)
      return { h, append, admissions, claimed }
    }

    test('a released node with a retained workspace does not resume at startup into a held slot', async () => {
      const { h, append, admissions } = await legacy()
      await append('execution.ended', {
        instance: 'old',
        workspaceRef: `/ws/ab-node/${NODE}`,
        outcome: 'completed',
      })
      await h.store.releaseLease(NODE, 'old-runner')
      await append('build.paused', {})
      await append('build.resumed', {})
      // A work build holds the only slot.
      await h.store.createBuild({ slug: 'holder', repo: REPO, branch: 'ab/holder' })
      await h.store.append('holder', {
        actor: DISPATCHER,
        type: 'build.created',
        payload: { ticket: { source: 'fake', id: 'H' }, repo: REPO, baseBranch: 'main' },
      })
      await h.dispatcher.tick({ resumeCurrent: true, acceptNewWork: false })
      expect(h.launches).not.toContain(NODE)
      expect(await admissions()).toEqual([])
    })

    test('it keeps the only slot, is adopted once, and holds through a lost runner and a restart', async () => {
      const { h, append, admissions, claimed } = await legacy()
      await h.dispatcher.tick()
      expect(await claimed()).toEqual([])
      expect(await admissions()).toEqual([NEED])
      // The runner is lost; a fresh dispatcher on the same store still counts
      // the slot and relaunches with no further admission.
      h.clock.advance(120_000)
      await append('execution.ended', {
        instance: 'old',
        workspaceRef: `/ws/ab-node/${NODE}`,
        outcome: 'lost',
      })
      const fresh = harness({
        store: h.store,
        clock: h.clock,
        forge: h.forge,
        wrapTickets: () => h.tickets,
        toml: 'capacity = 1\n',
      })
      await fresh.dispatcher.tick()
      await fresh.dispatcher.tick()
      expect(fresh.launches).toContain(NODE)
      expect(await claimed()).toEqual([])
      expect(await admissions()).toEqual([NEED])
      // Recording the starting value finishes the work and frees the slot.
      await append(
        'optimization.baseline-measured',
        { revision: 1, head: PIN, harnessPin: PIN, samples: 3, median: 50, spread: 0.5 },
        KERNEL,
      )
      await fresh.dispatcher.tick()
      expect((await claimed()).length).toBe(1)
    })

    test('a runner started before a pending pause holds until the pause is acknowledged', async () => {
      const { h, append, admissions, claimed } = await legacy({ afterRunner: 'pause' })
      await h.dispatcher.tick()
      await h.dispatcher.tick()
      expect(await claimed()).toEqual([])
      expect(await admissions()).toEqual([NEED])
      await append('build.paused', {})
      await append('execution.ended', {
        instance: 'old',
        workspaceRef: `/ws/ab-node/${NODE}`,
        outcome: 'completed',
      })
      await h.store.releaseLease(NODE, 'old-runner')
      await h.dispatcher.tick()
      expect((await claimed()).length).toBe(1)
    })
  })

  test('idle ticks stay bounded at 100 and 100,000 events', async () => {
    const clock = manualClock()
    const store = new MemoryBuildStore({ clock })
    const first = harness({ store, clock })
    const make = () =>
      harness({ store, clock, forge: first.forge, wrapTickets: () => first.tickets })
    const h = first
    await seedNode(store, first.forge)
    const attempts = [
      await parkedAttempt(h, 'attempt-a1', 1),
      await parkedAttempt(h, 'attempt-a2', 2),
    ]
    await sampledMeasurementReadBudget({
      store,
      node: NODE,
      attempts,
      dispatcher: () => make().dispatcher,
      sample: (slug, request) => sample(store, slug, request),
      decided: async (slug, request) =>
        (await readBuildFacts(store, slug)).value.state.attemptMeasurement?.measured?.request ===
        request,
      advance: () => clock.advance(10 * 60_000),
    })
  }, 60_000)
  const panelMetric = {
    kind: 'panel' as const,
    judges: 5,
    rubric: 'evals/rubric.md',
    harness: ['evals/**'],
  }
  const panelObjective = {
    purpose: 'clearer onboarding prose',
    metric: panelMetric,
    target: { epsilon: { absolute: 0.1 } },
    budget: { maxAttempts: 10 },
    stop: { mode: 'abort' as const },
    proposer: { concurrency: 1 },
  }

  /** A panel node: it has no starting measurement and needs none. */
  async function seedPanelNode(store: BuildStore, forge: FakeForge): Promise<void> {
    forge.seedBranch(`ab-node/${NODE}`, PIN)
    await store.createBuild({ slug: NODE, repo: REPO, branch: `ab-node/${NODE}` })
    await store.append(NODE, {
      actor: DISPATCHER,
      type: 'build.created',
      payload: {
        ticket: { source: 'fake', id: 'NODE' },
        repo: REPO,
        baseBranch: 'main',
        kind: 'node',
      },
    })
    await store.append(NODE, {
      actor: DISPATCHER,
      type: 'optimization.objective-accepted',
      payload: { objective: panelObjective, revision: 1, harnessPin: PIN, specRev: 0 },
    })
    await store.append(NODE, { actor: DISPATCHER, type: 'node.opened', payload: { sha: PIN } })
  }

  /** A panel request and its judges' progress, short of a win rate. */
  async function judging(store: BuildStore, slug: string, request: string): Promise<void> {
    await store.append(slug, {
      actor: DISPATCHER,
      type: 'attempt.measurement-requested',
      payload: {
        id: request,
        node: NODE,
        candidate: CANDIDATE,
        baseline: PIN,
        harnessPin: PIN,
        revision: 1,
        metric: panelMetric,
        purpose: panelObjective.purpose,
      },
    })
    const panel = `attempt-${request}`
    await store.append(slug, {
      actor: KERNEL,
      type: 'panel.started',
      payload: {
        panel,
        candidate: CANDIDATE,
        baseline: PIN,
        harnessPin: PIN,
        purpose: panelObjective.purpose,
        rubric: panelMetric.rubric,
        harness: panelMetric.harness,
        judges: panelMetric.judges,
      },
    })
    await store.append(slug, {
      actor: KERNEL,
      type: 'panel.judge-started',
      payload: {
        panel,
        judge: 1,
        session: `s-${request}`,
        order: 'candidate-first',
        runner: 'fake',
      },
    })
    await store.append(slug, {
      actor: KERNEL,
      type: 'panel.judged',
      payload: {
        panel,
        judge: 1,
        session: `s-${request}`,
        order: 'candidate-first',
        preference: 'A',
        reason: 'clearer',
      },
    })
  }

  async function judged(store: BuildStore, slug: string, request: string, winRate = 0.8) {
    await store.append(slug, {
      actor: KERNEL,
      type: 'attempt.sampled',
      payload: {
        request,
        candidate: CANDIDATE,
        baseline: PIN,
        harnessPin: PIN,
        revision: 1,
        samples: 5,
        winRate,
        report: { kind: 'measurement-samples', rev: 0 },
      },
    })
  }

  test('a panel request carries the metric and purpose; its win rate is decided against the current ε', async () => {
    const h = harness()
    await seedPanelNode(h.store, h.forge)
    const slug = await parkedAttempt(h, 'attempt-a1', 1)
    await judging(h.store, slug, 'm1')
    await judged(h.store, slug, 'm1', 0.6)
    // Revised while the judges ran: ε 0.1 → 0.2 turns 0.6 into no improvement.
    await h.store.append(NODE, {
      actor: humanActor('ada'),
      type: 'optimization.objective-revised',
      payload: { changes: { epsilon: { absolute: 0.2 } }, revision: 2 },
    })
    h.clock.advance(10 * 60_000)
    await h.dispatcher.tick({ acceptNewWork: false })
    const [measured, ...rest] = await decisions(h.store, slug)
    expect(rest).toEqual([])
    expect(measured).toMatchObject({
      actor: DISPATCHER,
      type: 'attempt.measured',
      payload: {
        request: 'm1',
        samples: 5,
        winRate: 0.6,
        delta: expect.closeTo(0.1) as unknown as number,
        decision: 'no-improvement',
        report: { kind: 'measurement-samples', rev: 0 },
      },
    })
    expect(measured!.payload).not.toHaveProperty('medians')
    expect(measured!.payload).not.toHaveProperty('spread')
  })

  test('waiting for and deciding a panel stay bounded at 100 and 100,000 events', async () => {
    const clock = manualClock()
    const store = new MemoryBuildStore({ clock })
    const first = harness({ store, clock })
    const make = () =>
      harness({ store, clock, forge: first.forge, wrapTickets: () => first.tickets })
    await seedPanelNode(store, first.forge)
    const attempts = [
      await parkedAttempt(first, 'attempt-a1', 1),
      await parkedAttempt(first, 'attempt-a2', 2),
    ]
    await sampledMeasurementReadBudget({
      store,
      node: NODE,
      attempts,
      dispatcher: () => make().dispatcher,
      progress: (slug, request) => judging(store, slug, request),
      sample: (slug, request) => judged(store, slug, request),
      decided: async (slug, request) =>
        (await store.getEvents(slug)).some(
          (event) =>
            event.type === 'attempt.measured' &&
            event.payload.request === request &&
            event.payload.winRate === 0.8,
        ),
      advance: () => clock.advance(10 * 60_000),
    })
  }, 120_000)
})

describe('optimization proposer read budget', () => {
  test('idle, refused and capacity-waiting optimization nodes cost no recurring reads', async () => {
    await optimizationProposerReadBudget({
      sizes: [2, 40],
      setup: async (size) => {
        const clock = manualClock()
        const store = new MemoryBuildStore({ clock })
        // The unrelated leaves and one busy leaf fill every slot, so every
        // proposal request waits.
        const make = () => harness({ store, clock, toml: `capacity = ${size + 1}\n` })
        const h = make()
        const forges = [h.forge]
        await seedBuild(h, { slug: 'busy', ticketId: 'BUSY' })
        await store.claimLease('busy', 'runner-busy', 365 * 24 * 60 * 60_000)
        const node = async (
          slug: string,
          objective: ReturnType<typeof commandObjective> | null = commandObjective({
            budget: { maxAttempts: 20_000 },
          }),
        ) => {
          await store.createBuild({
            slug,
            repo: REPO,
            ticket: { source: 'fake', id: slug, title: slug },
            branch: `ab/${slug}`,
          })
          for (const forge of forges) forge.seedBranch(`ab/${slug}`, BASE_SHA)
          await store.append(slug, {
            actor: DISPATCHER,
            type: 'build.created',
            payload: {
              ticket: { source: 'fake', id: slug, title: slug },
              repo: REPO,
              baseBranch: 'main',
              kind: 'node',
            },
          })
          await store.append(slug, {
            actor: DISPATCHER,
            type: 'node.opened',
            payload: { sha: BASE_SHA },
          })
          if (objective === null) return
          await store.append(slug, {
            actor: DISPATCHER,
            type: 'optimization.objective-accepted',
            payload: { objective, revision: 1, harnessPin: BASE_SHA, specRev: 0 },
          })
          await store.append(slug, {
            actor: KERNEL,
            type: 'optimization.baseline-measured',
            payload: {
              revision: 1,
              head: BASE_SHA,
              harnessPin: BASE_SHA,
              samples: 5,
              median: 50,
              spread: 1,
            },
          })
        }
        const request = (slug: string, room: number) =>
          store.append(slug, {
            actor: DISPATCHER,
            type: 'optimization.proposal-requested',
            payload: {
              id: `req-${slug}`,
              head: BASE_SHA,
              room,
              budgetUsed: { attempts: 0, hours: 0 },
            },
          })
        const waiting: string[] = []
        for (let index = 0; index < size; index += 1) {
          await node(`plain-${index}`, null)
          await seedBuild(h, { slug: `leaf-${index}`, ticketId: `LEAF-${index}`, attached: true })
          const refused = `refused-${index}`
          await node(refused)
          const kind = index % 3
          await store.append(
            refused,
            kind === 0
              ? { actor: KERNEL, type: 'build.paused', payload: {} }
              : kind === 1
                ? {
                    actor: KERNEL,
                    type: 'escalation.raised',
                    payload: {
                      id: `esc-${index}`,
                      phase: 'reconcile',
                      source: 'agent',
                      question: 'q',
                    },
                  }
                : { actor: humanActor('ada'), type: 'build.pause-requested', payload: {} },
          )
          const wait = `waiting-${index}`
          await node(wait)
          await request(wait, 4)
          waiting.push(wait)
        }
        // Idle: an expired hours budget, full concurrency, stopped, and a long
        // settled history.
        // Its opening measurement ran two active hours.
        await node('idle-expired', null)
        await store.append('idle-expired', {
          actor: DISPATCHER,
          type: 'optimization.objective-accepted',
          payload: {
            objective: commandObjective({ budget: { maxHours: 1 } }),
            revision: 1,
            harnessPin: BASE_SHA,
            specRev: 0,
          },
        })
        await store.append('idle-expired', {
          actor: DISPATCHER,
          type: 'execution.started',
          payload: { provider: 'fake', workspaceRef: '/ws/idle-expired', instance: 'measure' },
        })
        clock.advance(2 * 3_600_000)
        await store.append('idle-expired', {
          actor: KERNEL,
          type: 'optimization.baseline-measured',
          payload: {
            revision: 1,
            head: BASE_SHA,
            harnessPin: BASE_SHA,
            samples: 5,
            median: 50,
            spread: 1,
          },
        })
        await store.append('idle-expired', {
          actor: DISPATCHER,
          type: 'execution.ended',
          payload: { instance: 'measure', workspaceRef: '/ws/idle-expired', outcome: 'completed' },
        })
        await node('idle-full', commandObjective({ proposer: { concurrency: 1 } }))
        await request('idle-full', 1)
        await store.append('idle-full', {
          actor: DISPATCHER,
          type: 'optimization.attempts-proposed',
          payload: {
            request: 'req-idle-full',
            proposals: [
              { id: 'a', ticket: { source: 'fake', id: 'A' }, title: 'a', strategy: 's' },
            ],
          },
        })
        // A filed node whose proposer workspace outlived its record: the
        // first pass releases it, and it costs nothing after.
        await node('stranded', commandObjective({ proposer: { concurrency: 1 } }))
        await request('stranded', 1)
        await store.append('stranded', {
          actor: DISPATCHER,
          type: 'workspace.provisioned',
          payload: {
            provider: 'fake',
            ref: '/ws/ab/stranded',
            branch: 'ab/stranded',
            base: { source: 'remote', sha: BASE_SHA },
          },
        })
        await store.append('stranded', {
          actor: DISPATCHER,
          type: 'optimization.attempts-proposed',
          payload: {
            request: 'req-stranded',
            proposals: [
              { id: 'a', ticket: { source: 'fake', id: 'S' }, title: 'a', strategy: 's' },
            ],
          },
        })
        await node('idle-stopped')
        await store.append('idle-stopped', {
          actor: DISPATCHER,
          type: 'optimization.stopped',
          payload: { cause: 'operator', mode: 'abort' },
        })
        await node('idle-history')
        for (let attempt = 0; attempt < size * 50; attempt += 1) {
          await store.append('idle-history', {
            actor: DISPATCHER,
            type: 'optimization.attempts-proposed',
            payload: {
              request: `history-${attempt}`,
              proposals: [
                {
                  id: `h${attempt}`,
                  ticket: { source: 'fake', id: `H${attempt}` },
                  title: 't',
                  strategy: 's',
                },
              ],
            },
          })
          await store.append('idle-history', {
            actor: DISPATCHER,
            type: 'attempt.settled',
            payload: {
              attempt: { proposal: `h${attempt}`, ticket: { source: 'fake', id: `H${attempt}` } },
              outcome: 'declined',
            },
          })
        }
        await store.append('idle-history', {
          actor: DISPATCHER,
          type: 'optimization.stopped',
          payload: { cause: 'budget', mode: 'drain' },
        })
        const launches: string[] = []
        return {
          store,
          dispatcher: () => {
            const fresh = make()
            forges.push(fresh.forge)
            fresh.forge.seedBranch('ab/refused-0', BASE_SHA)
            const launch = fresh.launches
            const push = launch.push.bind(launch)
            launch.push = (...slugs: string[]) => {
              launches.push(...slugs)
              return push(...slugs)
            }
            return fresh.dispatcher
          },
          advance: (ms) => clock.advance(ms),
          wake: async () => {
            await store.append('refused-0', { actor: KERNEL, type: 'build.resumed', payload: {} })
            return 'refused-0'
          },
          release: async () => {
            // The warm passes released the stranded workspace once.
            const stranded = await store.getEvents('stranded')
            expect(stranded.filter((event) => event.type === 'workspace.released')).toHaveLength(1)
            await store.append('busy', { actor: DISPATCHER, type: 'build.aborted', payload: {} })
            return [...waiting, 'refused-0']
          },
          launches: () => launches,
        }
      },
    })
  }, 120_000)
})

describe('forge rate-limit readings carried in tick telemetry', () => {
  function observed() {
    const forge = new FakeForge()
    forge.seedBranch('main', BASE_SHA)
    let batch: { resource: string; remaining: number }[] = []
    const clock = manualClock()
    const observable = forge as FakeForge & {
      observeRequests?: (observer: (context: object) => void) => () => void
    }
    observable.observeRequests = (observer) => {
      for (const { resource, remaining } of batch)
        observer({
          outcome: 'restPrimary',
          rateLimit: {
            resource,
            limit: 5000,
            remaining,
            resetAt: new Date(clock().getTime() + 3_600_000).toISOString(),
          },
        })
      return () => {}
    }
    const h = harness({ clock, forge })
    const tick = async (next: typeof batch) => {
      batch = next
      const report = await h.dispatcher.tick({ acceptNewWork: false })
      batch = []
      return report.forgeRequests?.rateLimits
    }
    return { h, clock, tick }
  }

  test('cooldown ticks and ticks touching other resources keep every last reading', async () => {
    const { clock, tick } = observed()
    expect(await tick([])).toBeUndefined()
    const first = clock().toISOString()
    expect(await tick([{ resource: 'core', remaining: 0 }])).toMatchObject([
      { resource: 'core', remaining: 0, observedAt: first },
    ])
    clock.advance(60_000)
    expect(await tick([])).toMatchObject([{ resource: 'core', remaining: 0, observedAt: first }])
    clock.advance(60_000)
    expect(await tick([{ resource: 'search', remaining: 7 }])).toMatchObject([
      { resource: 'core', observedAt: first },
      { resource: 'search', remaining: 7, observedAt: clock().toISOString() },
    ])
    // A fresher in-process observation replaces the carried one.
    expect(await tick([{ resource: 'core', remaining: 4999 }])).toMatchObject([
      { resource: 'core', remaining: 4999, observedAt: clock().toISOString() },
      { resource: 'search' },
    ])
  })

  test('readings stay bounded to eight resources and expire after a day', async () => {
    const { clock, tick } = observed()
    for (let n = 0; n < 9; n++) {
      await tick([{ resource: `r${n}`, remaining: n }])
      clock.advance(1000)
    }
    const bounded = await tick([])
    expect(bounded?.map((entry) => entry.resource)).toEqual([
      'r1',
      'r2',
      'r3',
      'r4',
      'r5',
      'r6',
      'r7',
      'r8',
    ])
    clock.advance(24 * 60 * 60 * 1000)
    expect(await tick([])).toBeUndefined()
  })
})

// ── Forge CI on finished leaves (§15.7) ─────────────────────────────────────

describe('forge CI observation on finished leaves', () => {
  const red = (...names: string[]): import('../ports/types').HeadChecks => ({
    kind: 'known',
    pending: false,
    failing: names.map((name) => ({ name, source: 'check-run', conclusion: 'failure' })),
  })
  const green: import('../ports/types').HeadChecks = { kind: 'known', pending: false, failing: [] }
  async function finished(h: Harness) {
    const slug = await seedAwaitingPr(h)
    h.forge.setPrState(1, { state: 'open', mergeable: true, headSha: PR.headSha })
    // Settle the pipeline before observing.
    await h.dispatcher.tick()
    expect((await readBuildFacts(h.store, slug)).value.state.pipelineSettled).toBeDefined()
    return slug
  }
  const ci = async (h: Harness, slug: string) =>
    (await h.store.getEvents(slug)).filter(
      (event) => event.type === 'pr.checks-failed' || event.type === 'pr.checks-cleared',
    )
  const janitor = async (h: Harness, slug: string) =>
    (await h.store.getEvents(slug)).filter((event) => event.type.startsWith('build.janitor-'))

  test('a red head records one failure; unchanged polls append nothing; a new failure adds one', async () => {
    const h = harness()
    const slug = await finished(h)
    h.forge.setHeadChecks(PR.headSha, red('unit'))
    await h.dispatcher.tick()
    await h.dispatcher.tick()
    await h.dispatcher.tick()
    const recorded = await ci(h, slug)
    expect(recorded.map((event) => event.type)).toEqual(['pr.checks-failed'])
    expect(recorded[0]!.actor).toEqual(DISPATCHER)
    expect(recorded[0]!.payload).toMatchObject({
      pr: 1,
      head: PR.headSha,
      buildHead: PR.headSha,
      checks: [{ name: 'unit' }],
      total: 1,
    })
    const state = (await readBuildFacts(h.store, slug)).value.state
    expect(buildNeedsAttention(await h.store.getEvents(slug), state)).toBe(true)
    h.forge.setHeadChecks(PR.headSha, red('unit', 'lint'))
    await h.dispatcher.tick()
    await h.dispatcher.tick()
    expect((await ci(h, slug)).map((event) => event.type)).toEqual([
      'pr.checks-failed',
      'pr.checks-failed',
    ])
    expect(await janitor(h, slug)).toEqual([])
  })

  const pending: import('../ports/types').HeadChecks = {
    kind: 'known',
    pending: true,
    failing: [],
  }
  for (const [label, checks, cause] of [
    ['passing', green, 'passing'],
    ['pending', pending, 'pending'],
  ] as const)
    test(`a ${label} head clears the failure once`, async () => {
      const h = harness()
      const slug = await finished(h)
      h.forge.setHeadChecks(PR.headSha, red('unit'))
      await h.dispatcher.tick()
      h.forge.setHeadChecks(PR.headSha, checks)
      await h.dispatcher.tick()
      await h.dispatcher.tick()
      const recorded = await ci(h, slug)
      expect(recorded.map((event) => event.type)).toEqual(['pr.checks-failed', 'pr.checks-cleared'])
      expect(recorded[1]!.payload).toEqual({ pr: 1, head: PR.headSha, cause })
      expect((await readBuildFacts(h.store, slug)).value.state.ciFailure).toBeUndefined()
    })

  test('a new live head clears the old failure; a red new head records one new failure', async () => {
    const h = harness()
    const slug = await finished(h)
    h.forge.setHeadChecks(PR.headSha, red('unit'))
    await h.dispatcher.tick()
    h.forge.setPrState(1, { state: 'open', mergeable: true, headSha: 'live-b' })
    h.forge.setHeadChecks('live-b', red('e2e'))
    await h.dispatcher.tick()
    await h.dispatcher.tick()
    const recorded = await ci(h, slug)
    expect(recorded.map((event) => event.type)).toEqual([
      'pr.checks-failed',
      'pr.checks-cleared',
      'pr.checks-failed',
    ])
    expect(recorded[1]!.payload).toEqual({ pr: 1, head: PR.headSha, cause: 'head-changed' })
    expect(recorded[2]!.payload).toMatchObject({
      head: 'live-b',
      buildHead: PR.headSha,
      checks: [{ name: 'e2e' }],
    })
    const summary = (
      await listOperatorBuilds({ store: h.store, repo: REPO, scope: 'active', now: h.clock() })
    ).find((entry) => entry.slug === slug)
    expect(summary?.ciFailure?.text).toContain('live PR head differs from build head head-1')
  })

  // f_487f301a: an old head's failure never survives an unreadable new head.
  // A green new head likewise clears the old failure with `head-changed` only.
  for (const variant of ['green', 'forbidden', 'rate-limited', 'truncated', 'missing'] as const)
    test(`red A then live B with ${variant} checks clears A and claims nothing`, async () => {
      const h = harness()
      const slug = await finished(h)
      h.forge.setHeadChecks(PR.headSha, red('unit'))
      await h.dispatcher.tick()
      h.forge.setPrState(1, { state: 'open', mergeable: true, headSha: 'live-b' })
      if (variant === 'green') h.forge.setHeadChecks('live-b', green)
      else if (variant === 'forbidden')
        h.forge.setHeadChecks('live-b', new Error('GitHub 403: Resource not accessible'))
      else if (variant === 'rate-limited')
        h.forge.setHeadChecks(
          'live-b',
          new ForgeFailure('limit', {
            kind: 'rate-limited',
            resetAt: '2099-01-01T00:00:00.000Z',
          }),
        )
      else if (variant === 'truncated')
        h.forge.setHeadChecks('live-b', { kind: 'unknown', reason: 'truncated' })
      else Object.defineProperty(h.forge, 'inspectHeadChecks', { value: undefined })
      await h.dispatcher.tick()
      await h.dispatcher.tick()
      await h.dispatcher.tick()
      const recorded = await ci(h, slug)
      expect(recorded.map((event) => [event.type, event.payload])).toEqual([
        ['pr.checks-failed', expect.objectContaining({ head: PR.headSha })],
        ['pr.checks-cleared', { pr: 1, head: PR.headSha, cause: 'head-changed' }],
      ])
      const state = (await readBuildFacts(h.store, slug)).value.state
      expect(state.ciFailure).toBeUndefined()
      const summary = (
        await listOperatorBuilds({ store: h.store, repo: REPO, scope: 'active', now: h.clock() })
      ).find((entry) => entry.slug === slug)
      expect(summary?.ciFailure).toBeUndefined()
      expect(await janitor(h, slug)).toEqual([])
    })

  // f_a51eae5c: the dedupe identity covers the complete failing set.
  test('swapping a failing check outside the preview records exactly one new failure', async () => {
    const h = harness()
    const slug = await finished(h)
    const names = Array.from({ length: 21 }, (_, i) => `check-${String(i).padStart(2, '0')}`)
    h.forge.setHeadChecks(PR.headSha, red(...names))
    await h.dispatcher.tick()
    h.forge.setHeadChecks(PR.headSha, red(...names.slice(0, 20), 'check-zz'))
    await h.dispatcher.tick()
    await h.dispatcher.tick()
    const recorded = (await ci(h, slug)) as EventEnvelope<'pr.checks-failed'>[]
    expect(recorded.map((event) => event.type)).toEqual(['pr.checks-failed', 'pr.checks-failed'])
    expect(recorded[0]!.payload.checks).toEqual(recorded[1]!.payload.checks)
    expect(recorded[0]!.payload.total).toBe(21)
    expect(recorded[1]!.payload.digest).not.toBe(recorded[0]!.payload.digest)
  })

  for (const variant of ['rate-limited', 'forbidden', 'deferred', 'missing'] as const)
    test(`unknown CI (${variant}) records nothing, raises no janitor episode and blocks no landing`, async () => {
      const h = harness()
      const slug = await finished(h)
      const other = await seedAwaitingPr(h, 'other-leaf')
      if (variant === 'rate-limited')
        h.forge.setHeadChecks(
          PR.headSha,
          new ForgeFailure('limit', { kind: 'rate-limited', resetAt: '2099-01-01T00:00:00.000Z' }),
        )
      else if (variant === 'forbidden') h.forge.setHeadChecks(PR.headSha, new Error('GitHub 403'))
      else if (variant === 'deferred')
        h.forge.setHeadChecks(PR.headSha, new ForgeRequestDeferred('cooldown'))
      else Object.defineProperty(h.forge, 'inspectHeadChecks', { value: undefined })
      await h.dispatcher.tick()
      await h.dispatcher.tick()
      expect(await ci(h, slug)).toEqual([])
      expect(await janitor(h, slug)).toEqual([])
      expect(await janitor(h, other)).toEqual([])
      expect((await readBuildFacts(h.store, other)).value.state.pipelineSettled).toBeDefined()
    })

  test('a reconcile moving the build head hides the record before the durable clear', async () => {
    const h = harness()
    const slug = await finished(h)
    h.forge.setHeadChecks(PR.headSha, red('unit'))
    await h.dispatcher.tick()
    await h.store.append(slug, {
      actor: KERNEL,
      type: 'finalize.completed',
      payload: { pr: { ...PR, headSha: 'head-2' } },
    })
    const state = (await readBuildFacts(h.store, slug)).value.state
    expect(state.ciFailure).toBeDefined()
    const summary = (
      await listOperatorBuilds({ store: h.store, repo: REPO, scope: 'active', now: h.clock() })
    ).find((entry) => entry.slug === slug)
    expect(summary?.ciFailure).toBeUndefined()
  })
})

// #1069: attempts claim at their node's priority; the hours budget counts
// active hours, an exact union of execution intervals.
describe('optimization active hours and attempt priority', () => {
  const NODE = 'node-build'
  const PIN = 'a'.repeat(40)
  const day = (time: string) => `2026-07-16T${time}:00.000Z`
  const objective = (budget: { maxAttempts?: number; maxHours?: number }, concurrency = 2) => ({
    purpose: 'faster search',
    metric: {
      kind: 'command' as const,
      command: 'bun bench.ts',
      direction: 'minimize' as const,
      samples: 3,
      harness: ['bench/**'],
    },
    target: { epsilon: { absolute: 2 } },
    budget,
    stop: { mode: 'drain' as const },
    proposer: { concurrency },
  })

  async function openNode(
    h: Harness,
    opts: {
      budget?: { maxAttempts?: number; maxHours?: number }
      concurrency?: number
      priority?: TicketPriority
    } = {},
  ): Promise<void> {
    h.forge.seedBranch(`ab-node/${NODE}`, PIN)
    h.tickets.add(readyTicket('NODE', { kind: 'node', state: 'In Progress', title: 'node' }))
    const ticket = { source: 'fake', id: 'NODE', title: 'node' }
    await h.store.createBuild({ slug: NODE, repo: REPO, ticket, branch: `ab-node/${NODE}` })
    await h.store.append(NODE, {
      actor: DISPATCHER,
      type: 'build.created',
      payload: {
        ticket,
        repo: REPO,
        baseBranch: 'main',
        kind: 'node',
        ...createdPriorityFields(opts.priority ?? 'normal'),
      },
    })
    await h.store.append(NODE, {
      actor: DISPATCHER,
      type: 'optimization.objective-accepted',
      payload: {
        objective: objective(opts.budget ?? { maxHours: 100 }, opts.concurrency),
        revision: 1,
        harnessPin: PIN,
        specRev: 0,
      },
    })
    await h.store.append(NODE, { actor: DISPATCHER, type: 'node.opened', payload: { sha: PIN } })
    await h.store.append(NODE, {
      actor: KERNEL,
      type: 'optimization.baseline-measured',
      payload: { revision: 1, head: PIN, harnessPin: PIN, samples: 3, median: 50, spread: 0.5 },
    })
  }

  async function propose(h: Harness, ids: string[], tickets = ids.map((id) => `T-${id}`)) {
    await h.store.append(NODE, {
      actor: DISPATCHER,
      type: 'optimization.attempts-proposed',
      payload: {
        request: `r-${ids.join('-')}`,
        proposals: ids.map((id, index) => ({
          id,
          ticket: { source: 'fake', id: tickets[index]! },
          title: id,
          strategy: id,
        })),
      },
    })
  }

  /** An attempt's build, claimed and targeting the node. */
  const attemptBuild = (h: Harness, id: string) =>
    seedBuild(h, { slug: `attempt-${id}`, ticketId: `T-${id}`, baseBranch: `ab-node/${NODE}` })

  async function run(h: Harness, slug: string, instance: string, from: string, to?: string) {
    h.clock.set(day(from))
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'execution.started',
      payload: { provider: 'fake', workspaceRef: `/ws/${slug}`, instance },
    })
    if (to === undefined) return
    h.clock.set(day(to))
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'execution.ended',
      payload: { instance, workspaceRef: `/ws/${slug}`, outcome: 'completed' },
    })
  }

  /** One tick at `time`, in a fresh dispatcher over the same store. */
  async function tickAt(h: Harness, time: string, acceptNewWork = false) {
    h.clock.set(day(time))
    return harness({
      store: h.store,
      clock: h.clock,
      wrapTickets: () => h.tickets,
      dispatchForge: h.forge,
    }).dispatcher.tick({ acceptNewWork })
  }

  const nodeState = async (h: Harness) => (await readBuildFacts(h.store, NODE)).value.state
  const hours = async (h: Harness, time?: string) => {
    const { optimizationElapsedHours } = await import('../kernel/optimization')
    return optimizationElapsedHours(
      (await nodeState(h)).optimization!,
      new Date(time !== undefined ? day(time) : h.clock().toISOString()),
    )
  }
  const settle = (h: Harness, id: string, outcome: 'declined' | 'stopped' = 'declined') =>
    h.store.append(NODE, {
      actor: DISPATCHER,
      type: 'attempt.settled',
      payload: {
        attempt: {
          proposal: id,
          ticket: { source: 'fake', id: `T-${id}` },
          build: `attempt-${id}`,
        },
        outcome,
      },
    })

  describe('attempt claim tier', () => {
    const createdPriority = async (h: Harness, ticket: string) => {
      const slug = (await h.store.listBuilds()).find((record) => record.ticket?.id === ticket)?.slug
      return slug === undefined
        ? undefined
        : buildPriority((await readBuildFacts(h.store, slug)).value.state)
    }

    for (const capability of [true, false])
      for (const level of capability ? (['high', 'low'] as const) : (['urgent', 'low'] as const))
        test(`a ${level} node's attempt claims at ${level}${capability ? '' : ' on a source without priority'}`, async () => {
          const h = harness({
            toml: 'capacity = 2\n',
            ...(capability
              ? {}
              : {
                  wrapTickets: (source: FakeTicketSource) =>
                    new Proxy(source, {
                      get: (target, key, receiver) =>
                        key === 'priority' ? false : Reflect.get(target, key, receiver),
                    }),
                }),
          })
          h.clock.set(day('09:00'))
          await openNode(h, { priority: level, concurrency: 1 })
          h.tickets.add(readyTicket('OLD'))
          h.tickets.add(readyTicket('T-a', { target: 'NODE' }))
          await propose(h, ['a'])
          await h.dispatcher.tick()
          expect(await createdPriority(h, 'T-a')).toBe(level)
          expect(await createdPriority(h, 'OLD')).toBe('normal')
          expect(h.tickets.claims).toEqual(level === 'low' ? ['OLD', 'T-a'] : ['T-a', 'OLD'])
        })

    for (const level of ['urgent', 'high'] as const)
      test(`without the capability, a normal waiter defers to a ${level} node's ready attempt`, async () => {
        const h = harness({
          toml: 'capacity = 1\n',
          wrapTickets: (source: FakeTicketSource) =>
            new Proxy(source, {
              get: (target, key, receiver) =>
                key === 'priority' ? false : Reflect.get(target, key, receiver),
            }),
        })
        h.clock.set(day('09:00'))
        await openNode(h, { priority: level, concurrency: 1 })
        // A normal leaf whose answered escalation asks for a slot to resume.
        await h.tickets.create(
          { title: 'waiter', body: CONFORMING_BODY, labels: [] },
          { requestedId: 'T-waiter' },
        )
        await seedBuild(h, { slug: 'waiter', ticketId: 'T-waiter' })
        await firstRunEnded(h, 'waiter')
        await h.store.append('waiter', {
          actor: KERNEL,
          type: 'escalation.raised',
          payload: { id: 'esc-waiter', phase: 'implement', source: 'stall', question: 'why?' },
        })
        await h.store.append('waiter', {
          actor: humanActor('operator'),
          type: 'escalation.answered',
          payload: { id: 'esc-waiter', answer: 'retry', resolution: 'retry' },
        })
        h.tickets.add(readyTicket('T-a', { target: 'NODE' }))
        await propose(h, ['a'])
        await h.dispatcher.tick()
        expect(h.tickets.claims).toEqual(['T-a'])
        expect(await createdPriority(h, 'T-a')).toBe(level)
        expect(h.launches).not.toContain('waiter')
      })

    test('an older finished generation of the node ticket does not stop the tier (#1511)', async () => {
      const h = harness({ toml: 'capacity = 2\n' })
      // A finished earlier build for the node's ticket: tiers read open
      // nodes only, and an older generation never outranks the open node.
      h.clock.set(day('08:00'))
      await seedBuild(h, { slug: 'node-gen-0', ticketId: 'NODE' })
      await h.store.append('node-gen-0', {
        actor: DISPATCHER,
        type: 'build.completed',
        payload: { outcome: 'merged' },
      })
      h.clock.set(day('09:00'))
      await openNode(h, { priority: 'high', concurrency: 1 })
      h.tickets.add(readyTicket('OLD'))
      h.tickets.add(readyTicket('T-a', { target: 'NODE' }))
      await propose(h, ['a'])
      await h.dispatcher.tick()
      expect(await createdPriority(h, 'T-a')).toBe('high')
      expect(h.tickets.claims).toEqual(['T-a', 'OLD'])
    })

    test("a normal node's attempt keeps the source's order", async () => {
      const h = harness({ toml: 'capacity = 1\n' })
      h.clock.set(day('09:00'))
      await openNode(h, { concurrency: 1 })
      h.tickets.add(readyTicket('OLD'))
      h.tickets.add(readyTicket('T-a', { target: 'NODE' }))
      await propose(h, ['a'])
      await h.dispatcher.tick()
      expect(await createdPriority(h, 'OLD')).toBe('normal')
      expect(await createdPriority(h, 'T-a')).toBeUndefined()
    })

    test('a node priority change reaches attempts claimed afterwards only', async () => {
      const h = harness({ toml: 'capacity = 4\n' })
      h.clock.set(day('09:00'))
      await openNode(h, { concurrency: 4 })
      h.tickets.add(readyTicket('T-a', { target: 'NODE' }))
      await propose(h, ['a'])
      await h.dispatcher.tick()
      expect(await createdPriority(h, 'T-a')).toBe('normal')
      await h.store.append(NODE, {
        actor: humanActor('operator'),
        type: 'build.priority-set',
        payload: { priority: 'urgent' },
      })
      h.tickets.add(readyTicket('T-b', { target: 'NODE' }))
      await propose(h, ['b'])
      h.clock.advance(60_000)
      await h.dispatcher.tick()
      expect(await createdPriority(h, 'T-b')).toBe('urgent')
      expect(await createdPriority(h, 'T-a')).toBe('normal')
    })

    test('at full capacity an urgent attempt waits as urgent demand and preempts nothing', async () => {
      const h = harness({ toml: 'capacity = 1\n' })
      h.clock.set(day('09:00'))
      await seedBuild(h, { slug: 'slot-holder', ticketId: 'HOLD' })
      await h.store.claimLease('slot-holder', 'runner-hold', 365 * 24 * 60 * 60_000)
      await openNode(h, { priority: 'urgent', concurrency: 1 })
      h.tickets.add(readyTicket('T-a', { target: 'NODE' }))
      await propose(h, ['a'])
      await h.dispatcher.tick()
      expect(await createdPriority(h, 'T-a')).toBeUndefined()
      const scan = (await h.store.getRepoEvents!(REPO)).findLast(
        (event) => event.type === 'dispatcher.ticket-scan-completed',
      )
      expect(scan?.payload).toMatchObject({ urgentWaiting: 1 })
      const holder = await h.store.getEvents('slot-holder')
      expect(holder.some((event) => event.type === 'build.abort-requested')).toBe(false)
    })
  })

  describe('active hours', () => {
    test('queued and parked time is never charged; running time is', async () => {
      const h = harness()
      h.clock.set(day('08:00'))
      await openNode(h)
      await propose(h, ['a'])
      // Queued for capacity: no build, hours of ticks.
      for (const time of ['09:00', '11:00', '13:00', '15:00']) await tickAt(h, time)
      expect(await hours(h)).toBe(0)
      await attemptBuild(h, 'a')
      await run(h, 'attempt-a', 'i1', '15:30')
      await tickAt(h, '16:00')
      expect(await hours(h)).toBe(0.5)
      // An escalation parks it: the runner ends its execution.
      h.clock.set(day('16:30'))
      await h.store.append('attempt-a', {
        actor: DISPATCHER,
        type: 'execution.ended',
        payload: { instance: 'i1', workspaceRef: '/ws/attempt-a', outcome: 'completed' },
      })
      await h.store.append('attempt-a', {
        actor: KERNEL,
        type: 'escalation.raised',
        payload: { id: 'esc-1', phase: 'plan', source: 'agent', question: 'which?' },
      })
      for (const time of ['17:00', '19:00', '21:00']) await tickAt(h, time)
      expect(await hours(h)).toBe(1)
    })

    test('a run that starts and ends between two ticks is charged exactly', async () => {
      const h = harness()
      h.clock.set(day('08:00'))
      await openNode(h)
      await propose(h, ['a'])
      await attemptBuild(h, 'a')
      await tickAt(h, '09:00')
      await run(h, 'attempt-a', 'i1', '10:00', '10:40')
      await tickAt(h, '13:00')
      expect(await hours(h)).toBeCloseTo(40 / 60, 10)
      // The acknowledgment let the build's value drop what the node recorded.
      const { readExecutionIntervals } = await import('../store/reduced-reads')
      expect((await readExecutionIntervals(h.store, 'attempt-a')).value).toMatchObject({
        count: 2,
        acknowledged: 2,
        facts: [],
      })
      await tickAt(h, '14:00')
      expect(await hours(h)).toBeCloseTo(40 / 60, 10)
    })

    test('runs during dispatcher downtime are all charged by a fresh dispatcher', async () => {
      const h = harness()
      h.clock.set(day('08:00'))
      await openNode(h)
      await propose(h, ['a'])
      await attemptBuild(h, 'a')
      await run(h, 'attempt-a', 'i1', '10:00', '10:30')
      await run(h, 'attempt-a', 'i2', '11:00', '11:20')
      await tickAt(h, '15:00')
      expect(await hours(h)).toBeCloseTo(50 / 60, 10)
    })

    test('overlapping attempt runs are counted once', async () => {
      const h = harness()
      h.clock.set(day('08:00'))
      await openNode(h)
      await propose(h, ['a', 'b'])
      await attemptBuild(h, 'a')
      await attemptBuild(h, 'b')
      await run(h, 'attempt-a', 'i1', '10:00')
      await run(h, 'attempt-b', 'j1', '10:30')
      h.clock.set(day('11:00'))
      await h.store.append('attempt-a', {
        actor: DISPATCHER,
        type: 'execution.ended',
        payload: { instance: 'i1', workspaceRef: '/ws/attempt-a', outcome: 'completed' },
      })
      h.clock.set(day('11:30'))
      await h.store.append('attempt-b', {
        actor: DISPATCHER,
        type: 'execution.ended',
        payload: { instance: 'j1', workspaceRef: '/ws/attempt-b', outcome: 'completed' },
      })
      await tickAt(h, '12:00')
      expect(await hours(h)).toBe(1.5)
    })

    test('an attempt that settles before the next tick is charged to its real end', async () => {
      const h = harness()
      h.clock.set(day('08:00'))
      await openNode(h)
      await propose(h, ['a', 'b'])
      await attemptBuild(h, 'a')
      await run(h, 'attempt-a', 'i1', '10:00')
      await tickAt(h, '10:05')
      h.clock.set(day('11:00'))
      await h.store.append('attempt-a', {
        actor: DISPATCHER,
        type: 'execution.ended',
        payload: { instance: 'i1', workspaceRef: '/ws/attempt-a', outcome: 'completed' },
      })
      h.clock.set(day('11:01'))
      await settle(h, 'a')
      // Never observed before its settlement: tracked through it.
      await attemptBuild(h, 'b')
      await run(h, 'attempt-b', 'j1', '12:00', '12:30')
      h.clock.set(day('12:31'))
      await settle(h, 'b')
      expect((await nodeState(h)).optimization!.clock.builds).toEqual({
        'attempt-a': 1,
        'attempt-b': 0,
      })
      await tickAt(h, '15:00')
      expect(await hours(h)).toBe(1.5)
      // Both builds are fully accounted and no attempt runs on them: released.
      expect((await nodeState(h)).optimization!.clock.builds).toEqual({})
      await tickAt(h, '16:00')
      expect(await hours(h)).toBe(1.5)
    })

    test("a fresh node's first attempt that settles before any observation is charged", async () => {
      const h = harness()
      h.clock.set(day('08:00'))
      await openNode(h)
      // The first pass starts the node's clock before it can file an attempt.
      await tickAt(h, '08:01')
      const started = (await h.store.getEvents(NODE)).filter(
        (event) => event.type === 'optimization.activity-recorded',
      )
      expect(started.map((event) => event.payload)).toEqual([
        { facts: [], accounted: {}, watermark: day('08:00'), starts: true },
      ])
      await propose(h, ['a'])
      await attemptBuild(h, 'a')
      await run(h, 'attempt-a', 'i1', '10:00', '10:40')
      // Declined while no dispatcher observed it.
      h.clock.set(day('10:41'))
      await settle(h, 'a')
      expect((await nodeState(h)).optimization!.clock.builds).toEqual({ 'attempt-a': 0 })
      await tickAt(h, '13:00')
      expect(await hours(h)).toBeCloseTo(40 / 60, 10)
      expect((await nodeState(h)).optimization!.clock.builds).toEqual({})
    })

    test('the hours budget stops the node on active hours only', async () => {
      const h = harness()
      h.clock.set(day('00:00'))
      await openNode(h, { budget: { maxHours: 1 } })
      await propose(h, ['a', 'b'])
      for (const time of ['02:00', '06:00', '10:00']) await tickAt(h, time)
      expect((await nodeState(h)).optimization!.stopped).toBeUndefined()
      await attemptBuild(h, 'a')
      await run(h, 'attempt-a', 'i1', '10:00')
      await tickAt(h, '10:05')
      await tickAt(h, '10:59')
      expect((await nodeState(h)).optimization!.stopped).toBeUndefined()
      await tickAt(h, '11:00')
      expect((await nodeState(h)).optimization!.stopped).toMatchObject({ cause: 'budget' })
      // The next pass settles the clock at the stop.
      await tickAt(h, '11:05')
      const clock = (await nodeState(h)).optimization!.clock
      expect(clock).toMatchObject({ settled: true, stoppedAt: day('11:00') })
      expect(await hours(h, '23:00')).toBe(1)
    })
  })

  test('the activity pass has bounded reads at 100 and 100000 node events', async () => {
    const h = harness()
    h.clock.set(day('08:00'))
    await openNode(h, { concurrency: 1 })
    await propose(h, ['a'])
    const attempt = await attemptBuild(h, 'a')
    await tickAt(h, '08:01')
    await tickAt(h, '08:02')
    let instance = 0
    const append = (type: 'execution.started' | 'execution.ended') => async () => {
      if (type === 'execution.started') instance += 1
      await h.store.append(attempt, {
        actor: DISPATCHER,
        type,
        payload:
          type === 'execution.started'
            ? { provider: 'fake', workspaceRef: `/ws/${attempt}`, instance: `i${instance}` }
            : { instance: `i${instance}`, workspaceRef: `/ws/${attempt}`, outcome: 'completed' },
      } as EventWrite)
    }
    const activity = {
      build: attempt,
      start: append('execution.started'),
      end: append('execution.ended'),
      between: async () => {
        await append('execution.started')()
        await append('execution.ended')()
      },
      pad: async (count: number) => {
        const polling = (await readBuildFacts(h.store, NODE)).value.state.nodePolling!
        for (let index = 0; index < count; index++)
          await h.store.append(attempt, {
            actor: DISPATCHER,
            type: 'node.poll-checked',
            payload: {
              activityKey: polling.activityKey,
              unchangedSince: polling.unchangedSince,
              nodeIdleAfterSeconds: polling.nodeIdleAfterSeconds,
              nodeIdlePollSeconds: polling.nodeIdlePollSeconds,
            },
          })
      },
    }
    // The attempt has run and been padded before either length is measured,
    // so both lengths start from the same shape.
    await activity.between()
    await activity.pad(1)
    await tickAt(h, '08:03')
    const { nodePollingReadBudget } = await import('../testing/reduced-read-budget')
    await nodePollingReadBudget({
      store: h.store as MemoryBuildStore,
      slug: NODE,
      advance: (ms) => h.clock.advance(ms),
      tick: () =>
        harness({
          store: h.store,
          clock: h.clock,
          wrapTickets: () => h.tickets,
          dispatchForge: h.forge,
        }).dispatcher.tick({ acceptNewWork: false }),
      activity,
    })
    // Every run was charged, and nothing else.
    expect(await hours(h)).toBeGreaterThan(0)
  }, 300_000)

  describe('stop settlement', () => {
    const operatorStop = async (h: Harness, time: string) => {
      const { stopObjective } = await import('../operator/optimization')
      h.clock.set(day(time))
      await stopObjective({ store: h.store, repo: REPO, slug: NODE, user: 'ada' })
    }

    test('an attempt that ended before an operator stop is charged to its end, not the stop', async () => {
      const h = harness()
      h.clock.set(day('08:00'))
      await openNode(h)
      await propose(h, ['a'])
      await attemptBuild(h, 'a')
      await run(h, 'attempt-a', 'i1', '10:00')
      await tickAt(h, '10:05')
      h.clock.set(day('11:00'))
      await h.store.append('attempt-a', {
        actor: DISPATCHER,
        type: 'execution.ended',
        payload: { instance: 'i1', workspaceRef: '/ws/attempt-a', outcome: 'completed' },
      })
      await operatorStop(h, '15:00')
      // Already constant before the settlement: the open run ends at the stop.
      expect(await hours(h, '15:00')).toBe(5)
      expect(await hours(h, '23:00')).toBe(5)
      const { objectiveSummary } = await import('../cli/dashboard/objective-row')
      expect(objectiveSummary(await nodeState(h), new Date(day('23:00')))?.settling).toBe(true)
      await tickAt(h, '15:05')
      expect((await nodeState(h)).optimization!.clock.settled).toBe(true)
      expect(await hours(h, '15:05')).toBe(1)
      // Never changes again, across ticks and a later run.
      await run(h, 'attempt-a', 'i2', '16:00', '17:00')
      for (const time of ['18:00', '20:00']) await tickAt(h, time)
      expect(await hours(h)).toBe(1)
      // Every surface reports the same frozen value.
      const { objectiveView } = await import('../operator/optimization')
      const state = await nodeState(h)
      const later = new Date(day('23:59'))
      expect(objectiveView(NODE, state.optimization!, later).progress.elapsedHours).toBe(1)
      expect(objectiveView(NODE, state.optimization!, later).progress.settling).toBeUndefined()
      expect(objectiveSummary(state, later)).toMatchObject({ elapsedHours: 1 })
      expect(objectiveSummary(state, later)?.settling).toBeUndefined()
    })

    test('a run entirely between the last pass and an operator stop is fully counted', async () => {
      const h = harness()
      h.clock.set(day('08:00'))
      await openNode(h)
      await propose(h, ['a', 'b'])
      await attemptBuild(h, 'a')
      await run(h, 'attempt-a', 'i1', '10:00', '11:00')
      await tickAt(h, '11:30')
      expect(await hours(h)).toBe(1)
      await attemptBuild(h, 'b')
      await run(h, 'attempt-b', 'j1', '12:00', '13:00')
      await operatorStop(h, '15:00')
      expect(await hours(h)).toBe(1)
      await tickAt(h, '15:05')
      expect(await hours(h)).toBe(2)
    })

    test('a run straddling the stop is clipped there; facts after it are ignored', async () => {
      const h = harness()
      h.clock.set(day('08:00'))
      await openNode(h)
      await propose(h, ['c'])
      await attemptBuild(h, 'c')
      await run(h, 'attempt-c', 'k1', '14:00')
      await tickAt(h, '14:05')
      await operatorStop(h, '15:00')
      h.clock.set(day('16:00'))
      await h.store.append('attempt-c', {
        actor: DISPATCHER,
        type: 'execution.ended',
        payload: { instance: 'k1', workspaceRef: '/ws/attempt-c', outcome: 'completed' },
      })
      await run(h, 'attempt-c', 'k2', '16:10', '16:50')
      await tickAt(h, '17:00')
      expect((await nodeState(h)).optimization!.clock.settled).toBe(true)
      expect(await hours(h)).toBe(1)
    })

    test('an exhausted stop settles the same way', async () => {
      const h = harness()
      h.clock.set(day('08:00'))
      await openNode(h, { concurrency: 4 })
      await propose(h, ['a'])
      await attemptBuild(h, 'a')
      await run(h, 'attempt-a', 'i1', '09:00')
      await tickAt(h, '09:05')
      for (const request of ['e1', 'e2'])
        await h.store.append(NODE, {
          actor: DISPATCHER,
          type: 'optimization.attempts-proposed',
          payload: { request, proposals: [], reason: 'nothing left' },
        })
      await tickAt(h, '10:00')
      expect((await nodeState(h)).optimization!.stopped).toMatchObject({ cause: 'exhausted' })
      await tickAt(h, '10:05')
      expect((await nodeState(h)).optimization!.clock.settled).toBe(true)
      expect(await hours(h, '23:00')).toBe(1)
    })
  })
})

test('hosted identity projection rides janitor visits within the pass budget (#1520)', async () => {
  await identityCoverageReadBudget()
}, 120_000)
