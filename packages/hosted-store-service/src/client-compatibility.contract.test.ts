import * as store120 from './compatibility-fixtures/store-v1.2.0'
import * as store130 from './compatibility-fixtures/store-v1.3.0'
import * as currentWire from '@defrex/autobuild/remote-store'
import { RELEASED_CLIENTS, supportedPublishedLines } from '@defrex/autobuild/remote-store'
import { MemoryTicketPolicyStore } from '@defrex/autobuild-postgres-store/ticket-policy'
import { DISPATCHER, parseConfig } from '@defrex/autobuild/testing'
import { testCredentials } from './testing/credentials'
import { testProjects } from './testing/projects'
import { expect, test } from 'bun:test'
import { MemoryBuildStore, FakeTicketSource } from '@defrex/autobuild/plugin-sdk'
import {
  mintToken,
  AUTOBUILD_VERSION,
  RELEASE_LINE_PROTOCOLS,
  RemoteBuildStore,
  REMOTE_STORE_PROTOCOL_VERSION,
  classifyClient,
  supportedClientRange,
  AUTOBUILD_VERSION_HEADER,
  REMOTE_STORE_PROTOCOL_VERSION_HEADER,
} from '@defrex/autobuild/remote-store'
import { createStoreServer } from './remote-store-server'
import { createTicketServer } from './ticket-server'
import { createOperatorServer } from './operator-server'
import { createHostedStoreService } from './service'
import * as storeWire from './compatibility-fixtures/store-v0.9'
import * as ticketWire from './compatibility-fixtures/tickets-v0.9'
import * as ticket12 from './compatibility-fixtures/tickets-v0.12'
import * as ticket13 from './compatibility-fixtures/tickets-v0.13'
import * as ticket120 from './compatibility-fixtures/tickets-v1.2'
import * as ticket111 from './compatibility-fixtures/tickets-v1.11'
import * as ticket114 from './compatibility-fixtures/tickets-v1.14'
import { listOperatorTickets } from '@defrex/autobuild/operator'
import { withPaging } from './testing/paged-fake'
import {
  HostedTicketPagingError,
  HostedTicketSource,
  TICKET_COMPLETION_HEADER,
  TICKET_PAGING_HEADER,
  TICKET_PAGING_CAPABILITY,
  TICKET_SEARCH_HEADER,
  TICKET_SEARCH_CAPABILITY,
  TICKET_ISSUE_LINKS_HEADER,
  TICKET_PRIORITY_HEADER,
  TICKET_PRIORITY_LEVELS_HEADER,
  TicketIssueLinksUnsupported,
  TicketPriorityUnsupported,
} from '@defrex/autobuild/hosted-tickets'
import * as operatorWire from './compatibility-fixtures/operator-v0.9'

const secret = 'historical-contract'
const token = mintToken(secret, {
  version: 1,
  ownerAdmin: { user: 'owner:fixture' },
  exp: Date.now() + 600_000,
})
const admin = mintToken(secret, {
  version: 1,
  ownerAdmin: { user: 'owner:fixture' },
  exp: Date.now() + 600_000,
})
const operator = mintToken(secret, {
  version: 1,
  internalOperator: { user: 'historical', repo: 'repo' },
  exp: Date.now() + 600_000,
})
function request(
  path: string,
  version: string,
  body?: unknown,
  bearer = admin,
  protocol = version.split('.').slice(0, 2).join('.') ===
  AUTOBUILD_VERSION.split('.').slice(0, 2).join('.')
    ? REMOTE_STORE_PROTOCOL_VERSION
    : (RELEASE_LINE_PROTOCOLS[version.split('.').slice(0, 2).join('.')] ?? 'unrecorded'),
) {
  return new Request(`https://test${path}`, {
    method: body === undefined ? 'GET' : 'POST',
    headers: {
      authorization: `Bearer ${bearer}`,
      [AUTOBUILD_VERSION_HEADER]: version,
      [REMOTE_STORE_PROTOCOL_VERSION_HEADER]: protocol,
      'content-type': 'application/json',
    },
    ...(body === undefined ? {} : { body: JSON.stringify(body) }),
  })
}

// Negotiate against the installed release's window so these contracts hold on
// both sides of a minor bump.
const clientWindow = supportedClientRange()
const isSupported = (version: string) => classifyClient(version, clientWindow) === 'supported'
const advertised = RELEASED_CLIENTS.filter((entry) =>
  supportedPublishedLines(AUTOBUILD_VERSION, Date.parse('2026-10-30T00:00:00Z')).includes(
    `${entry.version.split('.').slice(0, 2).join('.')}.0`,
  ),
).flatMap((entry) => [entry.version, entry.version.replace(/\d+$/, '999')])
// Lines whose clients decode with the frozen v0.9 baseline (see the fixtures README).
const frozenBaseline = ['0.9.0', '0.10.0'].filter(isSupported)

for (const version of [
  ...advertised,
  '1.1.99',
  '1.1.0-beta.1',
  '1.0.0',
  '0.99.0',
  clientWindow.maxVersionExclusive,
  'invalid',
]) {
  test(`all gates negotiate ${version} before backend effects`, async () => {
    const supported = isSupported(version)
    const store = new MemoryBuildStore()
    await store.ensureRepo('https://github.com/acme/compat')
    const config = parseConfig(
      '[tickets]\nsource = "hosted"\nteamKey = "ENG"\nreadyState = "Ready"\n[verify]\nsteps = []\n[finalize]\nsteps = []',
    )
    const { verify, finalize, ...root } = config
    const artifact = await store.putRepoArtifact('https://github.com/acme/compat', {
      kind: 'dispatcher-effective-config',
      content: JSON.stringify({
        ...root,
        verify: { steps: verify.steps },
        finalize: { steps: finalize.steps },
      }),
    })
    await store.appendRepo('https://github.com/acme/compat', {
      actor: DISPATCHER,
      type: 'dispatcher.run-started',
      payload: {
        run: 'compat',
        pid: 1,
        effectiveConfig: { kind: artifact.kind, rev: artifact.revision },
        roleWarnings: [],
      },
    })
    const standalone = createStoreServer({ store, secret })
    let ticketCalls = 0
    const tickets = createTicketServer({
      secret,
      sourceFor: () => {
        ticketCalls++
        return new FakeTicketSource()
      },
    })
    const operators = createOperatorServer({ store, secret, projects: testProjects(['repo']) })
    let opens = 0
    const composed = createHostedStoreService({
      logRequest: () => {},
      openTicketPolicy: async () => new MemoryTicketPolicyStore(),
      openProjectRegistry: async () => testProjects(['repo', 'https://github.com/acme/compat']),
      env: {
        AB_STORE_SECRET: secret,
        AB_POSTGRES_URL: 'postgres://unused/test',
        AB_BLOB_BACKEND: 's3',
        AB_S3_BUCKET: 'unused',
        AB_S3_REGION: 'us-east-1',
        AB_S3_ACCESS_KEY_ID: 'unused',
        AB_S3_SECRET_ACCESS_KEY: 'unused',
      },
      sourceFor: () => new FakeTicketSource(),
      openStore: async () => {
        opens++
        return store
      },
    })
    let createdCount = 0
    for (const server of [standalone, composed]) {
      expect(
        (
          await server.fetch(
            request('/builds', version, { slug: `demo-${createdCount++}`, repo: 'repo' }),
          )
        ).status,
      ).toBe(supported ? 201 : 409)
    }
    expect(opens).toBe(supported ? 1 : 0)
    expect(
      (
        await tickets.fetch(
          request(
            '/tickets/list-ready',
            version,
            { context: { teamKey: 'ENG' }, input: {} },
            token,
          ),
        )
      ).status,
    ).toBe(supported ? 200 : 409)
    expect(ticketCalls).toBe(supported ? 1 : 0)
    expect(
      (
        await composed.fetch(
          request(
            '/tickets/list-ready',
            version,
            { context: { teamKey: 'ENG', repo: 'https://github.com/acme/compat' }, input: {} },
            token,
          ),
        )
      ).status,
    ).toBe(supported ? 200 : 409)
    expect(
      (
        await composed.fetch(
          request('/operator/v1/repos/repo/builds', version, undefined, operator),
        )
      ).status,
    ).toBe(supported ? 200 : 409)

    expect(
      (
        await operators.fetch(
          request('/operator/v1/repos/repo/builds', version, undefined, operator),
        )
      ).status,
    ).toBe(supported ? 200 : 409)
    expect((await standalone.fetch(request('/sessions/missing', version))).status).toBe(
      supported ? 200 : 409,
    )
    if (supported) {
      expect(
        (
          await tickets.fetch(
            request('/tickets/list-ready', version, { context: { teamKey: 'ENG' }, input: {} }, ''),
          )
        ).status,
      ).toBe(401)
      expect(
        (await operators.fetch(request('/operator/v1/repos/repo/builds', version, undefined, '')))
          .status,
      ).toBe(401)
      expect((await standalone.fetch(request('/builds', version, undefined, ''))).status).toBe(401)
      expect(
        (await standalone.fetch(request('/builds', version, undefined, admin, '99'))).status,
      ).toBe(409)
    }
  })
}

for (const version of frozenBaseline) {
  test(`frozen ${version} ticket requests and strict decoders survive current fields`, async () => {
    const source = new FakeTicketSource()
    const server = createTicketServer({ secret, sourceFor: () => source })
    const call = async (
      operation: keyof typeof ticketWire.hostedTicketRequestSchemas,
      input: unknown,
    ) => {
      const body = ticketWire.hostedTicketRequestSchemas[operation].parse({
        context: { teamKey: 'ENG' },
        input,
      })
      const response = await server.fetch(request(`/tickets/${operation}`, version, body, token))
      expect(response.ok).toBe(true)
      return response.json()
    }
    const created = ticketWire.ticketWireSchema.parse(
      await call('create', { draft: { title: 'Old client', body: '# Spec' } }),
    )
    const id = created.ref.id
    const parent = await source.create({ title: 'Parent', body: 'Body', kind: 'node' })
    await source.update(id, { kind: 'node', target: parent.ref.id })
    ticketWire.ticketWireSchema.parse(await call('get', { id }))
    ticketWire.ticketListingWireSchema.parse(await call('list-ready', {}))
    ticketWire.successWireSchema.parse(await call('update', { id, patch: { title: 'Updated' } }))
    expect(await source.get(id)).toMatchObject({ kind: 'node', target: parent.ref.id })
    ticketWire.successWireSchema.parse(await call('comment', { id, body: 'hello' }))
    ticketWire.claimWireSchema.parse(await call('claim', { id }))
    const blocker = ticketWire.ticketWireSchema.parse(
      await call('create', { draft: { title: 'Blocker', body: '' } }),
    )
    ticketWire.successWireSchema.parse(await call('add-blocker', { id, blockerId: blocker.ref.id }))
    ticketWire.dependencyStatesWireSchema.parse(
      await call('dependency-states', { ids: [id, blocker.ref.id] }),
    )
    ticketWire.successWireSchema.parse(
      await call('remove-blocker', { id, blockerId: blocker.ref.id }),
    )
    ticketWire.successWireSchema.parse(await call('transition', { id, state: 'Done' }))
    const current = await server.fetch(
      request('/tickets/get', '0.11.0', { context: { teamKey: 'ENG' }, input: { id } }, token),
    )
    expect(await current.json()).toHaveProperty('resolved', true)
    // Prove that projection, rather than permissive fixture decoding, enables compatibility.
    expect(ticketWire.ticketWireSchema.safeParse({ ...created, resolved: true }).success).toBe(
      false,
    )
  })

  test(`frozen ${version} store envelopes, artifacts, events, leases and digests`, async () => {
    const store = new MemoryBuildStore()
    const server = createStoreServer({ store, secret })
    const call = async (path: string, body?: unknown) => {
      const response = await server.fetch(request(path, version, body))
      if (!response.ok) throw new Error(`${path}: ${response.status} ${await response.text()}`)
      expect(response.ok).toBe(true)
      return response.json()
    }
    storeWire.buildRecordWireSchema.parse(
      await call('/builds', storeWire.newBuildBodySchema.parse({ slug: 'demo', repo: 'repo' })),
    )
    storeWire.eventEnvelopeWireSchema.parse(
      await call('/builds/demo/events', {
        actor: { kind: 'dispatcher' },
        type: 'build.created',
        payload: {
          ticket: { source: 'file', id: 'T-1' },
          repo: 'repo',
          baseBranch: 'main',
          target: { ticket: { source: 'file', id: 'N-1' }, build: 'demo-node' },
        },
      }),
    )
    expect(storeWire.eventListSchema.parse(await call('/builds/demo/events?since=0'))).toHaveLength(
      1,
    )
    const meta = storeWire.artifactMetaWireSchema.parse(
      await call('/builds/demo/artifacts', { kind: 'spec', contentBase64: 'aGVsbG8=' }),
    )
    expect(
      storeWire.artifactGetResponseSchema.parse(
        await call(`/builds/demo/artifacts?kind=spec&rev=${meta.revision}`),
      ),
    ).toHaveProperty('contentBase64', 'aGVsbG8=')
    expect(
      storeWire.okResponseSchema.parse(
        await call('/builds/demo/lease/claim', { holder: 'old', ttlMs: 10000 }),
      ).ok,
    ).toBe(true)
    expect(
      storeWire.okResponseSchema.parse(
        await call('/builds/demo/lease/heartbeat', { holder: 'old' }),
      ).ok,
    ).toBe(true)
    storeWire.okResponseSchema.parse(await call('/builds/demo/lease/release', { holder: 'old' }))
    storeWire.repositoryRecordWireSchema.parse(await call('/repos', { repo: 'repo' }))
    storeWire.repositoryEventEnvelopeWireSchema.parse(
      await call('/repos/repo/events', {
        actor: { kind: 'human', user: 'old' },
        type: 'dispatcher.intake-set',
        payload: { enabled: true },
      }),
    )
    storeWire.repositoryEventListSchema.parse(await call('/repos/repo/events?since=0'))
    await store.append('demo', {
      actor: { kind: 'dispatcher' },
      type: 'integration.landed',
      payload: {
        operation: 'audit-op',
        head: 'head',
        landed: 'landed',
        provenance: 'kernel',
        verified: true,
        fenced: false,
      },
    })
    const digests = await call('/repos/repo/build-digests')
    expect(digests[0]).not.toHaveProperty('integrationAuditPending')
    // The additive node targets reach every client; frozen schemas ignore them.
    expect(digests[0]).toHaveProperty('nodeTargets', ['demo-node'])
    storeWire.buildDigestListSchema.parse(digests)
    const session = storeWire.sessionRecordWireSchema.parse(
      await call('/repos/repo/sessions', { repo: 'repo', operator: 'old' }),
    )
    storeWire.sessionRecordWireSchema.parse(await call(`/sessions/${session.id}`))
    storeWire.sessionEventEnvelopeWireSchema.parse(
      await call(`/sessions/${session.id}/events`, {
        actor: { kind: 'human', user: 'old' },
        type: 'message.posted',
        payload: { text: 'Historical session' },
      }),
    )
    expect(
      storeWire.sessionEventListSchema.parse(await call(`/sessions/${session.id}/events?since=0`)),
    ).toHaveLength(2)
    storeWire.repositoryArtifactMetaWireSchema.parse(
      await call('/repos/repo/artifacts', { kind: 'legacy', contentBase64: 'aGVsbG8=' }),
    )
    storeWire.repositoryArtifactGetResponseSchema.parse(
      await call('/repos/repo/artifacts?kind=legacy'),
    )
    storeWire.sessionArtifactMetaWireSchema.parse(
      await call(`/sessions/${session.id}/artifacts`, {
        kind: 'legacy',
        contentBase64: 'aGVsbG8=',
      }),
    )
    storeWire.sessionArtifactGetResponseSchema.parse(
      await call(`/sessions/${session.id}/artifacts?kind=legacy`),
    )
  })

  test(`historical ${version} operator read/control/error and generic tool contract`, async () => {
    const store = new MemoryBuildStore()
    const server = createOperatorServer({ store, secret, projects: testProjects(['repo']) })
    const read = await server.fetch(
      request('/operator/v1/repos/repo/builds', version, undefined, operator),
    )
    expect(read.status).toBe(200)
    expect(Array.isArray(await read.json())).toBe(true) // historical operator client casts successful JSON without a decoder
    const control = operatorWire.settingRequestSchema.parse({ enabled: false })
    const controlRequest = request(
      '/operator/v1/repos/repo/settings/intake',
      version,
      control,
      operator,
    )
    const response = await server.fetch(new Request(controlRequest, { method: 'PUT' }))
    expect(response.status).toBe(200)
    const denied = await server.fetch(
      request('/operator/v1/repos/repo/builds', version, undefined, ''),
    )
    operatorWire.operatorErrorSchema.parse(await denied.json())
    const tools = await server.fetch(
      request(
        '/operator/v1/repos/repo/tools/repository.status',
        version,
        { repo: 'repo' },
        operator,
      ),
    )
    expect(tools.status).toBe(200)
  })
}

for (const version of frozenBaseline) {
  test(`historical ${version} wire shapes accept opaque project credentials`, async () => {
    const repo = 'https://github.com/acme/compatibility'
    const projects = testProjects([repo])
    const { store: credentials, auth } = testCredentials(projects, secret)
    const { token } = await credentials.issue(repo, 'historical-owner')
    const store = new MemoryBuildStore()
    const server = createStoreServer({ store, secret, auth })
    const created = await server.fetch(
      request('/builds', version, { slug: 'fix-login', repo }, token),
    )
    expect(created.status).toBe(201)
    const record = storeWire.buildRecordWireSchema.parse(await created.json())
    expect(record.slug).toMatch(/^fix-login-/)
    expect(record.branch).toBe(`ab/${record.slug}`)
    const operators = createOperatorServer({ store, secret, projects, auth })
    expect(
      (
        await operators.fetch(
          request(
            `/operator/v1/repos/${encodeURIComponent(repo)}/builds`,
            version,
            undefined,
            token,
          ),
        )
      ).status,
    ).toBe(200)
    const tickets = createTicketServer({ secret, auth, sourceFor: () => new FakeTicketSource() })
    expect(
      (
        await tickets.fetch(
          request(
            '/tickets/list-ready',
            version,
            { context: { teamKey: 'ENG' }, input: {} },
            token,
          ),
        )
      ).status,
    ).toBe(200)
  })
}

for (const version of ['0.12.0', '0.13.0', '0.14.0'].filter(isSupported)) {
  test(`frozen ${version} strict ticket decoder preserves tree metadata behind projection`, async () => {
    const wire = version === '0.12.0' ? ticket12 : ticket13
    const source = new FakeTicketSource()
    const parent = await source.create({ title: 'Parent', body: 'Body', kind: 'node' })
    const node = await source.create(
      { title: 'Node', body: 'Body', kind: 'node', target: parent.ref.id },
      { idempotencyKey: 'adopt-node' },
    )
    const server = createTicketServer({ secret, sourceFor: () => source })
    const call = async (operation: 'create' | 'get' | 'update' | 'list-ready', input: unknown) => {
      const body = wire.hostedTicketRequestSchemas[operation].parse({
        context: { teamKey: 'ENG' },
        input,
      })
      const req = request(`/tickets/${operation}`, version, body, token)
      if (version !== '0.12.0') {
        req.headers.set('x-autobuild-ticket-revisions', '1')
        req.headers.set('x-autobuild-ticket-comments', '1')
      }
      const response = await server.fetch(req)
      expect(response.ok).toBe(true)
      return response.json()
    }
    wire.ticketWireSchema.parse(await call('get', { id: node.ref.id }))
    wire.ticketWireSchema.parse(
      await call('create', {
        draft: { title: 'Adopt', body: 'Body' },
        options: { idempotencyKey: 'adopt-node' },
      }),
    )
    wire.ticketListingWireSchema.parse(await call('list-ready', {}))
    wire.successWireSchema.parse(
      await call('update', { id: node.ref.id, patch: { title: 'Updated' } }),
    )
    expect(await source.get(node.ref.id)).toMatchObject({
      title: 'Updated',
      kind: 'node',
      target: parent.ref.id,
    })
  })
}

const frozenWire: Record<string, typeof store120> = { '1.2.0': store120, '1.3.0': store130 }
for (const publication of RELEASED_CLIENTS.filter((entry) => isSupported(entry.version))) {
  const version = publication.version
  // The checkout's own protocol line speaks the current decoders until a later
  // line changes the protocol and freezes them as a fixture.
  const wire =
    frozenWire[version] ??
    (publication.protocol === '6'
      ? store130
      : publication.protocol === REMOTE_STORE_PROTOCOL_VERSION
        ? currentWire
        : undefined)
  if (!wire) throw new Error(`missing supported wire fixture ${version}`)
  test(`published ${version} wire operations work against the current service`, async () => {
    const store = new MemoryBuildStore()
    const server = createStoreServer({
      store,
      identity: {
        autobuildVersion: AUTOBUILD_VERSION,
        protocolVersion: REMOTE_STORE_PROTOCOL_VERSION,
      },
    })
    const send = (path: string, body?: unknown) =>
      server.fetch(request(path, version, body, admin, publication.protocol!))
    const position = await send('/repos/repo/change-position')
    expect(position.status).toBe(200)
    expect(wire.repoChangePositionSchema.parse(await position.json())).toEqual({ position: '0' })
    await store.ensureRepo('repo')
    const claim = await send(
      '/repos/repo/lease/claim',
      wire.leaseClaimBodySchema.parse({ holder: 'published', ttlMs: 60_000 }),
    )
    expect(claim.status).toBe(200)
    expect(wire.okResponseSchema.parse(await claim.json()).ok).toBe(true)
    const heartbeat = await send(
      '/repos/repo/lease/heartbeat',
      wire.leaseHolderBodySchema.parse({ holder: 'published' }),
    )
    expect(wire.okResponseSchema.parse(await heartbeat.json()).ok).toBe(true)
    const tick = await send('/repos/repo/tick/begin', { holder: 'published' })
    expect(tick.status).toBe(200)
    expect(wire.beginRepoTickResponseSchema.parse(await tick.json())).toBeString()
    const highWater = await send('/repos/repo/high-water')
    expect(wire.repoHighWaterSchema.parse(await highWater.json())).toEqual({ seq: 0 })
    const release = await send('/repos/repo/lease/release', { holder: 'published' })
    expect(wire.okResponseSchema.parse(await release.json()).ok).toBe(true)
    for (const protocol of ['4', '5']) {
      const rejected = await server.fetch(
        request('/repos/repo/change-position', version, undefined, admin, protocol),
      )
      expect(rejected.status).toBe(409)
      expect(wire.errorBodySchema.parse(await rejected.json()).kind).toBe('conflict')
    }
  })
}

// Issue links need an explicit capability, so published 1.2–1.4 clients keep
// their strict historical ticket shape (frozen in tickets-v1.2.ts).
for (const publication of RELEASED_CLIENTS.filter((entry) => isSupported(entry.version))) {
  const version = publication.version
  test(`published ${version} ticket decoders survive stored issue links`, async () => {
    const source = new FakeTicketSource()
    const links = [
      { issue: 820, intent: 'refs' as const },
      { issue: 824, intent: 'closes' as const },
    ]
    const linked = await source.create(
      { title: 'Linked', body: 'Body', issueLinks: links },
      { idempotencyKey: 'adopt-linked' },
    )
    const server = createTicketServer({ secret, sourceFor: () => source })
    const call = async (operation: 'create' | 'get' | 'update' | 'list-ready', input: unknown) => {
      const body = ticket120.hostedTicketRequestSchemas[operation].parse({
        context: { teamKey: 'ENG' },
        input,
      })
      const req = request(`/tickets/${operation}`, version, body, token, publication.protocol!)
      req.headers.set(ticket120.TICKET_TREE_HEADER, ticket120.TICKET_TREE_CAPABILITY)
      req.headers.set(ticket120.TICKET_REVISIONS_HEADER, ticket120.TICKET_REVISIONS_CAPABILITY)
      req.headers.set(ticket120.TICKET_COMMENTS_HEADER, ticket120.TICKET_COMMENTS_CAPABILITY)
      const response = await server.fetch(req)
      expect(response.ok).toBe(true)
      return response.json()
    }
    const fetched = ticket120.ticketWireSchema.parse(await call('get', { id: linked.ref.id }))
    ticket120.ticketListingWireSchema.parse(await call('list-ready', {}))
    ticket120.ticketWireSchema.parse(
      await call('create', {
        draft: { title: 'Adopt', body: 'Body' },
        options: { idempotencyKey: 'adopt-linked' },
      }),
    )
    ticket120.successWireSchema.parse(
      await call('update', { id: linked.ref.id, patch: { title: 'Updated' } }),
    )
    expect(await source.get(linked.ref.id)).toMatchObject({ title: 'Updated', issueLinks: links })
    // Prove that projection, rather than permissive fixture decoding, enables compatibility.
    expect(ticket120.ticketWireSchema.safeParse({ ...fetched, issueLinks: links }).success).toBe(
      false,
    )
  })
}

// Blocker state needs an explicit capability, so published clients keep their
// strict historical dependency-state shape (frozen in tickets-v1.2.ts).
for (const publication of RELEASED_CLIENTS.filter((entry) => isSupported(entry.version))) {
  const version = publication.version
  test(`published ${version} dependency-state decoders never receive blocker state`, async () => {
    const source = new FakeTicketSource()
    const blocker = await source.create({ title: 'Blocker', body: 'Body' })
    const server = createTicketServer({ secret, sourceFor: () => source })
    const body = ticket120.hostedTicketRequestSchemas['dependency-states'].parse({
      context: { teamKey: 'ENG' },
      input: { ids: [blocker.ref.id, 'ENG-404'] },
    })
    const req = request('/tickets/dependency-states', version, body, token, publication.protocol!)
    req.headers.set(ticket120.TICKET_TREE_HEADER, ticket120.TICKET_TREE_CAPABILITY)
    const response = await server.fetch(req)
    expect(response.ok).toBe(true)
    const states = ticket120.dependencyStatesWireSchema.parse(await response.json())
    expect(states.map((state) => state.id)).toEqual([blocker.ref.id, 'ENG-404'])
    // Prove that projection, rather than permissive fixture decoding, enables compatibility.
    expect(
      ticket120.dependencyStateWireSchema.safeParse({ ...states[0], state: 'triage' }).success,
    ).toBe(false)
  })
}

// Policy roles need an explicit capability, so published clients keep their
// strict historical policy shape (frozen in tickets-v1.2.ts) on publish and read.
for (const publication of RELEASED_CLIENTS.filter((entry) => isSupported(entry.version))) {
  const version = publication.version
  test(`published ${version} policy publishes keep saved roles and reads omit them`, async () => {
    const repo = 'https://github.com/acme/compat'
    const policies = new MemoryTicketPolicyStore()
    const diagnostics: string[] = []
    const server = createTicketServer({
      secret,
      sourceFor: () => new FakeTicketSource(),
      policy: policies,
      diagnostic: (message) => diagnostics.push(message),
    })
    const base = {
      source: 'hosted' as const,
      teamKey: 'ENG',
      readyState: 'ready',
      triageState: 'triage',
      claimedState: 'doing',
      doneState: 'done',
      createState: 'triage',
      proposalState: 'triage',
    }
    await new HostedTicketSource({
      url: 'https://tickets.example',
      token: admin,
      repo,
      teamKey: 'ENG',
      fetchFn: (input, init) => server.fetch(new Request(input.toString(), init)),
    }).synchronizePolicy({
      version: 1,
      tickets: { ...base, backlogState: 'icebox', rejectedState: 'rejected' },
    })
    const send = async (input: unknown) => {
      const response = await server.fetch(
        request(
          '/tickets/policy',
          version,
          { context: { teamKey: 'ENG', repo }, input },
          admin,
          publication.protocol!,
        ),
      )
      expect(response.status).toBe(200)
      return response.json()
    }
    const frozen = (tickets: Partial<typeof base>) =>
      ticket120.hostedTicketPolicySchema.parse({ version: 1, tickets: { ...base, ...tickets } })
    ticket120.successWireSchema.parse(await send(frozen({ doneState: 'Done' })))
    expect((await policies.get(repo))?.tickets).toMatchObject({
      doneState: 'Done',
      backlogState: 'icebox',
      rejectedState: 'rejected',
    })
    // A published publish naming a saved role's state keeps the saved policy.
    ticket120.successWireSchema.parse(await send(frozen({ readyState: 'icebox' })))
    expect((await policies.get(repo))?.tickets).toMatchObject({
      readyState: 'ready',
      doneState: 'Done',
      backlogState: 'icebox',
    })
    expect(diagnostics).toEqual([
      `policy publication kept for ${repo}: legacy publish names readyState "icebox", which the saved backlogState holds`,
    ])
    const read = ticket120.hostedTicketPolicySchema.parse(await send(null))
    expect(read.tickets).toEqual({ ...base, doneState: 'Done' })
  })
}

// createLabels needs its own capability, independent of the roles: every
// published client publishes and decodes policy strictly without it.
for (const publication of RELEASED_CLIENTS.filter((entry) => isSupported(entry.version))) {
  const version = publication.version
  test(`published ${version} policy publishes keep saved createLabels and reads omit them`, async () => {
    const repo = 'https://github.com/acme/compat-labels'
    const policies = new MemoryTicketPolicyStore()
    const server = createTicketServer({
      secret,
      sourceFor: () => new FakeTicketSource(),
      policy: policies,
    })
    const base = {
      source: 'hosted' as const,
      teamKey: 'ENG',
      readyState: 'ready',
      triageState: 'triage',
      claimedState: 'doing',
      doneState: 'done',
      createState: 'triage',
      proposalState: 'triage',
    }
    await new HostedTicketSource({
      url: 'https://tickets.example',
      token: admin,
      repo,
      teamKey: 'ENG',
      fetchFn: (input, init) => server.fetch(new Request(input.toString(), init)),
    }).synchronizePolicy({
      version: 1,
      tickets: { ...base, backlogState: 'icebox', createLabels: ['autobuild'] },
    })
    const send = async (input: unknown, headers: Record<string, string> = {}) => {
      const req = request(
        '/tickets/policy',
        version,
        { context: { teamKey: 'ENG', repo }, input },
        admin,
        publication.protocol!,
      )
      for (const [name, value] of Object.entries(headers)) req.headers.set(name, value)
      const response = await server.fetch(req)
      expect(response.status).toBe(200)
      return response.json()
    }
    // The frozen strict shape: no roles, no createLabels.
    const frozen = (tickets: Partial<typeof base>) =>
      ticket120.hostedTicketPolicySchema.parse({ version: 1, tickets: { ...base, ...tickets } })
    ticket120.successWireSchema.parse(await send(frozen({ doneState: 'Done' })))
    expect((await policies.get(repo))?.tickets).toMatchObject({
      doneState: 'Done',
      backlogState: 'icebox',
      createLabels: ['autobuild'],
    })
    const read = ticket120.hostedTicketPolicySchema.parse(await send(null))
    expect(read.tickets).toEqual({ ...base, doneState: 'Done' })
    // A roles-aware publisher that predates createLabels replaces the roles but
    // keeps the saved createLabels, and reads without them.
    const roles = { 'x-autobuild-ticket-policy-roles': '1' }
    await send({ version: 1, tickets: { ...base, rejectedState: 'rejected' } }, roles)
    expect((await policies.get(repo))?.tickets).toEqual({
      ...base,
      rejectedState: 'rejected',
      createLabels: ['autobuild'],
    })
    expect((await send(null, roles)).tickets).toEqual({ ...base, rejectedState: 'rejected' })
  })
}

test('a current client receives each existing blocker native state', async () => {
  const backend = new FakeTicketSource()
  const server = createTicketServer({ secret, sourceFor: () => backend })
  const client = new HostedTicketSource({
    url: 'https://tickets.example',
    token,
    teamKey: 'ENG',
    fetchFn: (input, init) => server.fetch(new Request(input.toString(), init)),
  })
  const blocker = await client.create({ title: 'Blocker', body: 'Body' })
  await backend.transition(blocker.ref.id, 'rejected')
  expect(await client.dependencyStates([blocker.ref.id, 'ENG-404'])).toEqual([
    { id: blocker.ref.id, exists: true, resolved: false, state: 'rejected', blockedBy: [] },
    { id: 'ENG-404', exists: false, resolved: false, blockedBy: [] },
  ])
})

test('a current client reports a published server refusing issue links with a typed error', async () => {
  const backend = new FakeTicketSource()
  const current = createTicketServer({ secret, sourceFor: () => backend })
  // Emulates the published 1.2–1.4 server: its strict request schemas refuse the
  // unknown key, and it never advertises the issue-link capability.
  const published = async (req: Request): Promise<Response> => {
    const operation = new URL(req.url).pathname.slice('/tickets/'.length)
    const raw = await req.clone().json()
    const schema =
      ticket120.hostedTicketRequestSchemas[
        operation as keyof typeof ticket120.hostedTicketRequestSchemas
      ]
    const parsed = schema.safeParse(raw)
    if (!parsed.success)
      return Response.json(
        { kind: 'validation', error: `invalid request body: ${parsed.error.message}` },
        { status: 400 },
      )
    const response = await current.fetch(req)
    const headers = new Headers(response.headers)
    headers.delete(TICKET_ISSUE_LINKS_HEADER)
    // Capabilities are independent: this server advertises no priority either.
    headers.delete(TICKET_PRIORITY_HEADER)
    return new Response(response.body, { status: response.status, headers })
  }
  const client = new HostedTicketSource({
    url: 'https://tickets.example',
    token,
    teamKey: 'ENG',
    fetchFn: (input, init) => published(new Request(input.toString(), init)),
  })
  const links = [{ issue: 1, intent: 'closes' as const }]
  const plain = await client.create({ title: 'Plain', body: 'Body' })
  for (const write of [
    () => client.create({ title: 'Linked', body: 'Body', issueLinks: links }),
    () => client.update(plain.ref.id, { issueLinks: links }),
    () => client.update(plain.ref.id, { issueLinks: [] }),
    () =>
      client.mutateIfRevision(plain.ref.id, plain.revision, {
        kind: 'update',
        patch: { issueLinks: links },
      }),
  ]) {
    const refused = await write().catch((error: unknown) => error)
    expect(refused).toBeInstanceOf(TicketIssueLinksUnsupported)
    expect((refused as TicketIssueLinksUnsupported).source).toBe('hosted')
  }
  expect((await backend.listAll()).tickets.map((ticket) => ticket.title)).toEqual(['Plain'])
  expect((await backend.get(plain.ref.id))?.revision).toBe(plain.revision)
  await client.update(plain.ref.id, { title: 'Renamed' })
  expect((await client.get(plain.ref.id))?.title).toBe('Renamed')
  // Ordinary validation failures stay generic rather than claiming missing support.
  const invalid = await client.update(plain.ref.id, {}).catch((error: unknown) => error)
  expect(invalid).not.toBeInstanceOf(TicketIssueLinksUnsupported)
})

// Priority needs an explicit capability, so published 1.2–1.4 clients keep their
// strict historical ticket shape (frozen in tickets-v1.2.ts), and their writes,
// which never name priority, leave an urgent ticket urgent.
for (const publication of RELEASED_CLIENTS.filter((entry) => isSupported(entry.version))) {
  const version = publication.version
  test(`published ${version} clients read and write hosted tickets and leave an urgent ticket urgent`, async () => {
    const source = new FakeTicketSource()
    await source.create({ title: 'Normal', body: 'Body' })
    const urgent = await source.create(
      { title: 'Urgent', body: 'Body', priority: 'urgent' },
      { idempotencyKey: 'adopt-urgent' },
    )
    const server = createTicketServer({ secret, sourceFor: () => source })
    const call = async (
      operation: 'create' | 'get' | 'update' | 'list-ready' | 'mutate-if-revision',
      input: unknown,
    ) => {
      const body = ticket120.hostedTicketRequestSchemas[operation].parse({
        context: { teamKey: 'ENG' },
        input,
      })
      const req = request(`/tickets/${operation}`, version, body, token, publication.protocol!)
      req.headers.set(ticket120.TICKET_TREE_HEADER, ticket120.TICKET_TREE_CAPABILITY)
      req.headers.set(ticket120.TICKET_REVISIONS_HEADER, ticket120.TICKET_REVISIONS_CAPABILITY)
      req.headers.set(ticket120.TICKET_COMMENTS_HEADER, ticket120.TICKET_COMMENTS_CAPABILITY)
      const response = await server.fetch(req)
      expect(response.ok).toBe(true)
      return response.json()
    }
    const fetched = ticket120.ticketWireSchema.parse(await call('get', { id: urgent.ref.id }))
    const listing = ticket120.ticketListingWireSchema.parse(await call('list-ready', {}))
    expect(listing.tickets.map((ticket) => ticket.title)).toEqual(['Urgent', 'Normal'])
    ticket120.ticketWireSchema.parse(
      await call('create', {
        draft: { title: 'Adopt', body: 'Body' },
        options: { idempotencyKey: 'adopt-urgent' },
      }),
    )
    ticket120.successWireSchema.parse(
      await call('update', { id: urgent.ref.id, patch: { title: 'Updated' } }),
    )
    const updated = ticket120.ticketWireSchema.parse(await call('get', { id: urgent.ref.id }))
    ticket120.successWireSchema.parse(
      await call('mutate-if-revision', {
        id: urgent.ref.id,
        expectedRevision: updated.revision,
        mutation: { kind: 'update', patch: { title: 'Guarded' } },
      }),
    )
    expect(await source.get(urgent.ref.id)).toMatchObject({
      title: 'Guarded',
      priority: 'urgent',
    })
    // Prove that projection, rather than permissive fixture decoding, enables compatibility.
    expect(ticket120.ticketWireSchema.safeParse({ ...fetched, priority: 'urgent' }).success).toBe(
      false,
    )
  })
}

test('a current client reports a published server refusing priority with a typed error', async () => {
  const backend = new FakeTicketSource()
  const current = createTicketServer({ secret, sourceFor: () => backend })
  // Emulates the published 1.2–1.4 server: its strict request schemas refuse the
  // unknown key, it never projects priority, and it never advertises the capability.
  const published = async (req: Request): Promise<Response> => {
    const operation = new URL(req.url).pathname.slice('/tickets/'.length)
    const raw = await req.clone().json()
    const schema =
      ticket120.hostedTicketRequestSchemas[
        operation as keyof typeof ticket120.hostedTicketRequestSchemas
      ]
    const parsed = schema.safeParse(raw)
    if (!parsed.success)
      return Response.json(
        { kind: 'validation', error: `invalid request body: ${parsed.error.message}` },
        { status: 400 },
      )
    const forwarded = new Request(req)
    forwarded.headers.delete(TICKET_PRIORITY_HEADER)
    forwarded.headers.delete(TICKET_PRIORITY_LEVELS_HEADER)
    const response = await current.fetch(forwarded)
    const headers = new Headers(response.headers)
    headers.delete(TICKET_PRIORITY_HEADER)
    headers.delete(TICKET_PRIORITY_LEVELS_HEADER)
    return new Response(response.body, { status: response.status, headers })
  }
  const client = new HostedTicketSource({
    url: 'https://tickets.example',
    token,
    teamKey: 'ENG',
    fetchFn: (input, init) => published(new Request(input.toString(), init)),
  })
  // A plain create names no priority and succeeds.
  const plain = await client.create({ title: 'Plain', body: 'Body', priority: 'normal' })
  expect('priority' in plain).toBe(false)
  for (const write of [
    () => client.create({ title: 'Urgent', body: 'Body', priority: 'urgent' }),
    () => client.update(plain.ref.id, { priority: 'urgent' }),
    () => client.update(plain.ref.id, { priority: 'normal' }),
    () =>
      client.mutateIfRevision(plain.ref.id, plain.revision, {
        kind: 'update',
        patch: { priority: 'urgent' },
      }),
  ]) {
    const refused = await write().catch((error: unknown) => error)
    expect(refused).toBeInstanceOf(TicketPriorityUnsupported)
    expect((refused as TicketPriorityUnsupported).source).toBe('hosted')
  }
  expect((await backend.listAll()).tickets.map((ticket) => ticket.title)).toEqual(['Plain'])
  expect((await backend.get(plain.ref.id))?.revision).toBe(plain.revision)
  const seeded = await backend.create({ title: 'Seeded', body: 'Body', priority: 'urgent' })
  const read = await client.get(seeded.ref.id)
  expect(read && 'priority' in read).toBe(false)
  expect((await client.listReady({})).tickets.every((ticket) => !('priority' in ticket))).toBe(true)
})

test('a current client pages through list-ready against a server predating list-page, and fails typed when one disappears', async () => {
  // Filed A (normal), B (urgent), C (normal).
  const backend = withPaging(new FakeTicketSource())
  for (const [title, urgent] of [
    ['A', false],
    ['B', true],
    ['C', false],
  ] as const)
    await backend.create(
      { title, body: 'Body', ...(urgent ? { priority: 'urgent' as const } : {}) },
      { state: 'Ready' },
    )
  const current = createTicketServer({ secret, sourceFor: () => backend })
  // Emulates a published server: it has no list-page route and never echoes paging.
  const published = async (req: Request): Promise<Response> => {
    if (new URL(req.url).pathname === '/tickets/list-page')
      return Response.json({ kind: 'not-found', error: 'no route' }, { status: 404 })
    const response = await current.fetch(req)
    const headers = new Headers(response.headers)
    headers.delete(TICKET_PAGING_HEADER)
    return new Response(response.body, { status: response.status, headers })
  }
  let serve = published
  const operations: string[] = []
  const client = new HostedTicketSource({
    url: 'https://tickets.example',
    token,
    teamKey: 'ENG',
    fetchFn: (input, init) => {
      operations.push(new URL(input.toString()).pathname.slice('/tickets/'.length))
      return serve(new Request(input.toString(), init))
    },
  })
  const config = parseConfig('[tickets]\nsource = "file"\nreadyState = "Ready"\n')
  const page = (order: 'oldest' | 'newest') =>
    listOperatorTickets({
      store: new MemoryBuildStore(),
      repo: 'repo',
      state: 'Ready',
      page: { limit: 2, offset: 1, order },
      backend: {
        contextFor: async () => ({ repo: 'repo', tickets: config.tickets, teamKey: 'ENG' }),
        sourceFor: () => client,
        statesFor: () => [],
      },
    })
  const titles = (queue: Awaited<ReturnType<typeof page>>) =>
    queue.tickets.map((ticket) => ticket.title)

  // Construction-style negotiation settles no paging; the fallback is today's.
  expect(await client.negotiateTargeting()).toBe(true)
  expect(client.listPage).toBeUndefined()
  operations.length = 0
  const oldest = await page('oldest')
  expect(titles(oldest)).toEqual(['A', 'C'])
  expect(oldest.total).toBe(3)
  expect(titles(await page('newest'))).toEqual(['A', 'B'])
  expect(operations).toEqual(['list-ready', 'list-ready'])

  // A client that saw the echo, then meets the older server, fails the call.
  serve = current.fetch
  await client.listStates()
  expect(client.listPage).toBeDefined()
  expect(titles(await page('newest'))).toEqual(['B', 'A'])
  serve = published
  operations.length = 0
  const refused = await page('newest').catch((error: unknown) => error)
  expect(refused).toBeInstanceOf(HostedTicketPagingError)
  expect((refused as HostedTicketPagingError).code).toBe('service-predates')
  expect(operations).toEqual(['list-page'])
  expect(client.listPage).toBeUndefined()
})

test('the operator keeps an empty exclusion within a v1.14 server and falls back for a real one', async () => {
  const backend = withPaging(new FakeTicketSource([], { doneState: 'Done' }))
  for (const [title, labels] of [
    ['A', []],
    ['B', ['internal']],
  ] as const) {
    const ticket = await backend.create({ title, body: 'Body', labels: [...labels] })
    await backend.transition(ticket.ref.id, 'Done')
  }
  const current = createTicketServer({ secret, sourceFor: () => backend })
  // Emulates the published v1.14 server: strict request schemas, and no
  // completion header in either direction.
  const operations: string[] = []
  const published = async (req: Request): Promise<Response> => {
    const operation = new URL(req.url).pathname.slice('/tickets/'.length)
    operations.push(operation)
    const schema =
      ticket114.hostedTicketRequestSchemas[
        operation as keyof typeof ticket114.hostedTicketRequestSchemas
      ]
    const parsed = schema.safeParse(await req.clone().json())
    if (!parsed.success)
      return Response.json(
        { kind: 'validation', error: `invalid request body: ${parsed.error.message}` },
        { status: 400 },
      )
    const forwarded = new Request(req)
    forwarded.headers.delete(TICKET_COMPLETION_HEADER)
    const response = await current.fetch(forwarded)
    const headers = new Headers(response.headers)
    headers.delete(TICKET_COMPLETION_HEADER)
    return new Response(response.body, { status: response.status, headers })
  }
  const client = new HostedTicketSource({
    url: 'https://tickets.example',
    token,
    teamKey: 'ENG',
    fetchFn: (input, init) => published(new Request(input.toString(), init)),
  })
  await client.listStates()
  expect(client.listPage).toBeDefined()
  expect(client.completionPaging).toBe(false)
  const config = parseConfig(
    '[tickets]\nsource = "file"\nreadyState = "Ready"\ndoneState = "Done"\n',
  )
  const list = (excludeLabels: string[]) =>
    listOperatorTickets({
      store: new MemoryBuildStore(),
      repo: 'repo',
      state: 'Done',
      excludeLabels,
      page: { limit: 5 },
      backend: {
        contextFor: async () => ({ repo: 'repo', tickets: config.tickets, teamKey: 'ENG' }),
        sourceFor: () => client,
        statesFor: () => [],
      },
    })
  operations.length = 0
  const unexcluded = await list([])
  expect(unexcluded.tickets.map((ticket) => ticket.title).sort()).toEqual(['A', 'B'])
  expect(unexcluded.criteria).not.toHaveProperty('excludeLabels')
  expect(operations).toEqual(['list-page'])
  operations.length = 0
  const excluded = await list(['internal'])
  expect(excluded.tickets.map((ticket) => ticket.title)).toEqual(['A'])
  expect(operations).toEqual(['list-ready'])
})

// Published clients never send list-page or search; the new operations and
// their echoes leave their frozen requests and strict decoders untouched.
for (const publication of RELEASED_CLIENTS.filter((entry) => isSupported(entry.version))) {
  const version = publication.version
  test(`published ${version} ticket listings are unchanged by list-page`, async () => {
    const source = withPaging(new FakeTicketSource())
    await source.create({ title: 'Normal', body: 'Body' }, { state: 'Ready' })
    await source.create({ title: 'Urgent', body: 'Body', priority: 'urgent' }, { state: 'Ready' })
    const server = createTicketServer({ secret, sourceFor: () => source })
    const body = ticket120.hostedTicketRequestSchemas['list-ready'].parse({
      context: { teamKey: 'ENG' },
      input: { state: 'Ready' },
    })
    const req = request('/tickets/list-ready', version, body, token, publication.protocol!)
    req.headers.set(ticket120.TICKET_TREE_HEADER, ticket120.TICKET_TREE_CAPABILITY)
    req.headers.set(ticket120.TICKET_REVISIONS_HEADER, ticket120.TICKET_REVISIONS_CAPABILITY)
    req.headers.set(ticket120.TICKET_COMMENTS_HEADER, ticket120.TICKET_COMMENTS_CAPABILITY)
    const response = await server.fetch(req)
    expect(response.status).toBe(200)
    expect(response.headers.get(TICKET_PAGING_HEADER)).toBe(TICKET_PAGING_CAPABILITY)
    expect(response.headers.get(TICKET_SEARCH_HEADER)).toBe(TICKET_SEARCH_CAPABILITY)
    const listing = ticket120.ticketListingWireSchema.parse(await response.json())
    expect(listing.tickets.map((ticket) => ticket.title)).toEqual(['Urgent', 'Normal'])
  })
}

// Published protocol-6 clients receive the bounded legacy shapes; the current
// line's own clients speak protocol 7.
const LEGACY_CLIENTS = RELEASED_CLIENTS.filter((entry) => entry.protocol === '6')

for (const serviceVersion of ['1.3.0', '1.4.0']) {
  test(`bounded legacy event shapes and health on ${serviceVersion}`, async () => {
    const store = new MemoryBuildStore()
    const server = createStoreServer({
      store,
      identity: { autobuildVersion: serviceVersion, protocolVersion: '7' },
    })
    await store.createBuild({ slug: 'bounded', repo: 'repo' })
    await store.ensureRepo('repo')
    for (const publication of LEGACY_CLIENTS) {
      const send = (path: string) =>
        server.fetch(request(path, publication.version, undefined, admin, publication.protocol!))
      const health = await (await send('/health')).json()
      expect(health.autobuildVersion).toBe(serviceVersion)
      expect(health.protocolVersion).toBe(serviceVersion === '1.3.0' ? '6' : '7')
      const small = await send('/builds/bounded/events?since=0')
      expect(storeWire.eventListSchema.parse(await small.json())).toEqual([])
    }
    for (const identity of [
      { autobuildVersion: '1.3.0', protocolVersion: '6' },
      { autobuildVersion: serviceVersion, protocolVersion: '7' },
    ]) {
      const client = new RemoteBuildStore({
        url: 'https://test',
        identity,
        fetchFn: (async (input: URL | RequestInfo, init?: RequestInit) =>
          server.fetch(new Request(input, init))) as typeof fetch,
      })
      expect((await client.inspectDispatcherOverlap(new AbortController().signal)).compatible).toBe(
        true,
      )
      await client.close()
    }
    for (let i = 0; i < 1001; i++)
      await store.appendRepo('repo', {
        actor: { kind: 'human', user: 'test' },
        type: 'dispatcher.intake-set',
        payload: { enabled: true },
      })
    for (const publication of LEGACY_CLIENTS) {
      const response = await server.fetch(
        request('/repos/repo/events?since=0', publication.version, undefined, admin, '6'),
      )
      expect(response.status).toBe(409)
      const error = frozenWire[publication.version]!.errorBodySchema.parse(await response.json())
      expect(error.kind).toBe('conflict')
      expect(error.error).toContain('head 1001')
      expect(error.error).toContain('oldest cursor 1')
      expect(error.error).toContain('without --since')
    }
    for (let i = 0; i < 257; i++)
      await store.append('bounded', {
        actor: { kind: 'dispatcher' },
        type: 'build.created',
        payload: { ticket: { source: 'file', id: 'T' }, repo: 'repo', baseBranch: 'main' },
      })
    for (const publication of LEGACY_CLIENTS) {
      const fits = await server.fetch(
        request('/builds/bounded/events?since=1', publication.version, undefined, admin, '6'),
      )
      expect(fits.status).toBe(200)
      expect(storeWire.eventListSchema.parse(await fits.json())).toHaveLength(256)
      const response = await server.fetch(
        request('/builds/bounded/events?since=0', publication.version, undefined, admin, '6'),
      )
      expect(response.status).toBe(409)
      expect(
        frozenWire[publication.version]!.errorBodySchema.parse(await response.json()).kind,
      ).toBe('conflict')
    }
  })
}

test('outer public health validates source and published identities without opening storage', async () => {
  const service = createHostedStoreService({
    logRequest: () => {},
    env: {
      AB_STORE_SECRET: secret,
      AB_POSTGRES_URL: 'postgres://unused/test',
      AB_BLOB_BACKEND: 's3',
      AB_S3_BUCKET: 'unused',
      AB_S3_REGION: 'us-east-1',
      AB_S3_ACCESS_KEY_ID: 'unused',
      AB_S3_SECRET_ACCESS_KEY: 'unused',
    },
    openStore: async () => {
      throw new Error('health must not open storage')
    },
  })
  const line = AUTOBUILD_VERSION.split('.').slice(0, 2).join('.')
  const published = RELEASE_LINE_PROTOCOLS[line] ?? REMOTE_STORE_PROTOCOL_VERSION
  for (const protocol of ['6', '7', 'invented']) {
    const response = await service.fetch(
      request('/health', AUTOBUILD_VERSION, undefined, admin, protocol),
    )
    expect(response.status).toBe(200)
    expect(await response.json()).toMatchObject({
      autobuildVersion: AUTOBUILD_VERSION,
      protocolVersion: protocol === REMOTE_STORE_PROTOCOL_VERSION ? protocol : published,
    })
  }
})

test('a frozen v1.11 client reads high and low tickets as normal and decodes strictly', async () => {
  const latest = RELEASED_CLIENTS.filter((entry) => isSupported(entry.version)).at(-1)!
  const backend = new FakeTicketSource()
  const levels = ['urgent', 'high', 'low'] as const
  const filed = []
  for (const priority of levels)
    filed.push(await backend.create({ title: `needle ${priority}`, body: 'Body', priority }))
  const server = createTicketServer({ secret, sourceFor: () => backend })
  const call = async (operation: 'get' | 'list-ready' | 'search', input: unknown) => {
    const body = ticket111.hostedTicketRequestSchemas[operation].parse({
      context: { teamKey: 'ENG' },
      input,
    })
    const req = request(`/tickets/${operation}`, latest.version, body, token, latest.protocol!)
    // Every capability header a v1.11 client sends.
    for (const [header, value] of [
      [ticket111.TICKET_TREE_HEADER, ticket111.TICKET_TREE_CAPABILITY],
      [ticket111.TICKET_REVISIONS_HEADER, ticket111.TICKET_REVISIONS_CAPABILITY],
      [ticket111.TICKET_COMMENTS_HEADER, ticket111.TICKET_COMMENTS_CAPABILITY],
      [ticket111.TICKET_ISSUE_LINKS_HEADER, ticket111.TICKET_ISSUE_LINKS_CAPABILITY],
      [ticket111.TICKET_PRIORITY_HEADER, ticket111.TICKET_PRIORITY_CAPABILITY],
      [ticket111.TICKET_SEARCH_HEADER, ticket111.TICKET_SEARCH_CAPABILITY],
    ] as const)
      req.headers.set(header, value)
    const response = await server.fetch(req)
    expect(response.ok).toBe(true)
    return response.json()
  }
  for (const [index, ticket] of filed.entries()) {
    const read = ticket111.ticketWireSchema.parse(await call('get', { id: ticket.ref.id }))
    expect(read.priority).toBe(index === 0 ? 'urgent' : 'normal')
  }
  const listing = ticket111.ticketListingWireSchema.parse(await call('list-ready', {}))
  expect(listing.tickets.map((ticket) => ticket.priority)).toEqual(['urgent', 'normal', 'normal'])
  const hits = ticket111.ticketSearchPageWireSchema.parse(
    await call('search', { text: 'needle', limit: 10 }),
  )
  expect(hits.tickets).toHaveLength(3)
})

test('a frozen v1.14 client decodes resolved child tickets strictly, without completion fields', async () => {
  const latest = RELEASED_CLIENTS.filter((entry) => isSupported(entry.version)).at(-1)!
  const fake = new FakeTicketSource([], { doneState: 'Done' })
  const node = await fake.create({ title: 'Feature', body: 'Body', kind: 'node' })
  const child = await fake.create({ title: 'Child', body: 'Body', target: node.ref.id })
  await fake.transition(child.ref.id, 'Done')
  // A current backend answers both listing-time completion facts.
  const complete = <T extends { ref: { id: string } }>(ticket: T) =>
    ticket.ref.id === child.ref.id
      ? { ...ticket, resolvedAt: '2026-06-01T00:00:00.000Z', targetTitle: 'Feature' }
      : ticket
  const paged = withPaging(fake)
  const page = paged.listPage!.bind(paged)
  const backend = Object.assign(paged, {
    integrationTree: true as const,
    async get(id: string) {
      const ticket = await FakeTicketSource.prototype.get.call(fake, id)
      return ticket && complete(ticket)
    },
    async listPage(...args: Parameters<typeof page>) {
      const listing = await page(...args)
      return { ...listing, tickets: listing.tickets.map(complete) }
    },
  })
  const server = createTicketServer({ secret, sourceFor: () => backend })
  const call = async (operation: 'get' | 'list-page', input: unknown) => {
    const body = ticket114.hostedTicketRequestSchemas[operation].parse({
      context: { teamKey: 'ENG' },
      input,
    })
    const req = request(`/tickets/${operation}`, latest.version, body, token, latest.protocol!)
    // Every capability header a v1.14 client sends; none asks for completion.
    for (const [header, value] of [
      [ticket114.TICKET_TREE_HEADER, ticket114.TICKET_TREE_CAPABILITY],
      [ticket114.TICKET_REVISIONS_HEADER, ticket114.TICKET_REVISIONS_CAPABILITY],
      [ticket114.TICKET_COMMENTS_HEADER, ticket114.TICKET_COMMENTS_CAPABILITY],
      [ticket114.TICKET_ISSUE_LINKS_HEADER, ticket114.TICKET_ISSUE_LINKS_CAPABILITY],
      [ticket114.TICKET_PRIORITY_HEADER, ticket114.TICKET_PRIORITY_CAPABILITY],
      [ticket114.TICKET_PRIORITY_LEVELS_HEADER, ticket114.TICKET_PRIORITY_LEVELS_CAPABILITY],
      [ticket114.TICKET_DEPENDENCY_STATE_HEADER, ticket114.TICKET_DEPENDENCY_STATE_CAPABILITY],
      [ticket114.TICKET_TARGETING_HEADER, ticket114.TICKET_TARGETING_CAPABILITY],
      [ticket114.TICKET_PAGING_HEADER, ticket114.TICKET_PAGING_CAPABILITY],
      [ticket114.TICKET_SEARCH_HEADER, ticket114.TICKET_SEARCH_CAPABILITY],
    ] as const)
      req.headers.set(header, value)
    const response = await server.fetch(req)
    expect(response.ok).toBe(true)
    return response.json()
  }
  const read = ticket114.ticketWireSchema.parse(await call('get', { id: child.ref.id }))
  expect(read).toMatchObject({ resolved: true, target: node.ref.id })
  const listing = ticket114.ticketPageWireSchema.parse(
    await call('list-page', { criteria: { state: 'Done' }, page: { limit: 5 } }),
  )
  expect(listing.tickets.map((ticket) => ticket.ref.id)).toEqual([child.ref.id])
})

test('a current client reports a v1.11 server refusing high and low with a typed error', async () => {
  const backend = new FakeTicketSource()
  const current = createTicketServer({ secret, sourceFor: () => backend })
  // Emulates the published v1.11 server: strict two-level request schemas,
  // and no priority-levels header in either direction.
  const published = async (req: Request): Promise<Response> => {
    const operation = new URL(req.url).pathname.slice('/tickets/'.length)
    const raw = await req.clone().json()
    const schema =
      ticket111.hostedTicketRequestSchemas[
        operation as keyof typeof ticket111.hostedTicketRequestSchemas
      ]
    const parsed = schema.safeParse(raw)
    if (!parsed.success)
      return Response.json(
        { kind: 'validation', error: `invalid request body: ${parsed.error.message}` },
        { status: 400 },
      )
    const forwarded = new Request(req)
    forwarded.headers.delete(TICKET_PRIORITY_LEVELS_HEADER)
    const response = await current.fetch(forwarded)
    const headers = new Headers(response.headers)
    headers.delete(TICKET_PRIORITY_LEVELS_HEADER)
    return new Response(response.body, { status: response.status, headers })
  }
  const client = new HostedTicketSource({
    url: 'https://tickets.example',
    token,
    teamKey: 'ENG',
    fetchFn: (input, init) => published(new Request(input.toString(), init)),
  })
  const plain = await client.create({ title: 'Plain', body: 'Body' })
  for (const level of ['high', 'low'] as const) {
    for (const write of [
      () => client.create({ title: level, body: 'Body', priority: level }),
      () => client.update(plain.ref.id, { priority: level }),
      () =>
        client.mutateIfRevision(plain.ref.id, plain.revision, {
          kind: 'update',
          patch: { priority: level },
        }),
    ]) {
      const refused = await write().catch((error: unknown) => error)
      expect(refused).toBeInstanceOf(TicketPriorityUnsupported)
      expect((refused as TicketPriorityUnsupported).source).toBe('hosted')
    }
  }
  expect((await backend.listAll()).tickets.map((ticket) => ticket.title)).toEqual(['Plain'])
  expect((await backend.get(plain.ref.id))?.revision).toBe(plain.revision)
  await client.update(plain.ref.id, { priority: 'urgent' })
  expect((await client.get(plain.ref.id))?.priority).toBe('urgent')
  await client.update(plain.ref.id, { priority: 'normal' })
  expect(await client.create({ title: 'Urgent', body: 'Body', priority: 'urgent' })).toMatchObject({
    priority: 'urgent',
  })
})
