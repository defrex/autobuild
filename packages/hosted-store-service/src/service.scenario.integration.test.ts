import { MemoryTicketPolicyStore } from '@defrex/autobuild-postgres-store/ticket-policy'
import { testCredentials } from './testing/credentials'
import { testProjects } from './testing/projects'
import { afterEach, expect, test } from 'bun:test'
import { existsSync } from 'node:fs'
import { writeFile } from 'node:fs/promises'
import { join } from 'node:path'
import { createTerminalModeController } from '@defrex/autobuild/testing'
import { abDispatch } from '@defrex/autobuild/testing'
import { agentActor, KERNEL } from '@defrex/autobuild/testing'
import { createTicketSource } from '@defrex/autobuild/testing'
import { FakeTicketSource } from '@defrex/autobuild/plugin-sdk'
import type { Ticket, TicketSource } from '@defrex/autobuild/plugin-sdk'
import { spawnExec } from '@defrex/autobuild/testing'
import { OperatorApiClient } from './operator-api'
import { RemoteBuildStore, mintToken } from '@defrex/autobuild/remote-store'
import {
  CONFIG_TOML,
  git,
  happyHandlers,
  makeHarness,
  readyTicket,
  typesOf,
  type E2eHarness,
} from '@defrex/autobuild/testing'
import { createHostedStoreService } from './service'
import { createStoreServer } from './remote-store-server'

const harnesses: E2eHarness[] = []
afterEach(async () => {
  while (harnesses.length > 0) await harnesses.pop()!.cleanup()
})

test('AB_STORE/AB_TOKEN drive dispatch and every phase through the hosted service', async () => {
  const projects = testProjects([])
  const requests: Array<{ method: string; path: string; authorization: string | null }> = []
  let serviceUrl = ''
  let serviceToken = ''
  const serviceSecret = 'integration-signing-secret'
  const credentials = testCredentials(projects).store
  let ticketToken = ''
  let hostedTickets: TicketSource | undefined
  const ticketBackend = new FakeTicketSource([
    { ...readyTicket('T-1'), blockedBy: ['T-blocker'] },
    readyTicket('T-blocker', { state: 'Triage', title: 'Dependency' }),
  ])
  const hostedConfig = CONFIG_TOML.replace(
    'source = "file"',
    'source = "hosted"\nteamKey = "ENG"',
  ).replace('capacity = 2', 'capacity = 2\nforge = "local-git"')
  const h = await makeHarness({
    handlers: happyHandlers(),
    ticketSource: ticketBackend,
    configToml: `${hostedConfig}\n[[landing]]\nmode = "consent"\n`,
    localGitForge: true,
    processCli: true,
    storeAdapter: async (backing) => {
      const service = createHostedStoreService({
        logRequest: () => {},
        openTicketPolicy: async () => new MemoryTicketPolicyStore(),
        openProjectRegistry: async () => projects,
        openCredentials: async () => credentials,
        env: {
          AB_STORE_SECRET: serviceSecret,
          AB_POSTGRES_URL: 'postgres://injected/test',
          AB_BLOB_BACKEND: 's3',
          AB_S3_BUCKET: 'injected',
          AB_S3_REGION: 'us-east-1',
          AB_S3_ACCESS_KEY_ID: 'injected',
          AB_S3_SECRET_ACCESS_KEY: 'injected',
        },
        openStore: async () => backing,
        sourceFor: () => ticketBackend,
      })
      const server = Bun.serve({
        hostname: '127.0.0.1',
        port: 0,
        fetch: (request) => {
          requests.push({
            method: request.method,
            path: new URL(request.url).pathname,
            authorization: request.headers.get('authorization'),
          })
          return service.fetch(request)
        },
      })
      serviceUrl = `http://127.0.0.1:${server.port}`
      serviceToken = mintToken(serviceSecret, {
        version: 1,
        ownerAdmin: { user: 'owner:fixture' },
        exp: Date.now() + 60 * 60 * 1000,
      })
      return {
        store: new RemoteBuildStore({ url: serviceUrl, token: serviceToken }),
        storeRef: serviceUrl,
        token: serviceToken,
        cleanup: async () => server.stop(true),
      }
    },
  })
  harnesses.push(h)
  await projects.add(h.origin, 'fixture')
  ticketToken = (await credentials.issue(h.origin, 'fixture')).token

  const {
    store: _store,
    storeRef: _storeRef,
    token: _token,
    tickets: _tickets,
    ...ports
  } = h.wiring
  const dispatch = () =>
    abDispatch({
      targetRepo: h.origin,
      env: { AB_STORE: serviceUrl, AB_TOKEN: serviceToken },
      exec: spawnExec,
      stdout: () => {},
      stderr: () => {},
      once: true,
      plain: true,
      nonStoreWire: async (config, opts, state, plugins) => {
        hostedTickets = await createTicketSource(
          config.tickets,
          { ...opts.env, AB_TOKEN: ticketToken },
          state.repo,
          state.localStateRoot,
          plugins,
        )
        return { ...ports, tickets: hostedTickets }
      },
    })

  // The first real dispatch tick reaches the hosted source, closes the
  // dependency graph, and leaves the blocked ticket unclaimed.
  await dispatch()
  expect(ticketBackend.claims).not.toContain('T-1')
  expect(requests.some((entry) => entry.path === '/tickets/dependency-states')).toBe(true)

  // Completing the dependency through HTTP makes the next tick claim,
  // comment on, and ultimately complete the target through the same service.
  if (hostedTickets === undefined) throw new Error('hosted ticket source was not constructed')
  await hostedTickets.transition('T-blocker', 'Done')
  h.clock.advance(60_000)
  await dispatch()
  const events = await h.events('add-rate-limiting')
  expect(h.cliErrors).toEqual([])
  expect(typesOf(events)).toContain('finalize.completed')
  expect(ticketBackend.claims).toContain('T-1')
  expect(ticketBackend.comments).toEqual([
    { id: 'T-1', body: 'build add-rate-limiting dispatched' },
  ])
  // A second ready ticket with an invalid spec exercises the dispatcher's
  // hosted comment + handback transition path without launching another build.
  ticketBackend.add(readyTicket('T-handback', { body: 'not a conforming spec' }))
  h.clock.advance(60_000)
  await dispatch()
  expect(ticketBackend.comments.some((comment) => comment.id === 'T-handback')).toBe(true)
  expect(ticketBackend.transitions).toContainEqual({ id: 'T-handback', state: 'triage' })
  expect(requests.some((entry) => entry.method === 'POST' && entry.path.endsWith('/events'))).toBe(
    true,
  )
  expect(
    requests.some((entry) => entry.method === 'POST' && entry.path.endsWith('/artifacts')),
  ).toBe(true)
  expect(
    requests
      .filter((entry) => entry.path !== '/health')
      .every((entry) => entry.authorization?.startsWith('Bearer ')),
  ).toBe(true)
  for (const journal of h.agents.sessions.values()) {
    expect(journal.opts.env.AB_STORE).toBe(serviceUrl)
    expect(journal.opts.env.AB_TOKEN).not.toBe(serviceToken)
    const claims = JSON.parse(
      Buffer.from(journal.opts.env.AB_TOKEN!.split('.')[0]!, 'base64url').toString(),
    )
    expect(claims.delegation.kind).toBe('build-phase')
  }
  expect(existsSync(join(h.origin, '.autobuild'))).toBe(false)

  // The terminal-owning parent and its real supervised child both reopen the
  // service from the environment. No work is ready, so a production runtime
  // can safely own this dashboard tick without invoking an external agent.
  await writeFile(
    join(h.origin, 'autobuild.toml'),
    hostedConfig.replace('runtime = "scripted"', 'runtime = "pi"'),
  )
  let dashboardOutput = ''
  const dashboardWrite = (chunk: string): void => {
    dashboardOutput += chunk
  }
  const requestCountBeforeDashboard = requests.length
  await abDispatch({
    targetRepo: h.origin,
    env: { AB_STORE: serviceUrl, AB_TOKEN: ticketToken },
    exec: spawnExec,
    stdout: () => {},
    stderr: () => {},
    once: true,
    terminal: {
      write: dashboardWrite,
      modes: createTerminalModeController(dashboardWrite, dashboardWrite),
      columns: 100,
      rows: 30,
      interactive: true,
    },
    input: { start: () => () => {} },
  })
  const dashboardRequests = requests.slice(requestCountBeforeDashboard)
  expect(dashboardOutput).toContain('add-rate-limiting')
  const repoEvents = await h.store.getRepoEvents(h.origin)
  // Plain --once passes journal their own synthesized runs now; the supervised
  // kernel child's run is the one whose pid is not this process.
  const dashboardRun = repoEvents.findLast(
    (event) => event.type === 'dispatcher.run-started' && event.payload.pid !== process.pid,
  )
  expect(dashboardRun?.type).toBe('dispatcher.run-started')
  if (dashboardRun?.type !== 'dispatcher.run-started') throw new Error('missing dashboard run')
  expect(dashboardRun.payload.pid).not.toBe(process.pid)
  expect(repoEvents.some((event) => event.type === 'dispatcher.tick-completed')).toBe(true)
  expect(
    dashboardRequests.some(
      (entry) => entry.path === `/repos/${encodeURIComponent(h.origin)}/open-builds`,
    ),
  ).toBe(true)
  expect(
    dashboardRequests.some(
      (entry) =>
        entry.method === 'POST' && entry.path.includes('/repos/') && entry.path.endsWith('/events'),
    ),
  ).toBe(true)

  // Exercise the operator surface through the actual Bun listener, not only
  // the host-neutral in-process Fetch composition.
  const operatorToken = mintToken(serviceSecret, {
    version: 1,
    internalOperator: { user: 'HTTP Operator', repo: h.origin },
    exp: Date.now() + 60_000,
  })
  const operator = new OperatorApiClient({ url: serviceUrl, token: operatorToken })
  await projects.add(h.origin, 'fixture')
  const operatorDashboard = await operator.dashboard(h.origin)
  expect(operatorDashboard.model.repo).toBe(h.origin)
  expect(operatorDashboard.model.builds.some((build) => build.slug === 'add-rate-limiting')).toBe(
    true,
  )
  expect(await operator.repositoryStatus(h.origin)).toMatchObject({ repo: h.origin })
  expect(await operator.harvestStatus(h.origin)).toMatchObject({ repo: h.origin })
  await operator.setIntake(h.origin, false)
  expect((await h.store.getRepoEvents(h.origin)).at(-1)).toMatchObject({
    actor: { kind: 'human', user: 'HTTP Operator' },
    type: 'dispatcher.intake-set',
    payload: { enabled: false },
  })

  const answerSlug = 'operator-answer'
  await h.store.createBuild({
    slug: answerSlug,
    repo: h.origin,
    ticket: { source: 'fake', id: 'T-operator' },
  })
  await h.store.append(answerSlug, {
    actor: KERNEL,
    type: 'runner.attached',
    payload: { instance: 'operator-runner', host: 'integration-host' },
  })
  const oldSpec = await h.store.putArtifact(answerSlug, { kind: 'spec', content: 'old spec' })
  await h.store.append(answerSlug, {
    actor: agentActor('spec', 'operator-spec-session'),
    type: 'spec.authored',
    payload: {
      artifact: { kind: oldSpec.kind, rev: oldSpec.revision },
      session: 'operator-spec-session',
    },
  })
  await h.store.append(answerSlug, {
    actor: agentActor('implement', 'operator-implement-session'),
    type: 'escalation.raised',
    payload: {
      id: 'operator-escalation',
      phase: 'implement',
      round: 1,
      source: 'agent',
      question: 'Replace the spec?',
    },
  })
  const replacement = [
    '# Replacement',
    '',
    '## Acceptance criteria',
    '- The listener path revises this build.',
    '',
    '## Out of scope',
    '- Nothing else.',
    '',
  ].join('\n')
  await operator.answer(h.origin, answerSlug, {
    resolution: 'revise-spec',
    origin: 'body',
    body: replacement,
  })
  const revised = await operator.downloadArtifact(h.origin, answerSlug, 'spec', 1)
  expect(new TextDecoder().decode(revised.content)).toBe(replacement)
  expect((await h.store.getEvents(answerSlug)).filter((event) => event.seq > 3)).toEqual(
    expect.arrayContaining([
      expect.objectContaining({
        actor: { kind: 'human', user: 'HTTP Operator' },
        type: 'escalation.answered',
      }),
      expect.objectContaining({ type: 'spec.revised' }),
    ]),
  )

  const rejectedScopes = [
    mintToken(serviceSecret, {
      operator: true,
      session: '*',
      exp: Date.now() + 60000,
    }),
    mintToken(serviceSecret, {
      build: answerSlug,
      session: '*',
      exp: Date.now() + 60_000,
    }),
    mintToken(serviceSecret, {
      resource: { kind: 'repo', id: h.origin },
      session: '*',
      exp: Date.now() + 60_000,
    }),
  ]
  for (const token of rejectedScopes) {
    const error = await new OperatorApiClient({ url: serviceUrl, token })
      .repositoryStatus(h.origin)
      .catch((caught) => caught)
    expect(error).toMatchObject({ status: 401, kind: 'auth' })
  }

  const badToken = mintToken('wrong-secret', {
    version: 1,
    ownerAdmin: { user: 'owner:fixture' },
    exp: Date.now() + 60_000,
  })
  await expect(
    abDispatch({
      targetRepo: h.origin,
      env: { AB_STORE: serviceUrl, AB_TOKEN: badToken },
      exec: spawnExec,
      stdout: () => {},
      stderr: () => {},
      once: true,
      terminal: {
        write: () => {},
        modes: createTerminalModeController(
          () => {},
          () => {},
        ),
        columns: 100,
        rows: 30,
        interactive: true,
      },
      input: { start: () => () => {} },
    }),
  ).rejects.toThrow(/credential format changed/)
  expect(existsSync(join(h.origin, '.autobuild'))).toBe(false)
}, 20_000)

test('local build history stays local while hosted tickets drive intake, blockers, claims and completion', async () => {
  const ticketBackend = new FakeTicketSource([
    { ...readyTicket('T-1'), blockedBy: ['T-blocker'] },
    readyTicket('T-blocker', { state: 'Triage', title: 'Dependency' }),
  ])
  const ticketStore = new (await import('@defrex/autobuild/plugin-sdk')).MemoryBuildStore()
  const projects = testProjects([])
  const credentials = testCredentials(projects).store
  const requests: string[] = []
  const service = createHostedStoreService({
    logRequest: () => {},
    env: {
      AB_STORE_SECRET: 'secret',
      AB_POSTGRES_URL: 'postgres://unused/test',
      AB_BLOB_BACKEND: 's3',
      AB_S3_BUCKET: 'unused',
      AB_S3_REGION: 'us-east-1',
      AB_S3_ACCESS_KEY_ID: 'unused',
      AB_S3_SECRET_ACCESS_KEY: 'unused',
    },
    openStore: async () => ticketStore,
    openProjectRegistry: async () => projects,
    openCredentials: async () => credentials,
    openTicketPolicy: async () => new MemoryTicketPolicyStore(),
    sourceFor: () => ticketBackend,
  })
  const server = Bun.serve({
    port: 0,
    fetch: (request) => {
      requests.push(new URL(request.url).pathname)
      return service.fetch(request)
    },
  })
  try {
    const configToml = CONFIG_TOML.replace(
      'source = "file"',
      `source = "hosted"\nteamKey = "ENG"\nurl = "${server.url.origin}"\ndoneState = "Done"`,
    )
    const h = await makeHarness({
      handlers: happyHandlers(),
      ticketSource: ticketBackend,
      configToml,
    })
    harnesses.push(h)
    await projects.add(h.remote, 'fixture')
    const { token } = await credentials.issue(h.remote, 'fixture')
    const { HostedTicketSource } = await import('@defrex/autobuild/hosted-tickets')
    const tickets = new HostedTicketSource({ url: server.url.origin, token, teamKey: 'ENG' })
    await tickets.synchronizePolicy({
      version: 1,
      tickets: {
        source: 'hosted',
        teamKey: 'ENG',
        readyState: h.config.tickets.readyState,
        triageState: 'triage',
        claimedState: 'doing',
        doneState: 'Done',
        createState: 'triage',
        proposalState: 'triage',
      },
    })
    const dispatch = () =>
      abDispatch({
        targetRepo: h.origin,
        env: {},
        exec: spawnExec,
        stdout: () => {},
        stderr: () => {},
        once: true,
        plain: true,
        wire: async () => ({ ...h.wiring, tickets }),
      })
    await dispatch()
    expect(ticketBackend.claims).not.toContain('T-1')
    await tickets.transition('T-blocker', 'Done')
    h.clock.advance(60_000)
    await dispatch()
    expect(ticketBackend.claims).toContain('T-1')
    expect(typesOf(await h.events('add-rate-limiting'))).toContain('finalize.completed')
    expect(h.cliErrors).toEqual([])
    expect(await ticketStore.listBuilds()).toEqual([])
    expect(await ticketStore.getRepo(h.origin)).toBeNull()
    expect(
      requests.every((path) => path.startsWith('/tickets/') || path.includes('/assets/')),
    ).toBe(true)
  } finally {
    server.stop(true)
    await ticketStore.close()
  }
})

test('hosted urgent ready work is claimed first', async () => {
  // U1 is filed last; with two free slots the hosted listing still yields it first.
  const ticketBackend = new FakeTicketSource([
    readyTicket('N1', { title: 'First normal' }),
    readyTicket('N2', { title: 'Second normal' }),
    { ...readyTicket('U1', { title: 'Urgent fix' }), priority: 'urgent' },
  ])
  const ticketStore = new (await import('@defrex/autobuild/plugin-sdk')).MemoryBuildStore()
  const projects = testProjects([])
  const credentials = testCredentials(projects).store
  const service = createHostedStoreService({
    logRequest: () => {},
    env: {
      AB_STORE_SECRET: 'secret',
      AB_POSTGRES_URL: 'postgres://unused/test',
      AB_BLOB_BACKEND: 's3',
      AB_S3_BUCKET: 'unused',
      AB_S3_REGION: 'us-east-1',
      AB_S3_ACCESS_KEY_ID: 'unused',
      AB_S3_SECRET_ACCESS_KEY: 'unused',
    },
    openStore: async () => ticketStore,
    openProjectRegistry: async () => projects,
    openCredentials: async () => credentials,
    openTicketPolicy: async () => new MemoryTicketPolicyStore(),
    sourceFor: () => ticketBackend,
  })
  const server = Bun.serve({ port: 0, fetch: service.fetch })
  try {
    const configToml = CONFIG_TOML.replace(
      'source = "file"',
      `source = "hosted"\nteamKey = "ENG"\nurl = "${server.url.origin}"\ndoneState = "Done"`,
    )
    expect(configToml).toContain('capacity = 2')
    const h = await makeHarness({
      handlers: happyHandlers(),
      ticketSource: ticketBackend,
      configToml,
    })
    harnesses.push(h)
    await projects.add(h.remote, 'fixture')
    const { token } = await credentials.issue(h.remote, 'fixture')
    const { HostedTicketSource } = await import('@defrex/autobuild/hosted-tickets')
    const tickets = new HostedTicketSource({ url: server.url.origin, token, teamKey: 'ENG' })
    await tickets.synchronizePolicy({
      version: 1,
      tickets: {
        source: 'hosted',
        teamKey: 'ENG',
        readyState: h.config.tickets.readyState,
        triageState: 'triage',
        claimedState: 'doing',
        doneState: 'Done',
        createState: 'triage',
        proposalState: 'triage',
      },
    })
    await abDispatch({
      targetRepo: h.origin,
      env: {},
      exec: spawnExec,
      stdout: () => {},
      stderr: () => {},
      once: true,
      plain: true,
      wire: async () => ({ ...h.wiring, tickets }),
    })
    expect(ticketBackend.claims).toEqual(['U1', 'N1'])
    expect((await ticketBackend.get('N2'))?.state).toBe('Ready')
    expect(h.cliErrors).toEqual([])
  } finally {
    server.stop(true)
    await ticketStore.close()
  }
})

test('a project-credential node keeps its ab-node/ branch through creation, opening and child targeting', async () => {
  // Every store request carries the project-owner token, so the dispatcher's
  // creates take the server-allocated identity path under test.
  const projects = testProjects([])
  const { store: credentials, auth } = testCredentials(projects)
  let projectToken = ''
  const h = await makeHarness({
    localGitForge: true,
    handlers: happyHandlers(),
    tickets: [
      { ...readyTicket('NODE', { title: 'Integration node' }), kind: 'node' },
      { ...readyTicket('CHILD', { title: 'Child change' }), target: 'NODE' },
    ],
    storeAdapter: async (backing) => {
      const server = createStoreServer({ store: backing, auth })
      const fetchFn = (async (input: string | URL | Request, init?: RequestInit) =>
        server.fetch(
          new Request(input, {
            ...init,
            headers: {
              ...(init?.headers as Record<string, string>),
              authorization: `Bearer ${projectToken}`,
            },
          }),
        )) as typeof fetch
      return {
        store: new RemoteBuildStore({ url: 'http://store', fetchFn }),
        storeRef: 'http://store',
      }
    },
  })
  harnesses.push(h)
  await projects.add(h.origin, 'fixture')
  projectToken = (await credentials.issue(h.origin, 'fixture')).token

  await h.dispatcher.tick()
  const node = (await h.store.listBuilds()).find((r) => r.ticket?.id === 'NODE')!
  expect(node.slug).toMatch(/-[a-f0-9]{24}$/)
  expect(node.branch).toBe(`ab-node/${node.slug}`)
  const nodeEvents = await h.events(node.slug)
  expect(nodeEvents.find((e) => e.type === 'build.created')?.payload).toMatchObject({
    kind: 'node',
  })
  expect(nodeEvents.find((e) => e.type === 'node.opening')?.payload).toMatchObject({
    branch: node.branch,
  })
  expect(typesOf(nodeEvents)).toContain('node.opened')
  await git(['rev-parse', '--verify', `refs/heads/${node.branch}`], h.origin)

  h.clock.advance(60_000)
  await h.dispatcher.tick()
  const child = (await h.store.listBuilds()).find((r) => r.ticket?.id === 'CHILD')!
  expect(child.branch).toBe(`ab/${child.slug}`)
  expect(child.slug).toMatch(/-[a-f0-9]{24}$/)
  expect(
    (await h.events(child.slug)).find((e) => e.type === 'build.created')?.payload,
  ).toMatchObject({ baseBranch: node.branch })
  // Publication and recovery read the record; a fresh read returns the same identity.
  expect((await h.store.getBuild(node.slug))?.branch).toBe(node.branch)
})

/** A project-credential dispatch whose next `POST /builds` commits on the
 * server and then loses its response. `legacy` emulates a service that
 * predates keyed creation: it strips the key and the capability. */
async function lostCreationHarness(tickets: Ticket[], opts: { legacy?: boolean } = {}) {
  const projects = testProjects([])
  const { store: credentials, auth } = testCredentials(projects)
  let projectToken = ''
  const loss = { next: false }
  const h = await makeHarness({
    localGitForge: true,
    handlers: happyHandlers(),
    tickets,
    storeAdapter: async (backing) => {
      const server = createStoreServer({ store: backing, auth })
      const fetchFn = (async (input: string | URL | Request, init?: RequestInit) => {
        const path = new URL(String(input)).pathname
        let body = init?.body
        if (opts.legacy && path === '/builds' && init?.method === 'POST') {
          const { creationKey: _, ...rest } = JSON.parse(String(body))
          body = JSON.stringify(rest)
        }
        const response = await server.fetch(
          new Request(input, {
            ...init,
            ...(body === undefined ? {} : { body }),
            headers: {
              ...(init?.headers as Record<string, string>),
              authorization: `Bearer ${projectToken}`,
            },
          }),
        )
        if (opts.legacy && path === '/health') {
          const { capabilities: _, ...health } = (await response.json()) as Record<string, unknown>
          return Response.json(health)
        }
        if (loss.next && path === '/builds' && init?.method === 'POST' && response.ok) {
          loss.next = false
          throw new Error('create response lost')
        }
        return response
      }) as typeof fetch
      return {
        // Without retries: a retried keyed create adopts its own build in the
        // client (client.test.ts), so these cases pin the dispatcher's durable
        // recovery for a creation the retries could not settle.
        store: new RemoteBuildStore({ url: 'http://store', fetchFn, retry: false }),
        storeRef: 'http://store',
      }
    },
  })
  harnesses.push(h)
  await projects.add(h.origin, 'fixture')
  projectToken = (await credentials.issue(h.origin, 'fixture')).token
  const repoEvents = async (type: string) =>
    (await h.store.getRepoEvents(h.origin)).filter((event) => event.type === type)
  return { h, loss, repoEvents }
}

for (const kind of ['work', 'node'] as const) {
  test(`a lost project-credential ${kind} creation response recovers its one canonical build`, async () => {
    const ticket = { ...readyTicket('T-1'), ...(kind === 'node' ? { kind } : {}) } as Ticket
    const { h, loss, repoEvents } = await lostCreationHarness([ticket])
    loss.next = true
    await expect(h.dispatcher.tick()).rejects.toThrow('create response lost')
    const [selected] = await repoEvents('ticket-preparation.creation-selected')
    const { slug: proposed, creationKey } = selected!.payload as {
      slug: string
      creationKey?: string
    }
    expect(creationKey).toBeDefined()
    const [build] = await h.store.listBuilds()
    // The originating defect: the server allocated a slug other than the
    // proposed one, which alone reads as absent. Before keyed creation that
    // absence handed the claimed ticket back to Ready for a second build.
    expect(build!.slug).not.toBe(proposed)
    expect(await h.wiring.store.getBuild(proposed)).toBeNull()
    expect(build!.branch).toBe(`${kind === 'node' ? 'ab-node' : 'ab'}/${build!.slug}`)
    expect(
      (await repoEvents('ticket-preparation.resolved')).map((event) => event.payload),
    ).toMatchObject([{ outcome: 'owned' }])
    expect(h.tickets.transitions).toEqual([])

    for (let i = 0; i < 3; i++) {
      h.clock.advance(60_000)
      await h.dispatcher.tick()
    }
    expect((await h.store.listBuilds()).map((record) => record.slug)).toEqual([build!.slug])
    expect(typesOf(await h.events(build!.slug))).toContain(
      kind === 'node' ? 'node.opened' : 'spec.imported',
    )
    expect(h.tickets.claims).toEqual(['T-1'])
    expect(h.tickets.transitions).toEqual([])
  })
}

test('a pre-upgrade unkeyed attempt on an allocating service ends with an unknown outcome', async () => {
  const { h, repoEvents } = await lostCreationHarness([readyTicket('T-1')])
  const ticket = { source: 'fake', id: 'T-1', title: 'Add rate limiting' }
  // Created before keyed creation: a random server slug the attempt never recorded.
  const created = await h.wiring.store.createBuild({
    slug: 'add-rate-limiting',
    repo: h.origin,
    ticket,
    branch: 'ab/add-rate-limiting',
  })
  expect(created.slug).not.toBe('add-rate-limiting')
  await h.store.ensureRepo(h.origin)
  await h.tickets.claim('T-1')
  for (const [type, extra] of [
    ['ticket-preparation.intended', { readyState: 'Ready', claimedState: 'Doing' }],
    ['ticket-preparation.claimed', {}],
    ['ticket-preparation.creation-selected', { slug: 'add-rate-limiting' }],
  ] as const)
    await h.store.appendRepo(h.origin, {
      actor: { kind: 'dispatcher' },
      type,
      payload: { attempt: 'prep_legacy', ticket, ...extra },
    } as Parameters<typeof h.store.appendRepo>[1])
  const report = await h.dispatcher.tick({ acceptNewWork: false })
  expect(report.janitorDiagnostics).toEqual([expect.stringContaining('Creation outcome unknown')])
  for (let i = 0; i < 2; i++) {
    h.clock.advance(60_000)
    expect((await h.dispatcher.tick({ acceptNewWork: false })).janitorDiagnostics).toEqual([])
  }
  expect((await h.tickets.get('T-1'))?.state).toBe('Doing')
  expect(h.tickets.transitions).toEqual([])
  expect(await h.store.listBuilds()).toHaveLength(1)
  expect(await repoEvents('ticket-preparation.resolved')).toHaveLength(1)
})

test('a service that strips the creation key leaves a lost creation explicitly unknown', async () => {
  const { h, loss, repoEvents } = await lostCreationHarness([readyTicket('T-1')], {
    legacy: true,
  })
  loss.next = true
  await expect(h.dispatcher.tick()).rejects.toThrow('create response lost')
  const [selected] = await repoEvents('ticket-preparation.creation-selected')
  expect(selected?.payload).not.toHaveProperty('creationKey')
  const [resolution] = await repoEvents('ticket-preparation.resolved')
  expect(resolution?.payload).toMatchObject({
    outcome: 'abandoned',
    reason: expect.stringContaining('Creation outcome unknown'),
  })
  for (let i = 0; i < 3; i++) {
    h.clock.advance(60_000)
    await h.dispatcher.tick()
  }
  expect(await h.store.listBuilds()).toHaveLength(1)
  expect(h.tickets.claims).toEqual(['T-1'])
  expect(h.tickets.transitions).toEqual([])
})

test("a concurrent keyed attempt for the same ticket never adopts another attempt's build", async () => {
  const { h, loss, repoEvents } = await lostCreationHarness([readyTicket('T-1')])
  loss.next = true
  await expect(h.dispatcher.tick()).rejects.toThrow('create response lost')
  const [build] = await h.store.listBuilds()
  const [selected] = await repoEvents('ticket-preparation.creation-selected')
  const ticket = { source: 'fake', id: 'T-1', title: 'Add rate limiting' }
  for (const [type, extra] of [
    ['ticket-preparation.intended', { readyState: 'Ready', claimedState: 'Doing' }],
    [
      'ticket-preparation.creation-selected',
      { slug: (selected!.payload as { slug: string }).slug, creationKey: 'prep_other' },
    ],
  ] as const)
    await h.store.appendRepo(h.origin, {
      actor: { kind: 'dispatcher' },
      type,
      payload: { attempt: 'prep_other', ticket, ...extra },
    } as Parameters<typeof h.store.appendRepo>[1])
  await h.dispatcher.tick({ acceptNewWork: false })
  const other = (await repoEvents('ticket-preparation.resolved')).find(
    (event) => (event.payload as { attempt: string }).attempt === 'prep_other',
  )
  // Confirmed absence at its own identities: no adoption, and its unconfirmed
  // claim leaves the first attempt's claimed ticket alone.
  expect(other?.payload).toMatchObject({
    outcome: 'abandoned',
    reason: expect.stringContaining('Claim outcome uncertain'),
  })
  expect((await h.store.listBuilds()).map((record) => record.slug)).toEqual([build!.slug])
  expect(h.tickets.transitions).toEqual([])
})
