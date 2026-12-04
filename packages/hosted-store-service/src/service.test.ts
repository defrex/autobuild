import { expect, test } from 'bun:test'
import { MemoryTicketPolicyStore } from '@defrex/autobuild-postgres-store/ticket-policy'
import {
  AUTOBUILD_VERSION,
  AUTOBUILD_VERSION_HEADER,
  REMOTE_STORE_PROTOCOL_VERSION,
  REMOTE_STORE_PROTOCOL_VERSION_HEADER,
  STORE_CALLER_HEADER,
} from '@defrex/autobuild/remote-store'
import { type BuildStore, MemoryBuildStore } from '@defrex/autobuild/plugin-sdk'
import {
  createHostedStoreService,
  type HostedStoreErrorContext,
  type HostedStoreServiceOptions,
} from './service'
import { testCredentials } from './testing/credentials'
import { testProjects } from './testing/projects'

const A = 'https://github.com/acme/a'
const env = {
  AB_STORE_SECRET: 'secret',
  AB_POSTGRES_URL: 'postgres://unused/db',
  AB_BLOB_BACKEND: 's3',
  AB_S3_BUCKET: 'unused',
  AB_S3_REGION: 'unused',
  AB_S3_ACCESS_KEY_ID: 'unused',
  AB_S3_SECRET_ACCESS_KEY: 'unused',
}
const saturation = () =>
  Object.assign(
    new Error('remaining connection slots are reserved for roles with the SUPERUSER attribute'),
    { name: 'PostgresError', code: 'ERR_POSTGRES_SERVER_ERROR', errno: '53300' },
  )
const request = (path: string, token: string, headers: Record<string, string> = {}) =>
  new Request(`http://store${path}`, {
    headers: {
      [AUTOBUILD_VERSION_HEADER]: AUTOBUILD_VERSION,
      [REMOTE_STORE_PROTOCOL_VERSION_HEADER]: REMOTE_STORE_PROTOCOL_VERSION,
      authorization: `Bearer ${token}`,
      ...headers,
    },
  })

/** A memory store whose every method can be made to throw or wait. */
function controllableStore() {
  const control: {
    fail?: () => unknown
    gate?: Promise<void>
    entered?: () => void
    closes: number
    /** Store method calls, to prove request logging reads nothing. */
    calls: number
  } = { closes: 0, calls: 0 }
  const backing = new MemoryBuildStore()
  const store = new Proxy(backing, {
    get(target, key) {
      if (key === 'close')
        return async () => {
          control.closes += 1
        }
      const value = Reflect.get(target, key, target) as unknown
      if (typeof value !== 'function') return value
      return async (...args: unknown[]) => {
        control.calls += 1
        if (control.gate) {
          control.entered?.()
          await control.gate
        }
        if (control.fail) throw control.fail()
        return value.apply(target, args)
      }
    },
  }) as BuildStore
  return { store, control }
}

async function fixture(overrides: Partial<HostedStoreServiceOptions> = {}) {
  const projects = testProjects([A])
  const { store: credentials } = testCredentials(projects)
  const owner = await credentials.issue(A, 'owner@example.test')
  const { store, control } = controllableStore()
  const reports: ({ error: unknown } & HostedStoreErrorContext)[] = []
  const lines: string[] = []
  let now = 0
  const closes = { projects: 0, credentials: 0 }
  const service = createHostedStoreService({
    env,
    openTicketPolicy: async () => new MemoryTicketPolicyStore(),
    openStore: async () => store,
    openProjectRegistry: async () => ({
      ...projects,
      close: async () => {
        closes.projects += 1
      },
    }),
    openCredentials: async () => ({
      ...credentials,
      close: async () => {
        closes.credentials += 1
      },
    }),
    reportInternalError: (error, context) => {
      reports.push({ error, ...context })
    },
    logRequest: (line) => lines.push(line),
    // Every request reads as taking 5 ms.
    requestTimer: () => (now += 5),
    ...overrides,
  })
  return { service, token: owner.token, credential: owner, control, reports, closes, lines }
}

async function expectSaturated(response: Response) {
  expect(response.status).toBe(503)
  expect(response.headers.get('retry-after')).toBe('2')
  const body = (await response.json()) as { error: string; kind: string }
  expect(body.kind).toBe('unavailable')
  expect(body.error).not.toContain('SUPERUSER')
}

test('database saturation answers 503 with Retry-After on store, operator and open paths', async () => {
  const { service, token, control, reports } = await fixture()
  control.fail = saturation
  await expectSaturated(await service.fetch(request('/builds', token)))
  await expectSaturated(
    await service.fetch(request(`/operator/v1/repos/${encodeURIComponent(A)}/builds`, token)),
  )
  expect(reports.map((report) => report.backend)).toEqual(['store', 'operator'])
  expect(reports.every((report) => (report.error as { errno?: string }).errno === '53300')).toBe(
    true,
  )

  // Any other failure stays an opaque 500 without Retry-After.
  control.fail = () => new Error('disk on fire')
  const other = await service.fetch(request('/builds', token))
  expect(other.status).toBe(500)
  expect(other.headers.get('retry-after')).toBeNull()
  expect(((await other.json()) as { kind: string }).kind).toBe('internal')
  // Internal-error context names the principal and, when sent, the caller.
  expect(reports[0]).toMatchObject({ caller: null, principal: { kind: 'project' } })
  await service.fetch(request('/builds', token, { [STORE_CALLER_HEADER]: 'kind=dispatcher' }))
  expect(reports.at(-1)).toMatchObject({
    method: 'GET',
    pathname: '/builds',
    caller: { kind: 'dispatcher' },
    principal: { kind: 'project', purpose: 'project-owner' },
  })

  // A saturated open of the store handler classifies the same way.
  const opening = await fixture({
    openStore: async () => {
      throw saturation()
    },
  })
  await expectSaturated(await opening.service.fetch(request('/builds', opening.token)))
})

test('close drains in-flight requests, closes what opened once, then refuses work', async () => {
  let secretsOpens = 0
  const { service, token, control, closes } = await fixture({
    secretMembership: async () => true,
    openSecrets: async () => {
      secretsOpens += 1
      throw new Error('secrets unavailable')
    },
  })
  // A rejected open holds nothing and is not closed.
  expect(
    (await service.fetch(request(`/secrets/v1/list?repo=${encodeURIComponent(A)}`, token))).status,
  ).toBe(503)
  expect(secretsOpens).toBe(1)

  expect(await service.projects.has(A)).toBe(true)
  let release!: () => void
  control.gate = new Promise<void>((resolve) => (release = resolve))
  const entered = new Promise<void>((resolve) => (control.entered = resolve))
  const inFlight = service.fetch(request('/builds', token))
  await entered
  const closed = service.close()
  expect(service.close()).toBe(closed)
  for (let turn = 0; turn < 20; turn += 1) await Promise.resolve()
  expect([control.closes, closes.projects, closes.credentials]).toEqual([0, 0, 0])

  release()
  expect((await inFlight).status).toBe(200)
  await closed
  expect([control.closes, closes.projects, closes.credentials]).toEqual([1, 1, 1])
  await service.close()
  expect([control.closes, closes.projects, closes.credentials]).toEqual([1, 1, 1])

  await expectSaturated(await service.fetch(request('/builds', token)))
})

test('every request logs one structured line naming its caller and principal', async () => {
  const { service, token, credential, control, lines } = await fixture()
  const logged = () => lines.splice(0).map((line) => JSON.parse(line) as Record<string, unknown>)
  const project = {
    kind: 'project',
    purpose: 'project-owner',
    credential: credential.credential.id,
  }

  const store = await service.fetch(
    request('/builds?repo=secret-query', token, {
      [STORE_CALLER_HEADER]: 'kind=dispatcher;invocation=inv_1;run=r1;stage=janitor',
    }),
  )
  expect(store.status).toBe(200)
  const operator = `/operator/v1/repos/${encodeURIComponent(A)}/builds`
  await service.fetch(
    request(operator, token, { [STORE_CALLER_HEADER]: 'kind=operator;client=mcp' }),
  )
  // An older client sends no header: still served, logged unattributed.
  expect((await service.fetch(request('/builds', token))).status).toBe(200)
  expect(logged()).toEqual([
    {
      type: 'autobuild.store-request',
      method: 'GET',
      path: '/builds',
      backend: 'store',
      status: 200,
      ms: 5,
      caller: { kind: 'dispatcher', invocation: 'inv_1', run: 'r1', stage: 'janitor' },
      principal: project,
    },
    {
      type: 'autobuild.store-request',
      method: 'GET',
      path: operator,
      backend: 'operator',
      status: 200,
      ms: 5,
      caller: { kind: 'operator', client: 'mcp' },
      principal: project,
    },
    {
      type: 'autobuild.store-request',
      method: 'GET',
      path: '/builds',
      backend: 'store',
      status: 200,
      ms: 5,
      caller: null,
      principal: project,
    },
  ])

  // Unauthenticated routes and refusals are logged too, with no principal.
  await service.fetch(request('/health', token))
  await service.fetch(
    new Request('http://store/builds', { headers: { authorization: 'Bearer x' } }),
  )
  expect(
    logged().map(({ backend, status, principal }) => ({ backend, status, principal })),
  ).toEqual([
    { backend: 'health', status: 200, principal: null },
    { backend: 'store', status: 409, principal: null },
  ])

  // A hostile header stays one parseable, bounded line.
  await service.fetch(
    request('/builds', token, {
      [STORE_CALLER_HEADER]: `kind=runner"},"x":"y\\;build=${'b'.repeat(20_000)};evil=1`,
    }),
  )
  expect(lines).toHaveLength(1)
  expect(lines[0]!.length).toBeLessThan(1024)
  const [hostile] = logged()
  expect(hostile!.caller).toEqual({ kind: 'runner____x_:_y_', build: 'b'.repeat(96) })

  // No secret, credential or creator identity reaches a line.
  await service.fetch(request('/builds', token, { [STORE_CALLER_HEADER]: `kind=${token}` }))
  for (const line of lines) {
    expect(line).not.toContain(token)
    expect(line.toLowerCase()).not.toContain('bearer')
    expect(line).not.toContain('authorization')
    expect(line).not.toContain('owner@example.test')
  }

  // Attribution adds no store reads.
  control.calls = 0
  await service.fetch(request('/builds', token))
  const unattributed = control.calls
  control.calls = 0
  await service.fetch(request('/builds', token, { [STORE_CALLER_HEADER]: 'kind=dispatcher' }))
  expect(control.calls).toBe(unattributed)
})

test('GitHub deliveries reach the webhook handler without Autobuild identity headers', async () => {
  const endpoint = 'w'.repeat(32)
  const resolved: string[] = []
  const { service } = await fixture({
    openWebhookKeys: async () => ({
      fetch: async () => {
        throw new Error('unused')
      },
      resolve: async (id) => {
        resolved.push(id)
        return { repo: A, keys: ['signing'] }
      },
      refuse: async () => {},
      claimDispatchTrigger: async () => false,
      close: async () => {},
    }),
  })
  const response = await service.fetch(
    new Request(`http://store/webhooks/v1/github/${endpoint}`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'x-github-event': 'ping' },
      body: '{}',
    }),
  )
  // Refused for its missing signature by the webhook handler, not 409.
  expect(response.status).toBe(401)
  expect(resolved).toEqual([endpoint])
})
