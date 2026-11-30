import { createMachineAuth } from './machine-auth'
import { testProjects } from './testing/projects'
import { describe, expect, test } from 'bun:test'
import { parseConfig } from '@defrex/autobuild/testing'
import { agentActor, DISPATCHER, KERNEL } from '@defrex/autobuild/testing'
import { MemoryBuildStore } from '@defrex/autobuild/plugin-sdk'
import { createStoreServer } from './remote-store-server'
import {
  mintToken,
  RemoteBuildStore,
  tokenResource,
  verifyToken,
  AUTOBUILD_VERSION,
  AUTOBUILD_VERSION_HEADER,
  REMOTE_STORE_PROTOCOL_VERSION,
  REMOTE_STORE_PROTOCOL_VERSION_HEADER,
} from '@defrex/autobuild/remote-store'

import { OperatorApiClient, OperatorApiError } from './operator-client'
import { operatorToolTable, SandboxUnavailableError } from '@defrex/autobuild/operator'
import { createOperatorServer, REGISTRY_ERROR_STATUS } from './operator-server'
import { reduceSession } from './session-reducer'

const now = new Date('2026-09-02T00:00:00.000Z')
const clock = () => now
const secret = 'operator-test-secret'
const repo = 'acme/widgets'

function fetchFor(server: { fetch(req: Request): Promise<Response> }): typeof fetch {
  return ((input: string | URL | Request, init?: RequestInit) =>
    server.fetch(
      input instanceof Request ? new Request(input, init) : new Request(String(input), init),
    )) as typeof fetch
}

const DASHBOARD_CONFIG = parseConfig(`
capacity = 2
[tickets]
source = "file"
readyState = "ready"
[verify]
steps = []
[finalize]
steps = []
`)

async function publishConfig(store: MemoryBuildStore): Promise<void> {
  await store.ensureRepo(repo)
  const { verify, finalize, ...root } = DASHBOARD_CONFIG
  const artifact = await store.putRepoArtifact(repo, {
    kind: 'dispatcher-effective-config',
    content: JSON.stringify({
      ...root,
      verify: { steps: verify.steps, ...verify.stepConfigs },
      finalize: { steps: finalize.steps, ...finalize.stepConfigs },
    }),
  })
  await store.appendRepo(repo, {
    actor: DISPATCHER,
    type: 'dispatcher.run-started',
    payload: {
      run: 'dispatch-1',
      pid: 123,
      effectiveConfig: { kind: artifact.kind, rev: artifact.revision },
      roleWarnings: [],
    },
  })
}

async function runningStore(): Promise<MemoryBuildStore> {
  const store = new MemoryBuildStore({ clock })
  await store.createBuild({ slug: 'demo', repo, ticket: { source: 'linear', id: 'AUT-1' } })
  await store.append('demo', {
    actor: DISPATCHER,
    type: 'build.created',
    payload: {
      ticket: { source: 'linear', id: 'AUT-1' },
      repo,
      baseBranch: 'main',
    },
  })
  await store.append('demo', {
    actor: KERNEL,
    type: 'runner.attached',
    payload: { instance: 'runner-1', host: 'host-1' },
  })
  return store
}

async function artifactRequest(store: MemoryBuildStore, rev?: string): Promise<Response> {
  const query = rev === undefined ? '' : `?rev=${encodeURIComponent(rev)}`
  return createOperatorServer({
    projects: testProjects([repo, '/another-repo', 'https://github.com/acme/disabled']),
    store,
    secret,
    clock,
  }).fetch(
    new Request(
      `http://operator.test/operator/v1/repos/${encodeURIComponent(repo)}/builds/demo/artifacts/notes${query}`,
      {
        headers: {
          authorization: `Bearer ${mintToken(secret, { version: 1, internalOperator: { user: 'Ada', repo: repo }, exp: now.getTime() + 60_000 })}`,
          [AUTOBUILD_VERSION_HEADER]: AUTOBUILD_VERSION,
          [REMOTE_STORE_PROTOCOL_VERSION_HEADER]: REMOTE_STORE_PROTOCOL_VERSION,
        },
      },
    ),
  )
}

async function storeWithArtifactRevisions(): Promise<MemoryBuildStore> {
  const store = await runningStore()
  await store.putArtifact('demo', { kind: 'notes', content: 'revision zero' })
  await store.putArtifact('demo', { kind: 'notes', content: 'revision one' })
  return store
}

describe('operator HTTP API', () => {
  test('operator token claims are strict and identify a distinct resource', () => {
    const valid = mintToken(secret, {
      version: 1,
      internalOperator: { user: 'Ada', repo: repo },
      exp: now.getTime() + 60_000,
    })
    const scope = verifyToken(secret, valid, now)
    expect(scope).not.toBeNull()
    expect(tokenResource(scope!)).toEqual({ kind: 'operator', id: 'Ada' })
    const blank = mintToken(secret, {
      version: 1,
      internalOperator: { user: '   ', repo: repo },
      exp: now.getTime() + 60_000,
    })
    expect(verifyToken(secret, blank, now)).toBeNull()
  })

  test('requires operator scope and attributes controls to its signed user', async () => {
    const store = await runningStore()
    const server = createOperatorServer({
      projects: testProjects([repo, '/another-repo', 'https://github.com/acme/disabled']),
      store,
      secret,
      clock,
    })
    const operatorToken = mintToken(secret, {
      version: 1,
      internalOperator: { user: 'Ada Lovelace', repo: repo },
      exp: now.getTime() + 60_000,
    })
    const client = new OperatorApiClient({
      url: 'http://operator.test',
      token: operatorToken,
      fetchFn: fetchFor(server),
    })

    expect((await client.listBuilds(repo, 'all')).map((build) => build.slug)).toEqual(['demo'])
    await client.controlBuild(repo, 'demo', { action: 'pause' })
    expect((await store.getEvents('demo')).at(-1)).toMatchObject({
      actor: { kind: 'human', user: 'Ada Lovelace' },
      type: 'build.pause-requested',
      payload: {},
    })

    const admin = new OperatorApiClient({
      url: 'http://operator.test',
      token: mintToken(secret, { build: '*', session: '*', exp: now.getTime() + 60_000 }),
      fetchFn: fetchFor(server),
    })
    const error = await admin.listBuilds(repo).catch((caught) => caught)
    expect(error).toBeInstanceOf(OperatorApiError)
    expect(error).toMatchObject({ status: 401, kind: 'auth' })
  })

  test('operator scope cannot use raw store authority and downloads binary artifacts', async () => {
    const store = await runningStore()
    const token = mintToken(secret, {
      version: 1,
      internalOperator: { user: 'Grace', repo: repo },
      exp: now.getTime() + 60_000,
    })
    const storeServer = createStoreServer({
      store,
      secret,
      clock,
      auth: createMachineAuth({
        secret,
        clock,
        projects: testProjects([repo]),
        credentials: { authenticate: async () => null },
      }),
    })
    const raw = new RemoteBuildStore({
      url: 'http://store.test',
      token,
      fetchFn: fetchFor(storeServer),
    })
    await expect(raw.getBuild('demo')).rejects.toThrow('internal operator credential')

    await store.putArtifact('demo', { kind: 'notes/report', content: new Uint8Array([0, 1, 255]) })
    const operatorServer = createOperatorServer({
      projects: testProjects([repo, '/another-repo', 'https://github.com/acme/disabled']),
      store,
      secret,
      clock,
    })
    const client = new OperatorApiClient({
      url: 'http://operator.test',
      token,
      fetchFn: fetchFor(operatorServer),
    })
    const artifact = await client.downloadArtifact(repo, 'demo', 'notes/report', 0)
    expect([...artifact.content]).toEqual([0, 1, 255])
    expect(artifact).toMatchObject({ kind: 'notes/report', revision: 0 })
  })

  describe('artifact revision query validation', () => {
    test('an omitted revision selects the latest artifact', async () => {
      const response = await artifactRequest(await storeWithArtifactRevisions())

      expect(response.status).toBe(200)
      expect(response.headers.get('x-autobuild-artifact-revision')).toBe('1')
      expect(await response.text()).toBe('revision one')
    })

    test('a valid decimal revision retrieves the requested artifact', async () => {
      const response = await artifactRequest(await storeWithArtifactRevisions(), '1')

      expect(response.status).toBe(200)
      expect(response.headers.get('x-autobuild-artifact-revision')).toBe('1')
      expect(await response.text()).toBe('revision one')
    })

    test('the lower boundary revision zero is accepted', async () => {
      const response = await artifactRequest(await storeWithArtifactRevisions(), '0')

      expect(response.status).toBe(200)
      expect(response.headers.get('x-autobuild-artifact-revision')).toBe('0')
      expect(await response.text()).toBe('revision zero')
    })

    test('the upper safe-integer boundary passes validation', async () => {
      const response = await artifactRequest(
        await storeWithArtifactRevisions(),
        String(Number.MAX_SAFE_INTEGER),
      )

      expect(response.status).toBe(404)
      expect(await response.json()).toMatchObject({ kind: 'not-found' })
    })

    test.each([
      ['empty', ''],
      ['whitespace', ' '],
      ['hexadecimal', '0x1'],
      ['exponent', '1e0'],
      ['fractional', '1.0'],
      ['infinite', 'Infinity'],
      ['NaN', 'NaN'],
      ['signed', '+1'],
      ['negative', '-1'],
      ['trailing characters', '1junk'],
      ['above the safe-integer range', '9007199254740992'],
    ] as const)('rejects a supplied %s revision', async (_label, rev) => {
      const response = await artifactRequest(await storeWithArtifactRevisions(), rev)

      expect(response.status).toBe(400)
      expect(await response.json()).toMatchObject({ kind: 'validation' })
    })
  })

  test('per-build projection retains aborted cleanup rows until completion', async () => {
    const store = await runningStore()
    await publishConfig(store)
    await store.append('demo', { actor: KERNEL, type: 'build.aborted', payload: {} })
    const server = createOperatorServer({
      projects: testProjects([repo, '/another-repo', 'https://github.com/acme/disabled']),
      store,
      secret,
      clock,
    })
    const client = new OperatorApiClient({
      url: 'http://operator.test',
      token: mintToken(secret, {
        version: 1,
        internalOperator: { user: 'Ada', repo: repo },
        exp: now.getTime() + 60_000,
      }),
      fetchFn: fetchFor(server),
    })
    const build = await client.getBuild(repo, 'demo')
    expect(build.dashboardRow).toMatchObject({ slug: 'demo', status: 'cleaning' })
    expect(build.dashboardRow).not.toBeNull()
    expect((await client.dashboard(repo)).model.builds).toContainEqual(build.dashboardRow!)
  })

  test('a registered project with no dispatcher run opens its dashboard; build detail refuses typed', async () => {
    const store = await runningStore()
    await store.ensureRepo(repo)
    const server = createOperatorServer({ projects: testProjects([repo]), store, secret, clock })
    const fetchFn = fetchFor(server)
    const token = mintToken(secret, {
      version: 1,
      internalOperator: { user: 'Ada', repo: repo },
      exp: now.getTime() + 60_000,
    })
    const client = new OperatorApiClient({ url: 'http://operator.test', token, fetchFn })
    const snapshot = await client.dashboard(repo)
    expect(snapshot.model).toMatchObject({ configuration: 'no-dispatcher-run', builds: [] })
    const error = await client.getBuild(repo, 'demo').catch((caught) => caught)
    expect(error).toBeInstanceOf(OperatorApiError)
    expect(error).toMatchObject({ status: 409, kind: 'conflict', code: 'no-dispatcher-run' })
  })

  test('cross-repository builds are consistently hidden and retry rejects text', async () => {
    const store = await runningStore()
    const client = new OperatorApiClient({
      url: 'http://operator.test',
      token: mintToken(secret, {
        version: 1,
        internalOperator: { user: 'Ada', repo: repo },
        exp: now.getTime() + 60_000,
      }),
      fetchFn: fetchFor(
        createOperatorServer({
          projects: testProjects([repo, '/another-repo', 'https://github.com/acme/disabled']),
          store,
          secret,
          clock,
        }),
      ),
    })
    for (const call of [
      () => client.getBuild('/another-repo', 'demo'),
      () => client.controlBuild('/another-repo', 'demo', { action: 'pause' }),
      () => client.answer('/another-repo', 'demo', { resolution: 'retry' }),
      () => client.downloadArtifact('/another-repo', 'demo', 'notes'),
    ]) {
      const error = await call().catch((caught) => caught)
      expect(error).toMatchObject({ status: 403, kind: 'auth' })
      expect((error as Error).message).toBe('wrong project')
    }

    const response = await fetchFor(
      createOperatorServer({
        projects: testProjects([repo, '/another-repo', 'https://github.com/acme/disabled']),
        store,
        secret,
        clock,
      }),
    )(`http://operator.test/operator/v1/repos/${encodeURIComponent(repo)}/builds/demo/answer`, {
      method: 'POST',
      headers: {
        authorization: `Bearer ${mintToken(secret, { version: 1, internalOperator: { user: 'Ada', repo: repo }, exp: now.getTime() + 60_000 })}`,
        [AUTOBUILD_VERSION_HEADER]: AUTOBUILD_VERSION,
        [REMOTE_STORE_PROTOCOL_VERSION_HEADER]: REMOTE_STORE_PROTOCOL_VERSION,
        'content-type': 'application/json',
      },
      body: JSON.stringify({ resolution: 'retry', text: 'stray guidance' }),
    })
    expect(response.status).toBe(400)
    expect(await response.json()).toMatchObject({ kind: 'validation' })
  })

  test('version validation precedes authentication and terminal refusal text survives', async () => {
    const store = await runningStore()
    await store.append('demo', {
      actor: DISPATCHER,
      type: 'build.completed',
      payload: { outcome: 'merged' },
    })
    const server = createOperatorServer({
      projects: testProjects([repo, '/another-repo', 'https://github.com/acme/disabled']),
      store,
      secret,
      clock,
    })
    const skew = await server.fetch(
      new Request(`http://operator.test/operator/v1/repos/${encodeURIComponent(repo)}/builds`),
    )
    expect(skew.status).toBe(409)
    expect(await skew.json()).toMatchObject({ kind: 'conflict' })

    const client = new OperatorApiClient({
      url: 'http://operator.test',
      token: mintToken(secret, {
        version: 1,
        internalOperator: { user: 'Ada', repo: repo },
        exp: now.getTime() + 60_000,
      }),
      fetchFn: fetchFor(server),
    })
    const error = await client
      .controlBuild(repo, 'demo', { action: 'pause' })
      .catch((caught) => caught)
    expect(error).toMatchObject({ status: 409, kind: 'refusal', code: 'inactive' })
    expect((error as Error).message).toBe(
      'build "demo" is not active (status: done); build controls require running, paused, or blocked',
    )

    // An escalation raised after completion is acknowledged, never reopened.
    await store.append('demo', {
      actor: KERNEL,
      type: 'escalation.raised',
      payload: {
        id: 'integration-audit-op',
        phase: 'verify:integration',
        source: 'agent',
        question: 'Integration result requires attention',
      },
    })
    const revise = await client
      .answer(repo, 'demo', { resolution: 'revise-spec', origin: 'body', body: '# Spec' })
      .catch((caught) => caught)
    expect(revise).toMatchObject({ status: 409, kind: 'refusal', code: 'inactive' })
    expect(await client.answer(repo, 'demo', { resolution: 'retry' })).toMatchObject({
      kind: 'answered',
      count: 1,
      resolution: 'retry',
      resumed: false,
      acknowledged: true,
    })
    expect((await store.getEvents('demo')).map((event) => event.type).slice(-3)).toEqual([
      'build.completed',
      'escalation.raised',
      'escalation.answered',
    ])
  })
})

describe('operator session routes', () => {
  const AGENT = agentActor('orchestrator', 'os_turn')

  function operatorClient(
    server: { fetch(req: Request): Promise<Response> },
    user: string,
  ): OperatorApiClient {
    return new OperatorApiClient({
      url: 'http://operator.test',
      token: mintToken(secret, {
        version: 1,
        internalOperator: { user, repo },
        exp: now.getTime() + 60_000,
      }),
      fetchFn: fetchFor(server),
    })
  }

  async function startTurn(store: MemoryBuildStore, sessionId: string): Promise<string> {
    const stream = await store.createStream({ kind: 'session', session: sessionId }, 'turn t1')
    await store.appendSessionEvent(sessionId, {
      actor: AGENT,
      type: 'turn.started',
      payload: { turn: 't1', stream: stream.id, trigger: { kind: 'message', messageSeq: 2 } },
    })
    await store.appendStreamParts(stream.id, [{ type: 'text-delta', id: 't', delta: 'working' }])
    return stream.id
  }

  for (const legacy of [false, true]) {
    test(`enabled sandbox sessions record only facts, legacy=${legacy}`, async () => {
      const store = new MemoryBuildStore({ clock })
      await store.ensureRepo(repo)
      await store.putRepoArtifact(repo, {
        kind: 'dispatcher-effective-config',
        content: JSON.stringify({
          tickets: { source: 'file', readyState: 'ready' },
          orchestrator: {
            enabled: true,
            ...(legacy
              ? { model: 'test/old', invocationBudgetSeconds: 240, approvals: [], wake: ['*'] }
              : {}),
          },
        }),
      })
      const server = createOperatorServer({ projects: testProjects([repo]), store, secret, clock })
      const ada = operatorClient(server, 'Ada')
      const created = await ada.createSession(repo, { title: 'inert' })
      expect((await store.getSessionEvents(created.id)).map((e) => e.type)).toEqual([
        'session.created',
      ])
      const post = async (suffix: string, body: object, method = 'POST') =>
        server.fetch(
          new Request(
            `http://operator.test/operator/v1/repos/${encodeURIComponent(repo)}/sessions/${created.id}/${suffix}`,
            {
              method,
              headers: {
                authorization: `Bearer ${mintToken(secret, { version: 1, internalOperator: { user: 'Ada', repo }, exp: now.getTime() + 60_000 })}`,
                [AUTOBUILD_VERSION_HEADER]: AUTOBUILD_VERSION,
                [REMOTE_STORE_PROTOCOL_VERSION_HEADER]: REMOTE_STORE_PROTOCOL_VERSION,
                'content-type': 'application/json',
              },
              body: JSON.stringify(body),
            },
          ),
        )
      expect(await (await post('messages', { text: 'hello' })).json()).toEqual({ ok: true })
      expect(await (await post('wake', { globs: ['escalation.*'] }, 'PUT')).json()).toEqual({
        ok: true,
      })
      const stream = await startTurn(store, created.id)
      await store.appendSessionEvent(created.id, {
        actor: AGENT,
        type: 'approval.requested',
        payload: { turn: 't1', toolCallId: 'c1', toolName: 'notes.write', input: {} },
      })
      await store.appendSessionEvent(created.id, {
        actor: AGENT,
        type: 'turn.suspended',
        payload: { turn: 't1', cause: 'approval' },
      })
      const before = await store.readStream(stream)
      expect(
        await (
          await post('approvals', { turn: 't1', toolCallId: 'c1', decision: 'approve' })
        ).json(),
      ).toEqual({ ok: true })
      const state = reduceSession(await store.getSessionEvents(created.id))
      expect(state.pendingApproval).toBeUndefined()
      expect(state.status).toBe('suspended')
      expect(await store.readStream(stream)).toEqual(before)
      expect((await store.getSessionEvents(created.id)).map((e) => e.type)).toEqual([
        'session.created',
        'message.posted',
        'session.wake-set',
        'turn.started',
        'approval.requested',
        'turn.suspended',
        'approval.answered',
      ])
      await ada.archiveSession(repo, created.id)
      expect((await store.getSessionEvents(created.id)).at(-1)?.type).toBe('session.archived')
      expect(await store.readStream(stream)).toEqual(before)
    })
  }

  test('requires an operator token; raw store and deployment tokens are 403', async () => {
    const store = await runningStore()
    const server = createOperatorServer({
      projects: testProjects([repo, '/another-repo', 'https://github.com/acme/disabled']),
      store,
      secret,
      clock,
    })
    for (const token of [
      mintToken(secret, { build: '*', session: '*', exp: now.getTime() + 60_000 }),
      mintToken(secret, { operator: true, session: '*', exp: now.getTime() + 60_000 }),
    ]) {
      const response = await server.fetch(
        new Request(`http://operator.test/operator/v1/repos/${encodeURIComponent(repo)}/sessions`, {
          headers: {
            authorization: `Bearer ${token}`,
            [AUTOBUILD_VERSION_HEADER]: AUTOBUILD_VERSION,
            [REMOTE_STORE_PROTOCOL_VERSION_HEADER]: REMOTE_STORE_PROTOCOL_VERSION,
          },
        }),
      )
      expect(response.status).toBe(401)
    }
  })

  test('session lifecycle: ownership, attribution, approval matching, archive, turn stream', async () => {
    const store = new MemoryBuildStore({ clock })
    const server = createOperatorServer({
      projects: testProjects([repo, '/another-repo', 'https://github.com/acme/disabled']),
      store,
      secret,
      clock,
    })
    const ada = operatorClient(server, 'Ada')
    const bob = operatorClient(server, 'Bob')

    // Create: attributed to the signed-in operator.
    const created = await ada.createSession(repo, { title: 'orchestrator' })
    expect(created.id).toMatch(/^os_/)
    expect(created.operator).toBe('Ada')
    const foreign = await bob.createSession(repo, { title: 'bob' })

    // List: both sessions of the repo, newest update first (with a frozen
    // clock the insertion order stands in for the tie-break).
    expect((await bob.listSessions(repo)).map((s) => s.id).sort()).toEqual(
      [foreign.id, created.id].sort(),
    )

    // A turn on Ada's session so views have content.
    await startTurn(store, created.id)
    const view = await bob.getSession(repo, created.id)
    expect(view.session.operator).toBe('Ada')
    expect(view.state.status).toBe('running')
    expect(view.turns).toEqual([
      {
        turn: 't1',
        stream: expect.any(String),
        startedSeq: 2,
        trigger: { kind: 'message', messageSeq: 2 },
        state: 'open',
      },
    ])

    // Same-repo operators read but cannot write to someone else's session.
    await expect(bob.postSessionMessage(repo, created.id, { text: 'hi' })).rejects.toMatchObject({
      status: 403,
    })
    await expect(bob.archiveSession(repo, created.id)).rejects.toMatchObject({ status: 403 })
    await expect(
      bob.answerSessionApproval(repo, created.id, {
        turn: 't1',
        toolCallId: 'c1',
        decision: 'approve',
      }),
    ).rejects.toMatchObject({ status: 403 })
    await expect(bob.getSession(repo, created.id)).resolves.toBeDefined()

    // Owner writes are attributed to the signed-in operator, never a
    // client-supplied identity, and never carry a via marker.
    await ada.postSessionMessage(repo, created.id, { text: 'fix the login flow' })
    await ada.setSessionWake(repo, created.id, { globs: ['escalation.raised'] })
    const events = await store.getSessionEvents(created.id)
    for (const event of events) {
      expect((event.actor as { via?: unknown }).via).toBeUndefined()
      if (event.type !== 'turn.started') {
        expect(event.actor).toEqual({ kind: 'human', user: 'Ada' })
      }
    }

    // Approvals: no matching pending approval, a mismatched tool call id, or
    // an unknown turn is a 409 refusal.
    await expect(
      ada.answerSessionApproval(repo, created.id, {
        turn: 't1',
        toolCallId: 'c1',
        decision: 'approve',
      }),
    ).rejects.toMatchObject({ status: 409 })
    await store.appendSessionEvent(created.id, {
      actor: AGENT,
      type: 'approval.requested',
      payload: { turn: 't1', toolCallId: 'c1', toolName: 'bash', input: { command: 'ls' } },
    })
    expect((await ada.getSession(repo, created.id)).state.status).toBe('awaiting-approval')
    await expect(
      ada.answerSessionApproval(repo, created.id, {
        turn: 't1',
        toolCallId: 'c9',
        decision: 'deny',
      }),
    ).rejects.toMatchObject({ status: 409 })
    await ada.answerSessionApproval(repo, created.id, {
      turn: 't1',
      toolCallId: 'c1',
      decision: 'deny',
    })
    const answered = await ada.getSession(repo, created.id)
    // The answer clears the pending approval; the turn here was never
    // suspended (the runner suspended nothing), so the open turn keeps the
    // session `running` — only `turn.resumed` matters for suspended turns.
    expect(answered.state.status).toBe('running')
    expect(answered.state.pendingApproval).toBeUndefined()

    // Turn stream read; readable by any operator of the repo; unknown turn 404s.
    await expect(
      operatorClient(server, 'Bob').readSessionTurnStream(repo, created.id, 't1', {}),
    ).resolves.toMatchObject({ status: 'open' })
    await expect(
      ada.readSessionTurnStream(repo, created.id, 't-missing', {}),
    ).rejects.toMatchObject({ status: 404 })

    // Archive: owner only; archived sessions are read-only for everyone.
    await ada.archiveSession(repo, created.id)
    await expect(ada.getSession(repo, created.id)).resolves.toMatchObject({
      state: { status: 'archived' },
    })
    for (const attempt of [
      () => ada.postSessionMessage(repo, created.id, { text: 'hello?' }),
      () => ada.setSessionWake(repo, created.id, { globs: [] }),
      () => ada.archiveSession(repo, created.id),
      () =>
        ada.answerSessionApproval(repo, created.id, {
          turn: 't1',
          toolCallId: 'c1',
          decision: 'deny',
        }),
    ]) {
      await expect(attempt()).rejects.toMatchObject({ status: 409 })
    }

    // Bob's own session is untouched by all of this.
    expect((await bob.getSession(repo, foreign.id)).session.operator).toBe('Bob')
    await bob.archiveSession(repo, foreign.id)
  })

  test('unknown sessions are 404 wherever they are addressed', async () => {
    const store = await runningStore()
    const server = createOperatorServer({
      projects: testProjects([repo, '/another-repo', 'https://github.com/acme/disabled']),
      store,
      secret,
      clock,
    })
    const ada = operatorClient(server, 'Ada')
    await expect(ada.getSession(repo, 'os_nope')).rejects.toMatchObject({ status: 404 })
    await expect(ada.postSessionMessage(repo, 'os_nope', { text: 'hi' })).rejects.toMatchObject({
      status: 404,
    })
    await expect(ada.listSessions(repo)).resolves.toEqual([])
  })
})

describe('session-archive sandbox release hook (AUT-340)', () => {
  function operatorClient(
    server: { fetch(req: Request): Promise<Response> },
    user: string,
  ): OperatorApiClient {
    return new OperatorApiClient({
      url: 'http://operator.test',
      token: mintToken(secret, {
        version: 1,
        internalOperator: { user, repo },
        exp: now.getTime() + 60_000,
      }),
      fetchFn: fetchFor(server),
    })
  }

  test('archiving an operator’s last open session releases and journals; one of several does not', async () => {
    const store = new MemoryBuildStore({ clock })
    const calls: Array<{ identity: string; repo: string }> = []
    const sandbox = {
      release: async (identity: string, input: { repo: string }) => {
        calls.push({ identity, repo: input.repo })
      },
    }
    const server = createOperatorServer({
      projects: testProjects([repo, '/another-repo', 'https://github.com/acme/disabled']),
      store,
      secret,
      clock,
      sandbox: sandbox as never,
    })
    const ada = operatorClient(server, 'Ada')
    const first = await ada.createSession(repo, { title: 'one' })
    const second = await ada.createSession(repo, { title: 'two' })

    // Archiving one of several open sessions does not release.
    await ada.archiveSession(repo, first.id)
    expect(calls).toEqual([])

    // Archiving the last open session releases the operator's sandbox.
    await ada.archiveSession(repo, second.id)
    expect(calls).toEqual([{ identity: 'Ada', repo }])
  })

  test('no backend → no release; release of a never-provisioned operator is a silent no-op', async () => {
    const store = new MemoryBuildStore({ clock })
    const server = createOperatorServer({
      projects: testProjects([repo, '/another-repo', 'https://github.com/acme/disabled']),
      store,
      secret,
      clock,
    })
    const ada = operatorClient(server, 'Ada')
    const session = await ada.createSession(repo, { title: 'x' })
    await ada.archiveSession(repo, session.id)
    expect((await store.listSessions(repo)).length).toBe(1)

    // A never-provisioned operator: the service's release is a no-op, so the
    // hook must not error even when it fires.
    const sandbox = {
      release: async () => undefined,
    }
    const secondServer = createOperatorServer({
      projects: testProjects([repo, '/another-repo', 'https://github.com/acme/disabled']),
      store,
      secret,
      clock,
      sandbox: sandbox as never,
    })
    const client = operatorClient(secondServer, 'Solo')
    const solo = await client.createSession(repo, { title: 'y' })
    await client.archiveSession(repo, solo.id)
  })
})

describe('the generic tools route', () => {
  const via = { kind: 'mcp', client: 'claude' } as const

  function toolsFetch(server: { fetch(req: Request): Promise<Response> }, token: string) {
    return async (repoPath: string, tool: string, input?: unknown): Promise<Response> =>
      server.fetch(
        new Request(
          `http://operator.test/operator/v1/repos/${encodeURIComponent(repoPath)}/tools/${tool}`,
          {
            method: 'POST',
            headers: {
              authorization: `Bearer ${token}`,
              [AUTOBUILD_VERSION_HEADER]: AUTOBUILD_VERSION,
              [REMOTE_STORE_PROTOCOL_VERSION_HEADER]: REMOTE_STORE_PROTOCOL_VERSION,
              ...(input !== undefined ? { 'content-type': 'application/json' } : {}),
            },
            ...(input !== undefined ? { body: JSON.stringify(input) } : {}),
          },
        ),
      )
  }

  test('a token carrying via stamps it onto the executed registry writes', async () => {
    const store = await runningStore()
    const server = createOperatorServer({
      projects: testProjects([repo, '/another-repo', 'https://github.com/acme/disabled']),
      store,
      secret,
      clock,
    })
    const token = mintToken(secret, {
      version: 1,
      internalOperator: { user: 'Ada', repo: repo },
      via,
      exp: now.getTime() + 60_000,
    })
    const call = toolsFetch(server, token)
    const response = await call(repo, 'repository.settings', {
      repo,
      setting: 'intake',
      enabled: false,
    })
    expect(response.status).toBe(200)
    expect(await response.json()).toMatchObject({ enabled: false })
    const event = (await store.getRepoEvents(repo)).at(-1)
    expect(event?.actor).toEqual({ kind: 'human', user: 'Ada', via })

    const cleared = await call(repo, 'repository.forge_clear', {
      repo,
      forge: 'github',
      reason: 'bad recorded deadline',
    })
    expect(cleared.status).toBe(200)
    expect(await cleared.json()).toMatchObject({
      event: {
        type: 'dispatcher.forge-recovered',
        actor: { kind: 'human', user: 'Ada', via },
        payload: { forge: 'github', reason: 'bad recorded deadline' },
      },
    })
    const before = await store.getRepoEvents(repo)
    expect(
      (await call(repo, 'repository.forge_clear', { repo, forge: 'github', reason: ' ' })).status,
    ).toBe(400)
    expect(
      (
        await call('/another-repo', 'repository.forge_clear', {
          repo: '/another-repo',
          forge: 'github',
          reason: 'override',
        })
      ).status,
    ).toBe(403)
    expect(await store.getRepoEvents(repo)).toEqual(before)

    // The same route executes any tool from the closed table.
    const read = await call(repo, 'builds.list', { repo, scope: 'all' })
    expect(read.status).toBe(200)
    expect(((await read.json()) as { slug: string }[]).map((build) => build.slug)).toEqual(['demo'])
  })

  test('a via-less token leaves actors unmarked', async () => {
    const store = await runningStore()
    const server = createOperatorServer({
      projects: testProjects([repo, '/another-repo', 'https://github.com/acme/disabled']),
      store,
      secret,
      clock,
    })
    const token = mintToken(secret, {
      version: 1,
      internalOperator: { user: 'Ada', repo: repo },
      exp: now.getTime() + 60_000,
    })
    const call = toolsFetch(server, token)
    const response = await call(repo, 'notes.write', { repo, document: 'hello' })
    expect(response.status).toBe(200)
    const artifact = await store.getRepoArtifact(repo, 'operator-notes')
    expect(artifact?.meta.metadata).toEqual({ user: 'Ada' })
  })

  test('unknown tools, mismatched bodies, and refusals keep their failure shapes', async () => {
    const store = await runningStore()
    const server = createOperatorServer({
      projects: testProjects([repo, '/another-repo', 'https://github.com/acme/disabled']),
      store,
      secret,
      clock,
    })
    const token = mintToken(secret, {
      version: 1,
      internalOperator: { user: 'Ada', repo: repo },
      exp: now.getTime() + 60_000,
    })
    const call = toolsFetch(server, token)

    // Unknown tool: registry.call refuses not-found → 404.
    const unknown = await call(repo, 'nope.tool', { repo })
    expect(unknown.status).toBe(404)
    expect(await unknown.json()).toMatchObject({ kind: 'not-found' })

    // A body repo that disagrees with the path repository → 400.
    const mismatch = await call(repo, 'builds.list', { repo: 'acme/other', scope: 'all' })
    expect(mismatch.status).toBe(400)
    expect(await mismatch.json()).toMatchObject({ kind: 'validation' })

    // A non-object body → 400.
    const nonObject = await toolsFetch(server, token)(repo, 'builds.list', ['nope'])
    expect(nonObject.status).toBe(400)

    // A registry validation refusal → 400 with the registry's message.
    const invalid = await call(repo, 'builds.list', { repo, scope: 'nope' })
    expect(invalid.status).toBe(400)
    expect(await invalid.json()).toMatchObject({ kind: 'validation' })

    // A domain refusal (unknown build) → 404 via the deterministic mapping.
    const refused = await call(repo, 'builds.get', { repo, slug: 'os_nope' })
    expect(refused.status).toBe(404)
    expect(await refused.json()).toMatchObject({ kind: 'not-found' })
  })

  test('every registry failure kind maps to its documented status', () => {
    expect(REGISTRY_ERROR_STATUS).toEqual({
      validation: 400,
      auth: 403,
      'not-found': 404,
      conflict: 409,
      refusal: 409,
      internal: 500,
    })
  })
})

describe('the sandbox resolver (#1219)', () => {
  const enabledRepo = repo
  const disabledRepo = 'https://github.com/acme/disabled'

  function stubResolver() {
    const resolutions: { repo: string; oidcToken?: string }[] = []
    const releases: string[] = []
    const execs: { identity: string; command: string }[] = []
    let disposals = 0
    const backend = {
      canPublish: true,
      dispose: async () => {
        disposals++
      },
      release: async (identity: string) => {
        releases.push(identity)
      },
      exec: async (identity: string, input: { command: string }) => {
        execs.push({ identity, command: input.command })
        return { exitCode: 0, stdout: 'ok', stderr: '' }
      },
    }
    const resolver = {
      canPublish: true,
      resolve: async (repoArg: string, credentials?: { oidcToken?: string }) => {
        resolutions.push({
          repo: repoArg,
          ...(credentials?.oidcToken ? { oidcToken: credentials.oidcToken } : {}),
        })
        if (repoArg === disabledRepo)
          throw new SandboxUnavailableError('orchestrator-disabled', 'orchestrator is disabled')
        return backend as never
      },
    }
    return { resolver, resolutions, releases, execs, disposals: () => disposals }
  }

  function request(
    repoArg: string,
    path: string,
    user: string,
    body: unknown,
    oidcToken?: string,
  ): Request {
    return new Request(
      `http://operator.test/operator/v1/repos/${encodeURIComponent(repoArg)}/${path}`,
      {
        method: 'POST',
        headers: {
          authorization: `Bearer ${mintToken(secret, {
            version: 1,
            internalOperator: { user, repo: repoArg },
            exp: now.getTime() + 60_000,
          })}`,
          [AUTOBUILD_VERSION_HEADER]: AUTOBUILD_VERSION,
          [REMOTE_STORE_PROTOCOL_VERSION_HEADER]: REMOTE_STORE_PROTOCOL_VERSION,
          'content-type': 'application/json',
          ...(oidcToken !== undefined ? { 'x-vercel-oidc-token': oidcToken } : {}),
        },
        body: JSON.stringify(body),
      },
    )
  }

  test('tool calls resolve per call with the request credential and refuse with a typed code', async () => {
    const store = new MemoryBuildStore({ clock })
    const stub = stubResolver()
    const server = createOperatorServer({
      projects: testProjects([enabledRepo, disabledRepo]),
      store,
      secret,
      clock,
      sandboxResolver: stub.resolver,
    })
    expect(server.tools).toEqual(operatorToolTable({ canPublish: true }))

    const refused = await server.fetch(
      request(disabledRepo, 'tools/sandbox.exec', 'Ada', { repo: disabledRepo, command: 'ls' }),
    )
    expect(refused.status).toBe(409)
    expect(await refused.json()).toEqual({
      kind: 'refusal',
      error: 'orchestrator is disabled',
      code: 'sandbox-orchestrator-disabled',
    })

    const served = await server.fetch(
      request(
        enabledRepo,
        'tools/sandbox.exec',
        'Ada',
        { repo: enabledRepo, command: 'ls' },
        'oidc-canary',
      ),
    )
    expect(served.status).toBe(200)
    expect(await served.json()).toEqual({ exitCode: 0, stdout: 'ok', stderr: '' })
    expect(stub.execs).toEqual([{ identity: 'Ada', command: 'ls' }])
    expect(stub.resolutions).toEqual([
      { repo: disabledRepo },
      { repo: enabledRepo, oidcToken: 'oidc-canary' },
    ])
  })

  test('the archive releases through the resolver, never disposes, and a refusal releases nothing', async () => {
    const store = new MemoryBuildStore({ clock })
    const stub = stubResolver()
    const server = createOperatorServer({
      projects: testProjects([enabledRepo, disabledRepo]),
      store,
      secret,
      clock,
      sandboxResolver: stub.resolver,
    })
    const archive = async (repoArg: string, oidcToken?: string) => {
      const created = await server.fetch(
        request(repoArg, 'sessions', 'Ada', { title: 'one' }, oidcToken),
      )
      expect(created.status).toBe(201)
      const { id } = (await created.json()) as { id: string }
      const archived = await server.fetch(
        request(repoArg, `sessions/${id}/archive`, 'Ada', {}, oidcToken),
      )
      expect(archived.status).toBe(200)
    }
    await archive(enabledRepo, 'oidc-canary')
    expect(stub.releases).toEqual(['Ada'])
    expect(stub.resolutions).toEqual([{ repo: enabledRepo, oidcToken: 'oidc-canary' }])
    await archive(disabledRepo)
    expect(stub.releases).toEqual(['Ada'])
    expect(stub.disposals()).toBe(0)
  })
})

describe('project registration boundary', () => {
  test('every operator route refuses removed repositories before touching persistence', async () => {
    const projects = testProjects([repo])
    const store = new MemoryBuildStore({ clock })
    const server = createOperatorServer({ store, secret, clock, projects })
    const client = new OperatorApiClient({
      url: 'http://operator.test',
      fetchFn: fetchFor(server),
      token: mintToken(secret, {
        version: 1,
        internalOperator: { user: 'Ada', repo: repo },
        exp: clock().getTime() + 60_000,
      }),
    })
    expect(await client.repositoryStatus(repo)).toMatchObject({ repo })
    await projects.remove(repo, 'Ada')
    // Any store access after removal would turn the response into a 500.
    const unavailable = () => {
      throw new Error('denied request reached persistence')
    }
    store.listBuilds = unavailable
    store.getBuild = unavailable
    store.getRepoEvents = unavailable
    for (const user of ['Ada', 'Grace']) {
      const headers = {
        authorization: `Bearer ${mintToken(secret, { version: 1, internalOperator: { user, repo }, exp: clock().getTime() + 60_000 })}`,
        [AUTOBUILD_VERSION_HEADER]: AUTOBUILD_VERSION,
        [REMOTE_STORE_PROTOCOL_VERSION_HEADER]: REMOTE_STORE_PROTOCOL_VERSION,
        'content-type': 'application/json',
      }
      for (const [method, suffix] of [
        ['GET', 'dashboard'],
        ['GET', 'status'],
        ['GET', 'builds'],
        ['GET', 'builds/demo'],
        ['GET', 'builds/demo/artifacts/notes'],
        ['POST', 'builds/demo/control'],
        ['PUT', 'settings/intake'],
        ['POST', 'bulk-control'],
        ['POST', 'harvest/control'],
        ['GET', 'tickets'],
        ['POST', 'tickets'],
        ['GET', 'sessions'],
        ['POST', 'sessions'],
        ['POST', 'tools/repository.settings'],
      ]) {
        const response = await server.fetch(
          new Request(
            `http://operator.test/operator/v1/repos/${encodeURIComponent(repo)}/${suffix}`,
            {
              method,
              headers,
              ...(['GET', 'HEAD'].includes(method!) ? {} : { body: '{}' }),
            },
          ),
        )
        expect(response.status).toBe(403)
        expect(await response.json()).toMatchObject({
          kind: 'auth',
          error: 'project not registered',
        })
      }
    }
  })
})
