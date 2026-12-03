import { BuildFeedUnsupportedError, BuildFeedValidationError } from '../build-feed'
import { StoreWriteTooLargeError } from './errors'
import { ArtifactMetaUnsupportedError } from '../artifact-meta'
import { OpenBuildsCapabilityError } from '../open-builds'
import { READ_CATALOG_IDENTITY } from '../../events/compatibility'
import { CATALOG_IDENTITY_HEADER } from './version'
import { STORE_CALLER_HEADER, withCallerStage, withStoreCaller } from '../caller-attribution'
/**
 * Client-only unit coverage for RemoteBuildStore (SPEC §7.2 adapter 2): the
 * client is driven against a recording fake `fetchFn` whose canned responses
 * are parsed through the same wire schemas in protocol.ts the real server
 * composes, so the fake answers in genuine wire vocabulary. The other half of
 * the seam — client → real HTTP → server over a real socket — runs in
 * packages/hosted-store-service/src/remote-store.seam.integration.test.ts; no server or
 * store fixture is created here.
 *
 * Pinned as core surface: request shape per route family, version/auth header
 * stamping, the D6 deposits convention (sentinel placeholder revisions), D6/D8
 * error rehydration, held-read abort semantics (AUT-380 client mirror), the
 * bounded-wait subscribe default (AUT-334), and scoped-token
 * minting/verification (§8.1 [D8]).
 */
import { describe, expect, test } from 'bun:test'
import { createHmac } from 'node:crypto'
import { EventValidationError } from '../../events/catalog'
import { classifyAuthorityReadError } from '../../processes/harvest-execution-state'
import { agentActor, DISPATCHER, humanActor } from '../../events/envelope'
import {
  harvestStartedWrite,
  messagePostedWrite,
  sampleBuildInput,
  sampleEventWrite,
  turnStartedWrite,
} from '../contract'
import {
  STREAM_FORMAT,
  StreamBatchTooLargeError,
  StreamClosedError,
  type StreamChunk,
  type StreamRead,
  type StreamRecord,
} from '../streams/types'
import { textContent, toBytes } from '../types'
import { AuthError, REMOTE_EVENT_WAIT_SECONDS, RemoteBuildStore } from './client'
import { RemoteUnavailableError } from './retry'
import { creationBuildSlug } from '../../kernel/build-creation'
import { MemoryBuildStore } from '../memory'
import {
  artifactGetResponseSchema,
  artifactMetaWireSchema,
  buildDigestListSchema,
  buildRecordListSchema,
  buildRecordWireSchema,
  conditionalEventResponseSchema,
  depositsResponseSchema,
  encodeBase64,
  errorBodySchema,
  eventEnvelopeWireSchema,
  placeholderRev,
  repoDepositsResponseSchema,
  repositoryArtifactGetResponseSchema,
  repositoryArtifactMetaWireSchema,
  repositoryEventEnvelopeWireSchema,
  repositoryRecordWireSchema,
  sessionArtifactMetaWireSchema,
  sessionDepositsResponseSchema,
  sessionEventEnvelopeWireSchema,
  sessionRecordListSchema,
  sessionRecordWireSchema,
  streamChunkWireSchema,
  streamReadWireSchema,
  streamRecordListSchema,
  streamRecordWireSchema,
} from './protocol'
import { mintToken, verifyToken, type TokenScope } from './token'
import {
  AUTOBUILD_VERSION,
  AUTOBUILD_VERSION_HEADER,
  REMOTE_STORE_PROTOCOL_VERSION,
  REMOTE_STORE_PROTOCOL_VERSION_HEADER,
} from './version'

// ── The fake fetch ───────────────────────────────────────────────────────────

interface RecordedCall {
  url: string
  method: string
  headers: Record<string, string>
  body: unknown
  signal: AbortSignal | null | undefined
}

interface CannedResponse {
  status?: number
  body?: unknown
  /** Simulate a non-JSON response (a gateway error page): `json()` rejects. */
  jsonThrows?: boolean
}

/** Canned-exchange fetch: dequeues one response per request, records each.
 * Bun's `fetch` type carries a `preconnect` member the fake never uses. */
function fakeFetch(responses: CannedResponse[]) {
  const calls: RecordedCall[] = []
  const fetchFn = (async (input: string | URL | Request, init?: RequestInit): Promise<Response> => {
    calls.push({
      url: typeof input === 'string' ? input : input instanceof URL ? input.toString() : input.url,
      method: init?.method ?? 'GET',
      headers: (init?.headers ?? {}) as Record<string, string>,
      body: init?.body !== undefined ? JSON.parse(init.body as string) : undefined,
      signal: init?.signal,
    })
    const next = responses.shift()
    if (!next) throw new Error('fakeFetch: no canned response left')
    const status = next.status ?? 200
    return {
      headers: new Headers({ [CATALOG_IDENTITY_HEADER]: READ_CATALOG_IDENTITY }),
      ok: status < 400,
      status,
      json: async () => {
        if (next.jsonThrows) throw new Error('invalid json')
        // Array fixtures describe event contents; protocol 7 wraps build pages.
        const call = calls.at(-1)!
        if (
          status < 400 &&
          /\/builds\/[^/]+\/events\?/.test(call.url) &&
          Array.isArray(next.body)
        ) {
          const events = next.body as { seq: number }[]
          return {
            events,
            cursor: events.at(-1)?.seq ?? Number(new URL(call.url).searchParams.get('since') ?? 0),
            hasMore: false,
          }
        }
        return next.body
      },
    } as Response
  }) as unknown as typeof fetch
  return { fetchFn, calls }
}

function makeStore(
  responses: CannedResponse[],
  opts: { token?: string; url?: string } = {},
): { store: RemoteBuildStore; calls: RecordedCall[] } {
  const { fetchFn, calls } = fakeFetch(responses)
  const store = new RemoteBuildStore({
    url: opts.url ?? 'http://store.test',
    ...(opts.token !== undefined ? { token: opts.token } : {}),
    fetchFn,
    // Canned exchanges map one response each; retries have their own tests.
    retry: false,
  })
  expect(store.networkReads).toBe(true)
  return { store, calls }
}

async function rejectionOf(promise: Promise<unknown>): Promise<Error> {
  try {
    await promise
  } catch (error) {
    if (error instanceof Error) return error
    throw new Error(`expected an Error rejection, received ${String(error)}`)
  }
  throw new Error('expected promise to reject')
}

// ── Canned responses, built with the protocol's wire schemas ─────────────────

const T0 = '2026-07-15T12:00:00.000Z'
const AGENT = agentActor('implement', 's_test')

function wireError(
  error: string,
  kind: 'validation' | 'not-found' | 'auth' | 'conflict' | 'internal',
) {
  return errorBodySchema.parse({ error, kind })
}

function wireBuild(over: Record<string, unknown> = {}) {
  return buildRecordWireSchema.parse({
    slug: 'build-a',
    repo: 'acme/rate-limiter',
    createdAt: T0,
    updatedAt: T0,
    ...over,
  })
}

function wireEvent(over: Record<string, unknown> = {}) {
  return eventEnvelopeWireSchema.parse({
    build: 'build-a',
    seq: 1,
    ts: T0,
    actor: AGENT,
    type: 'observation.recorded',
    payload: { id: 'o_1', kind: 'followup', summary: 'sample observation' },
    ...over,
  })
}

function wireArtifactMeta(over: Record<string, unknown> = {}) {
  return artifactMetaWireSchema.parse({
    build: 'build-a',
    kind: 'plan',
    revision: 0,
    blobRef: 'sha256-plan',
    metadata: {},
    createdAt: T0,
    ...over,
  })
}

function wireRepo(over: Record<string, unknown> = {}) {
  return repositoryRecordWireSchema.parse({
    repo: 'acme/rate-limiter',
    createdAt: T0,
    updatedAt: T0,
    ...over,
  })
}

function wireRepoEvent(over: Record<string, unknown> = {}) {
  return repositoryEventEnvelopeWireSchema.parse({
    repo: 'acme/rate-limiter',
    seq: 1,
    ts: T0,
    actor: DISPATCHER,
    type: 'harvest.started',
    payload: { run: 'h_1' },
    ...over,
  })
}

function wireRepoArtifactMeta(over: Record<string, unknown> = {}) {
  return repositoryArtifactMetaWireSchema.parse({
    repo: 'acme/rate-limiter',
    kind: 'config',
    revision: 0,
    blobRef: 'sha256-config',
    metadata: {},
    createdAt: T0,
    ...over,
  })
}

function wireSession(over: Record<string, unknown> = {}) {
  return sessionRecordWireSchema.parse({
    id: 'os_1',
    repo: 'acme/rate-limiter',
    operator: 'op',
    createdAt: T0,
    updatedAt: T0,
    ...over,
  })
}

function wireSessionEvent(over: Record<string, unknown> = {}) {
  return sessionEventEnvelopeWireSchema.parse({
    session: 'os_1',
    seq: 1,
    ts: T0,
    actor: humanActor('op'),
    type: 'message.posted',
    payload: { text: 'hello' },
    ...over,
  })
}

function wireSessionArtifactMeta(over: Record<string, unknown> = {}) {
  return sessionArtifactMetaWireSchema.parse({
    session: 'os_1',
    kind: 'plan',
    revision: 0,
    blobRef: 'sha256-plan',
    metadata: {},
    createdAt: T0,
    ...over,
  })
}

function wireStream(over: Record<string, unknown> = {}): StreamRecord {
  return streamRecordWireSchema.parse({
    id: 'st_1',
    scope: { kind: 'build', build: 'build-a' },
    label: 'turn',
    format: STREAM_FORMAT,
    status: 'open',
    createdAt: T0,
    ...over,
  }) as StreamRecord
}

function wireChunk(over: Record<string, unknown> = {}): StreamChunk {
  return streamChunkWireSchema.parse({
    stream: 'st_1',
    seq: 1,
    ts: T0,
    parts: [{ type: 'text-delta', id: 't1', delta: 'working' }],
    ...over,
  }) as StreamChunk
}

function wireRead(over: Record<string, unknown> = {}): StreamRead {
  return streamReadWireSchema.parse({
    chunks: [wireChunk()],
    status: 'open',
    ...over,
  }) as StreamRead
}

// ── Request construction ─────────────────────────────────────────────────────

describe('request construction', () => {
  test('createBuild POSTs the wire input with version, auth, and JSON headers', async () => {
    const input = sampleBuildInput('build-a')
    const { store, calls } = makeStore([{ body: wireBuild() }], { token: 't0k' })

    const created = await store.createBuild(input)

    expect(created).toEqual(wireBuild())
    expect(calls).toHaveLength(1)
    expect(calls[0]?.url).toBe('http://store.test/builds')
    expect(calls[0]?.method).toBe('POST')
    expect(calls[0]?.headers).toEqual({
      [AUTOBUILD_VERSION_HEADER]: AUTOBUILD_VERSION,
      [REMOTE_STORE_PROTOCOL_VERSION_HEADER]: REMOTE_STORE_PROTOCOL_VERSION,
      authorization: 'Bearer t0k',
      'content-type': 'application/json',
    })
    expect(calls[0]?.body).toEqual(input)
  })

  test('a token-less client sends no authorization header', async () => {
    const { store, calls } = makeStore([{ body: wireBuild() }])
    await store.createBuild(sampleBuildInput('build-a'))
    expect(calls[0]?.headers.authorization).toBeUndefined()
    expect(calls[0]?.headers).toEqual({
      [AUTOBUILD_VERSION_HEADER]: AUTOBUILD_VERSION,
      [REMOTE_STORE_PROTOCOL_VERSION_HEADER]: REMOTE_STORE_PROTOCOL_VERSION,
      'content-type': 'application/json',
    })
  })

  test('requests carry the ambient caller at call time; an explicit caller wins', async () => {
    const { store, calls } = makeStore([{ body: wireBuild() }, { body: wireBuild() }], {
      token: 't0k',
    })
    await withStoreCaller({ kind: 'dispatcher', run: 'r1' }, () =>
      withCallerStage('janitor', () => store.createBuild(sampleBuildInput('build-a'))),
    )
    expect(calls[0]?.headers[STORE_CALLER_HEADER]).toBe('kind=dispatcher;run=r1;stage=janitor')
    expect(calls[0]?.headers[STORE_CALLER_HEADER]).not.toContain('t0k')
    await withStoreCaller({ kind: 'dispatcher' }, () => store.createBuild(sampleBuildInput('b')))
    expect(calls[1]?.headers[STORE_CALLER_HEADER]).toBe('kind=dispatcher')

    const pinned: string[] = []
    const fetchFn = (async (_input: unknown, init?: RequestInit) => {
      pinned.push(new Headers(init?.headers).get(STORE_CALLER_HEADER) ?? '')
      return pinned.length === 1
        ? Response.json({ error: 'unavailable', kind: 'error' }, { status: 503 })
        : Response.json(wireBuild())
    }) as unknown as typeof fetch
    const runnerStore = new RemoteBuildStore({
      url: 'http://store.test',
      fetchFn,
      caller: { kind: 'runner', runner: 'harvest', harvest: 'h1', execution: 'e1' },
      retry: { sleep: async () => {} },
    })
    await withStoreCaller({ kind: 'dispatcher', stage: 'intake' }, () =>
      runnerStore.getBuild('build-a'),
    )
    // The retried attempt carries the same attribution.
    expect(pinned).toEqual([
      'kind=runner;runner=harvest;harvest=h1;execution=e1',
      'kind=runner;runner=harvest;harvest=h1;execution=e1',
    ])
  })

  test('a trailing slash on the base URL is normalized away', async () => {
    const { store, calls } = makeStore([{ body: wireBuild() }], { url: 'http://store.test/' })
    await store.createBuild(sampleBuildInput('build-a'))
    expect(calls[0]?.url).toBe('http://store.test/builds')
  })

  interface RouteCase {
    responses: CannedResponse[]
    act: (store: RemoteBuildStore) => Promise<unknown>
    path: string
    method: 'GET' | 'POST'
  }

  test('every operation hits its route family with the right method and path', async () => {
    const cases: Record<string, RouteCase> = {
      getBuild: {
        responses: [{ body: wireBuild() }],
        act: (s) => s.getBuild('build-a'),
        path: '/builds/build-a',
        method: 'GET',
      },
      getRepoChangePosition: {
        responses: [{ body: { position: '0' } }],
        act: (s) => s.getRepoChangePosition('repo'),
        path: '/repos/repo/change-position',
        method: 'GET',
      },
      listBuildsForRepo: {
        responses: [{ body: [] }],
        act: (s) => s.listBuildsForRepo('repo'),
        path: '/repos/repo/builds',
        method: 'GET',
      },
      listBuildsChangedSince: {
        responses: [{ body: { position: '7', builds: [{ slug: 'a', position: '7' }] } }],
        act: (s) => s.listBuildsChangedSince('repo', '3'),
        path: '/repos/repo/changed-builds?since=3',
        method: 'GET',
      },
      listBuildsPage: {
        responses: [{ body: { builds: [], next: null } }],
        act: (s) => s.listBuildsPage('repo', { limit: 10 }),
        path: '/repos/repo/build-page?limit=10',
        method: 'GET',
      },
      listBuilds: {
        responses: [{ body: [] }],
        act: (s) => s.listBuilds(),
        path: '/builds',
        method: 'GET',
      },
      'append (slug is percent-encoded)': {
        responses: [{ body: wireEvent() }],
        act: (s) => s.append('build a/special', sampleEventWrite()),
        path: '/builds/build%20a%2Fspecial/events',
        method: 'POST',
      },
      appendIfCurrent: {
        responses: [{ body: conditionalEventResponseSchema.parse(wireEvent({ seq: 2 })) }],
        act: (s) => s.appendIfCurrent('build-a', 1, sampleEventWrite('next')),
        path: '/builds/build-a/events/conditional',
        method: 'POST',
      },
      putArtifact: {
        responses: [{ body: wireArtifactMeta() }],
        act: (s) => s.putArtifact('build-a', { kind: 'plan', content: 'p' }),
        path: '/builds/build-a/artifacts',
        method: 'POST',
      },
      getArtifact: {
        responses: [
          {
            body: artifactGetResponseSchema.parse({
              meta: wireArtifactMeta(),
              contentBase64: 'SGk=',
            }),
          },
        ],
        act: (s) => s.getArtifact('build-a', 'plan'),
        path: '/builds/build-a/artifacts?kind=plan',
        method: 'GET',
      },
      'getArtifact at rev': {
        responses: [
          {
            body: artifactGetResponseSchema.parse({
              meta: wireArtifactMeta({ revision: 2 }),
              contentBase64: 'SGk=',
            }),
          },
        ],
        act: (s) => s.getArtifact('build-a', 'plan', 2),
        path: '/builds/build-a/artifacts?kind=plan&rev=2',
        method: 'GET',
      },
      listArtifacts: {
        responses: [{ body: [] }],
        act: (s) => s.listArtifacts('build-a'),
        path: '/builds/build-a/artifact-list',
        method: 'GET',
      },
      'listArtifacts by kind': {
        responses: [{ body: [] }],
        act: (s) => s.listArtifacts('build-a', 'plan'),
        path: '/builds/build-a/artifact-list?kind=plan',
        method: 'GET',
      },
      claimLease: {
        responses: [{ body: { ok: true } }],
        act: (s) => s.claimLease('build-a', 'runner-1', 30_000),
        path: '/builds/build-a/lease/claim',
        method: 'POST',
      },
      heartbeat: {
        responses: [{ body: { ok: true } }],
        act: (s) => s.heartbeat('build-a', 'runner-1'),
        path: '/builds/build-a/lease/heartbeat',
        method: 'POST',
      },
      releaseLease: {
        responses: [{ body: { ok: true } }],
        act: (s) => s.releaseLease('build-a', 'runner-1'),
        path: '/builds/build-a/lease/release',
        method: 'POST',
      },
      ensureRepo: {
        responses: [{ body: wireRepo() }],
        act: (s) => s.ensureRepo('acme/rate-limiter'),
        path: '/repos',
        method: 'POST',
      },
      getRepo: {
        responses: [{ body: wireRepo() }],
        act: (s) => s.getRepo('acme/rate-limiter'),
        path: '/repos/acme%2Frate-limiter',
        method: 'GET',
      },
      appendRepo: {
        responses: [{ body: wireRepoEvent() }],
        act: (s) => s.appendRepo('acme/rate-limiter', harvestStartedWrite()),
        path: '/repos/acme%2Frate-limiter/events',
        method: 'POST',
      },
      appendRepoWithArtifacts: {
        responses: [
          {
            body: repoDepositsResponseSchema.parse({
              event: wireRepoEvent(),
              artifacts: [wireRepoArtifactMeta()],
            }),
          },
        ],
        act: (s) =>
          s.appendRepoWithArtifacts(
            'acme/rate-limiter',
            [{ kind: 'config', content: 'c' }],
            (deposited) => harvestStartedWrite('h_1', deposited[0]!.revision),
          ),
        path: '/repos/acme%2Frate-limiter/deposits',
        method: 'POST',
      },
      putRepoArtifact: {
        responses: [{ body: wireRepoArtifactMeta() }],
        act: (s) => s.putRepoArtifact('acme/rate-limiter', { kind: 'config', content: 'c' }),
        path: '/repos/acme%2Frate-limiter/artifacts',
        method: 'POST',
      },
      getRepoArtifact: {
        responses: [
          {
            body: repositoryArtifactGetResponseSchema.parse({
              meta: wireRepoArtifactMeta(),
              contentBase64: 'SGk=',
            }),
          },
        ],
        act: (s) => s.getRepoArtifact('acme/rate-limiter', 'config'),
        path: '/repos/acme%2Frate-limiter/artifacts?kind=config',
        method: 'GET',
      },
      listRepoArtifacts: {
        responses: [{ body: [] }],
        act: (s) => s.listRepoArtifacts('acme/rate-limiter'),
        path: '/repos/acme%2Frate-limiter/artifact-list',
        method: 'GET',
      },
      getRepoBuildDigests: {
        responses: [
          {
            body: buildDigestListSchema.parse([
              {
                slug: 'build-a',
                terminal: 'done',
                observations: [
                  { seq: 1, ts: '2026-07-15T12:00:00.000Z' },
                  { seq: 4, ts: '2026-07-15T12:03:00.000Z' },
                ],
              },
              { slug: 'build-b', observations: [] },
            ]),
          },
        ],
        act: (s) => s.getRepoBuildDigests('acme/rate-limiter'),
        path: '/repos/acme%2Frate-limiter/build-digests',
        method: 'GET',
      },
      getRepoStateEvents: {
        responses: [{ body: [wireRepoEvent()] }],
        act: (s) => s.getRepoStateEvents('acme/rate-limiter'),
        path: '/repos/acme%2Frate-limiter/state-events',
        method: 'GET',
      },
      claimRepoLease: {
        responses: [{ body: { ok: true } }],
        act: (s) => s.claimRepoLease('acme/rate-limiter', 'harvest-1', 1_000),
        path: '/repos/acme%2Frate-limiter/lease/claim',
        method: 'POST',
      },
      heartbeatRepo: {
        responses: [{ body: { ok: true } }],
        act: (s) => s.heartbeatRepo('acme/rate-limiter', 'harvest-1'),
        path: '/repos/acme%2Frate-limiter/lease/heartbeat',
        method: 'POST',
      },
      releaseRepoLease: {
        responses: [{ body: { ok: true } }],
        act: (s) => s.releaseRepoLease('acme/rate-limiter', 'harvest-1'),
        path: '/repos/acme%2Frate-limiter/lease/release',
        method: 'POST',
      },
      createSession: {
        responses: [{ body: wireSession() }],
        act: (s) => s.createSession({ repo: 'acme/rate-limiter', operator: 'op', title: 'T' }),
        path: '/repos/acme%2Frate-limiter/sessions',
        method: 'POST',
      },
      getSession: {
        responses: [{ body: wireSession() }],
        act: (s) => s.getSession('os_1'),
        path: '/sessions/os_1',
        method: 'GET',
      },
      listSessions: {
        responses: [{ body: [] }],
        act: (s) => s.listSessions('acme/rate-limiter'),
        path: '/repos/acme%2Frate-limiter/sessions',
        method: 'GET',
      },
      appendSessionEvent: {
        responses: [{ body: wireSessionEvent() }],
        act: (s) => s.appendSessionEvent('os_1', messagePostedWrite()),
        path: '/sessions/os_1/events',
        method: 'POST',
      },
      appendSessionWithArtifacts: {
        responses: [
          {
            body: sessionDepositsResponseSchema.parse({
              event: wireSessionEvent(),
              artifacts: [wireSessionArtifactMeta()],
            }),
          },
        ],
        act: (s) =>
          s.appendSessionWithArtifacts('os_1', [{ kind: 'plan', content: 'p' }], (deposited) =>
            turnStartedWrite('t1', `st_${deposited[0]!.revision}`),
          ),
        path: '/sessions/os_1/deposits',
        method: 'POST',
      },
      putSessionArtifact: {
        responses: [{ body: wireSessionArtifactMeta() }],
        act: (s) => s.putSessionArtifact('os_1', { kind: 'plan', content: 'p' }),
        path: '/sessions/os_1/artifacts',
        method: 'POST',
      },
      getSessionArtifact: {
        responses: [
          {
            body: {
              meta: wireSessionArtifactMeta(),
              contentBase64: 'SGk=',
            },
          },
        ],
        act: (s) => s.getSessionArtifact('os_1', 'plan'),
        path: '/sessions/os_1/artifacts?kind=plan',
        method: 'GET',
      },
      listSessionArtifacts: {
        responses: [{ body: [] }],
        act: (s) => s.listSessionArtifacts('os_1'),
        path: '/sessions/os_1/artifact-list',
        method: 'GET',
      },
      'createStream (build scope)': {
        responses: [{ body: wireStream() }],
        act: (s) => s.createStream({ kind: 'build', build: 'build-a' }, 'turn'),
        path: '/builds/build-a/streams',
        method: 'POST',
      },
      'createStream (repo scope)': {
        responses: [
          {
            body: wireStream({ id: 'st_2', scope: { kind: 'repo', repo: 'acme/rate-limiter' } }),
          },
        ],
        act: (s) => s.createStream({ kind: 'repo', repo: 'acme/rate-limiter' }, 'turn'),
        path: '/repos/acme%2Frate-limiter/streams',
        method: 'POST',
      },
      'createStream (session scope)': {
        responses: [
          { body: wireStream({ id: 'st_3', scope: { kind: 'session', session: 'os_1' } }) },
        ],
        act: (s) => s.createStream({ kind: 'session', session: 'os_1' }, 'turn'),
        path: '/sessions/os_1/streams',
        method: 'POST',
      },
      appendStreamParts: {
        responses: [{ body: wireChunk() }],
        act: (s) => s.appendStreamParts('st_1', [{ type: 'text-delta', delta: 'x' }]),
        path: '/streams/st_1/chunks',
        method: 'POST',
      },
      readStream: {
        responses: [{ body: wireRead() }],
        act: (s) => s.readStream('st_1'),
        path: '/streams/st_1/chunks?since=0',
        method: 'GET',
      },
      'readStream (since+wait)': {
        responses: [{ body: wireRead() }],
        act: (s) => s.readStream('st_1', { since: 2, waitSeconds: 5 }),
        path: '/streams/st_1/chunks?since=2&wait=5',
        method: 'GET',
      },
      closeStream: {
        responses: [{ body: wireStream({ status: 'closed', closedAt: T0, outcome: 'completed' }) }],
        act: (s) => s.closeStream('st_1', 'completed'),
        path: '/streams/st_1/close',
        method: 'POST',
      },
      getStream: {
        responses: [{ body: wireStream() }],
        act: (s) => s.getStream('st_1'),
        path: '/streams/st_1',
        method: 'GET',
      },
      'listStreams (build scope)': {
        responses: [{ body: [] }],
        act: (s) => s.listStreams({ kind: 'build', build: 'build-a' }),
        path: '/builds/build-a/streams',
        method: 'GET',
      },
      'listStreams (session scope)': {
        responses: [{ body: [] }],
        act: (s) => s.listStreams({ kind: 'session', session: 'os_1' }),
        path: '/sessions/os_1/streams',
        method: 'GET',
      },
    }

    for (const [name, c] of Object.entries(cases)) {
      try {
        const { store, calls } = makeStore(c.responses)
        await c.act(store)
        expect(calls).toHaveLength(1)
        expect(calls[0]?.url).toBe(`http://store.test${c.path}`)
        expect(calls[0]?.method).toBe(c.method)
      } catch (error) {
        throw new Error(`route case "${name}" failed: ${(error as Error).message}`)
      }
    }
  })

  test('append ships the write as {actor, type, payload}', async () => {
    const { store, calls } = makeStore([{ body: wireEvent() }])
    const write = sampleEventWrite('shipped')
    await store.append('build-a', write)
    expect(calls[0]?.body).toEqual({
      actor: write.actor,
      type: write.type,
      payload: write.payload,
      compatibility: { writerVersion: AUTOBUILD_VERSION, classification: 'advisory' },
    })
  })

  test('appendIfCurrent ships the expected seq alongside the write', async () => {
    const { store, calls } = makeStore([
      { body: conditionalEventResponseSchema.parse(wireEvent({ seq: 2 })) },
    ])
    const write = sampleEventWrite('conditional')
    const envelope = await store.appendIfCurrent('build-a', 1, write)
    expect(envelope?.seq).toBe(2)
    expect(calls[0]?.body).toEqual({
      expectedSeq: 1,
      event: {
        actor: write.actor,
        type: write.type,
        payload: write.payload,
        compatibility: { writerVersion: AUTOBUILD_VERSION, classification: 'advisory' },
      },
    })
  })

  test('a null conditional response means the expected seq moved on', async () => {
    const { store } = makeStore([{ body: conditionalEventResponseSchema.parse(null) }])
    expect(await store.appendIfCurrent('build-a', 0, sampleEventWrite('stale'))).toBeNull()
  })

  test('event reads pass since and an explicit wait through the query', async () => {
    const { store, calls } = makeStore([{ body: [] }, { body: [] }, { body: [] }])
    await store.getEvents('build-a', 7, { waitSeconds: 2 })
    await store.getRepoEvents('acme/rate-limiter', 3)
    await store.getSessionEvents('os_1', 0)
    expect(calls[0]?.url).toBe('http://store.test/builds/build-a/events?since=7&wait=2')
    expect(calls[1]?.url).toBe('http://store.test/repos/acme%2Frate-limiter/events?since=3')
    expect(calls[2]?.url).toBe('http://store.test/sessions/os_1/events?since=0')
  })

  test('a bounded repository tail sends through and clips rows an older server returns past it', async () => {
    const rows = [1, 2, 3, 4].map((seq) => wireRepoEvent({ seq }))
    const { store, calls } = makeStore([{ body: rows }, { body: rows.slice(0, 2) }])
    // A server that ignores `through` (older than it) can never widen the page.
    expect(
      (await store.getRepositoryTail('acme/rate-limiter', 0, { through: 2 })).map((e) => e.seq),
    ).toEqual([1, 2])
    expect(calls[0]?.url).toBe(
      'http://store.test/repos/acme%2Frate-limiter/events?since=0&through=2',
    )
    await store.getRepositoryTail('acme/rate-limiter', 0, { through: 2, waitSeconds: 5 })
    expect(calls[1]?.url).toBe(
      'http://store.test/repos/acme%2Frate-limiter/events?since=0&through=2&wait=5',
    )
  })

  test('artifact bodies carry base64 content and optional metadata', async () => {
    const { store, calls } = makeStore([{ body: wireArtifactMeta() }, { body: wireArtifactMeta() }])
    await store.putArtifact('build-a', { kind: 'plan', content: 'plan', metadata: { round: 1 } })
    await store.putArtifact('build-a', { kind: 'plan', content: toBytes('raw') })
    expect(calls[0]?.body).toEqual({
      kind: 'plan',
      contentBase64: encodeBase64(toBytes('plan')),
      metadata: { round: 1 },
    })
    expect(calls[1]?.body).toEqual({ kind: 'plan', contentBase64: encodeBase64(toBytes('raw')) })
  })
})

// ── Response parsing ─────────────────────────────────────────────────────────

describe('response parsing', () => {
  test('listBuilds parses the wire list', async () => {
    const { store } = makeStore([{ body: buildRecordListSchema.parse([wireBuild()]) }])
    expect(await store.listBuilds()).toEqual([wireBuild()])
  })

  test('getBuild maps 404 to null', async () => {
    const { store } = makeStore([
      { status: 404, body: wireError('unknown build "build-a"', 'not-found') },
    ])
    expect(await store.getBuild('build-a')).toBeNull()
  })

  test('getRepo and getSession map 404 to null, getSession also a JSON null body', async () => {
    const repo = makeStore([{ status: 404 }])
    expect(await repo.store.getRepo('acme/rate-limiter')).toBeNull()
    const session = makeStore([{ status: 404 }])
    expect(await session.store.getSession('os_1')).toBeNull()
    const absent = makeStore([{ body: null }])
    expect(await absent.store.getSession('os_1')).toBeNull()
  })

  test('artifact get decodes base64 content back to bytes and maps null to null', async () => {
    const present = makeStore([
      {
        body: artifactGetResponseSchema.parse({ meta: wireArtifactMeta(), contentBase64: 'SGk=' }),
      },
    ])
    const artifact = await present.store.getArtifact('build-a', 'plan')
    expect(textContent(artifact!)).toBe('Hi')
    expect(artifact?.meta).toEqual(wireArtifactMeta())

    const absent = makeStore([{ body: artifactGetResponseSchema.parse(null) }])
    expect(await absent.store.getArtifact('build-a', 'plan')).toBeNull()
  })

  test('a malformed base64 artifact body is rejected, not silently decoded', async () => {
    const { store } = makeStore([
      {
        body: artifactGetResponseSchema.parse({ meta: wireArtifactMeta(), contentBase64: 'no!!' }),
      },
    ])
    expect(await rejectionOf(store.getArtifact('build-a', 'plan')).then((e) => e.message)).toBe(
      'artifact content is not valid base64',
    )
  })

  test('lease claim and heartbeat read their boolean from the ok response', async () => {
    const won = makeStore([{ body: { ok: true } }, { body: { ok: true } }])
    expect(await won.store.claimLease('build-a', 'runner-1', 30_000)).toBe(true)
    expect(await won.store.heartbeat('build-a', 'runner-1')).toBe(true)
    const lost = makeStore([{ body: { ok: false } }])
    expect(await lost.store.claimLease('build-a', 'runner-2', 30_000)).toBe(false)
  })

  test('listSessions parses the wire list', async () => {
    const { store } = makeStore([{ body: sessionRecordListSchema.parse([wireSession()]) }])
    expect(await store.listSessions('acme/rate-limiter')).toEqual([wireSession()])
  })

  test('stream operations parse records, chunks, and reads', async () => {
    const closed = wireStream({ status: 'closed', closedAt: T0, outcome: 'completed' })
    const { store, calls } = makeStore([
      { body: wireStream() },
      { body: wireChunk() },
      { body: wireRead() },
      { body: closed },
      { body: closed },
      { body: streamRecordListSchema.parse([wireStream()]) },
    ])
    expect(await store.createStream({ kind: 'build', build: 'build-a' }, 'turn')).toEqual(
      wireStream(),
    )
    expect(await store.appendStreamParts('st_1', [{ type: 'text-delta', delta: 'x' }])).toEqual(
      wireChunk(),
    )
    expect(await store.readStream('st_1')).toEqual(wireRead())
    expect(await store.closeStream('st_1', 'completed')).toEqual(closed)
    expect(await store.getStream('st_1')).toEqual(closed)
    expect(await store.listStreams({ kind: 'build', build: 'build-a' })).toEqual([wireStream()])
    expect(calls[2]?.method).toBe('GET')
  })

  test('getStream maps 404 to null', async () => {
    const { store } = makeStore([
      { status: 404, body: wireError('unknown stream "st_404"', 'not-found') },
    ])
    expect(await store.getStream('st_404')).toBeNull()
  })
})

// ── Atomic deposits, client half (D6, §8.7) ──────────────────────────────────

describe('atomic deposits client half (D6, §8.7)', () => {
  test('conditional deposits use a distinct fail-closed endpoint and preserve conflict responses', async () => {
    const { store, calls } = makeStore([{ body: null }])
    expect(
      await store.appendWithArtifactsIfCurrent('build-a', 7, [], () => sampleEventWrite()),
    ).toBeNull()
    expect(calls[0]?.url).toBe('http://store.test/builds/build-a/deposits/conditional')
    expect(calls[0]?.body).toMatchObject({ expectedSeq: 7 })
    const older = makeStore([
      { status: 404, body: { error: { code: 'not-found', message: 'unsupported route' } } },
    ])
    await expect(
      older.store.appendWithArtifactsIfCurrent('build-a', 7, [], () => sampleEventWrite()),
    ).rejects.toThrow()
    expect(older.calls).toHaveLength(1)
  })
  test('makeEvent sees sentinel metas with negative placeholder revisions', async () => {
    const realMetas = [
      wireArtifactMeta({ kind: 'plan', revision: 4, blobRef: 'sha256-real-plan' }),
      wireArtifactMeta({ kind: 'notes', revision: 0, blobRef: 'sha256-real-notes' }),
    ]
    const response = depositsResponseSchema.parse({
      event: wireEvent({
        seq: 3,
        type: 'plan.completed',
        payload: { round: 1, artifact: { kind: 'plan', rev: 4 } },
      }),
      artifacts: realMetas,
    })
    const { store, calls } = makeStore([{ body: response }])
    const sentinelsSeen: Array<{ kind: string; revision: number }>[] = []

    const write = await store.appendWithArtifacts(
      'build-a',
      [
        { kind: 'plan', content: 'plan text', metadata: { round: 1 } },
        { kind: 'notes', content: 'notes text' },
      ],
      (deposited) => {
        sentinelsSeen.push(
          structuredClone(deposited.map((meta) => ({ kind: meta.kind, revision: meta.revision }))),
        )
        return {
          actor: AGENT,
          type: 'plan.completed',
          payload: {
            round: 1,
            artifact: { kind: deposited[0]!.kind, rev: deposited[0]!.revision },
          },
        }
      },
    )

    expect(sentinelsSeen).toEqual([
      [
        { kind: 'plan', revision: placeholderRev(0) },
        { kind: 'notes', revision: placeholderRev(1) },
      ],
    ])
    expect(calls[0]?.url).toBe('http://store.test/builds/build-a/deposits')
    expect(calls[0]?.body).toEqual({
      artifacts: [
        { kind: 'plan', contentBase64: encodeBase64(toBytes('plan text')), metadata: { round: 1 } },
        { kind: 'notes', contentBase64: encodeBase64(toBytes('notes text')) },
      ],
      event: {
        actor: AGENT,
        type: 'plan.completed',
        compatibility: { writerVersion: AUTOBUILD_VERSION, classification: 'decisive' },
        payload: {
          round: 1,
          artifact: { kind: 'plan', rev: placeholderRev(0) },
        },
      },
    })
    // The response's real metas and event pass through unchanged.
    expect(write.event).toEqual(response.event as typeof write.event)
    expect(write.artifacts).toEqual(realMetas)
  })

  test('repo and session deposits scope their sentinels and pass the response through', async () => {
    const repoMeta = wireRepoArtifactMeta({ revision: 3 })
    const repoResponse = repoDepositsResponseSchema.parse({
      event: wireRepoEvent({ seq: 2 }),
      artifacts: [repoMeta],
    })
    const repo = makeStore([{ body: repoResponse }])
    const repoRevisions: number[] = []
    const repoWrite = await repo.store.appendRepoWithArtifacts(
      'acme/rate-limiter',
      [{ kind: 'config', content: 'c' }],
      (deposited) => {
        repoRevisions.push(deposited[0]!.revision)
        return harvestStartedWrite('h_1', deposited[0]!.revision)
      },
    )
    expect(repoRevisions).toEqual([placeholderRev(0)])
    expect(repo.calls[0]?.url).toBe('http://store.test/repos/acme%2Frate-limiter/deposits')
    const repoBody = repo.calls[0]?.body as { event: { payload: unknown } } | undefined
    expect(repoBody?.event.payload).toEqual(harvestStartedWrite('h_1', -1).payload)
    expect(repoWrite.event).toEqual(repoResponse.event as typeof repoWrite.event)
    expect(repoWrite.artifacts).toEqual([repoMeta])

    const sessionMeta = wireSessionArtifactMeta()
    const sessionResponse = sessionDepositsResponseSchema.parse({
      event: wireSessionEvent(),
      artifacts: [sessionMeta],
    })
    const session = makeStore([{ body: sessionResponse }])
    const sessionRevisions: number[] = []
    const sessionWrite = await session.store.appendSessionWithArtifacts(
      'os_1',
      [{ kind: 'plan', content: 'p' }],
      (deposited) => {
        sessionRevisions.push(deposited[0]!.revision)
        return turnStartedWrite('t1', `st_${deposited[0]!.revision}`)
      },
    )
    expect(sessionRevisions).toEqual([placeholderRev(0)])
    expect(session.calls[0]?.url).toBe('http://store.test/sessions/os_1/deposits')
    expect(sessionWrite.event).toEqual(sessionResponse.event as typeof sessionWrite.event)
    expect(sessionWrite.artifacts).toEqual([sessionMeta])
  })
})

// ── Error rehydration (D6/D8 client halves) ──────────────────────────────────

describe('error rehydration (D6/D8 client halves)', () => {
  test('401 and 403 rehydrate as AuthError with the server message (D8)', async () => {
    for (const status of [401, 403]) {
      const { store } = makeStore([
        { status, body: wireError('token scoped to build "other"', 'auth') },
      ])
      const err = await rejectionOf(store.append('build-a', sampleEventWrite()))
      expect(err).toBeInstanceOf(AuthError)
      expect(err.message).toBe('token scoped to build "other"')
    }
  })

  test('422 rehydrates as EventValidationError with the server message (D6)', async () => {
    const { store } = makeStore([
      {
        status: 422,
        body: wireError(
          'event "plan.completed" payload invalid: round must be a number',
          'validation',
        ),
      },
    ])
    const err = await rejectionOf(store.append('build-a', sampleEventWrite()))
    expect(err).toBeInstanceOf(EventValidationError)
    expect(err.message).toBe('event "plan.completed" payload invalid: round must be a number')
  })

  test('an old server rejecting an unknown reducer value reads as a permanent error', async () => {
    const { store } = makeStore([
      {
        status: 400,
        body: wireError('Error: unknown reducer "hostedHarvestAuthority"', 'validation'),
      },
    ])
    const err = await rejectionOf(
      store.getReducerValue({ kind: 'repo', repo: 'repo' }, { reducer: 'hostedHarvestAuthority' }),
    )
    expect(err).toBeInstanceOf(EventValidationError)
    expect(classifyAuthorityReadError(err)).toBe('permanent')
  })

  test('404 on a generic route rehydrates as a plain Error with the server message', async () => {
    const { store } = makeStore([
      { status: 404, body: wireError('unknown build "build-a"', 'not-found') },
    ])
    const err = await rejectionOf(store.append('build-a', sampleEventWrite()))
    expect(err).toBeInstanceOf(Error)
    expect(err).not.toBeInstanceOf(AuthError)
    expect(err).not.toBeInstanceOf(EventValidationError)
    expect(err.message).toBe('unknown build "build-a"')
  })

  test('typed stream rejections rehydrate by the server message shape', async () => {
    const batch = makeStore([
      {
        status: 413,
        body: wireError(
          'stream batch of 2000000 bytes exceeds the 1048576-byte ceiling',
          'validation',
        ),
      },
    ])
    const batchErr = await rejectionOf(
      batch.store.appendStreamParts('st_1', [{ type: 'text-delta', delta: 'x' }]),
    )
    expect(batchErr).toBeInstanceOf(StreamBatchTooLargeError)

    const closed = makeStore([
      { status: 409, body: wireError('stream "st_1" is closed', 'conflict') },
    ])
    const closedErr = await rejectionOf(
      closed.store.appendStreamParts('st_1', [{ type: 'text-delta', delta: 'x' }]),
    )
    expect(closedErr).toBeInstanceOf(StreamClosedError)

    // A 409 that is not a closed-stream append stays the generic conflict.
    const dupe = makeStore([
      { status: 409, body: wireError('build "build-a" already exists', 'conflict') },
    ])
    const dupeErr = await rejectionOf(dupe.store.append('build-a', sampleEventWrite()))
    expect(dupeErr).not.toBeInstanceOf(StreamClosedError)
    expect(dupeErr.message).toBe('build "build-a" already exists')
  })

  test('a non-protocol error body falls back to the status line', async () => {
    const { store } = makeStore([{ status: 500, body: { boom: true } }])
    expect((await rejectionOf(store.getBuild('build-a'))).message).toBe(
      'store server responded 500',
    )
  })

  test('a non-JSON gateway response also falls back to the status line', async () => {
    const { store } = makeStore([{ status: 502, jsonThrows: true }])
    expect((await rejectionOf(store.listBuilds())).message).toBe('store server responded 502')
  })
})

// ── Held reads and abort (AUT-380, client mirror) ────────────────────────────

describe('held reads and abort (AUT-380 client mirror)', () => {
  function abortingFetch(): typeof fetch {
    return (async () => {
      throw new DOMException('This operation was aborted', 'AbortError')
    }) as unknown as typeof fetch
  }

  function abortedSignal(): AbortSignal {
    const controller = new AbortController()
    controller.abort()
    return controller.signal
  }

  test('an aborted held read resolves empty on every held family', async () => {
    const cases = {
      getEvents: async (store: RemoteBuildStore, signal: AbortSignal) =>
        store.getEvents('build-a', 0, { signal }),
      getRepoEvents: async (store: RemoteBuildStore, signal: AbortSignal) =>
        store.getRepoEvents('acme/rate-limiter', 0, { signal }),
      getSessionEvents: async (store: RemoteBuildStore, signal: AbortSignal) =>
        store.getSessionEvents('os_1', 0, { signal }),
      readStream: async (store: RemoteBuildStore, signal: AbortSignal) =>
        store.readStream('st_1', { signal }),
    }
    for (const [name, act] of Object.entries(cases)) {
      const store = new RemoteBuildStore({ url: 'http://store.test', fetchFn: abortingFetch() })
      try {
        expect(await act(store, abortedSignal())).toEqual(
          name === 'readStream' ? { chunks: [], status: 'open' } : [],
        )
      } catch (error) {
        throw new Error(`held read "${name}" did not resolve empty: ${(error as Error).message}`)
      }
    }
  })

  test('a failure that is not the caller abort still rejects', async () => {
    const fetchFn = (async () => {
      throw new Error('ECONNREFUSED')
    }) as unknown as typeof fetch
    const store = new RemoteBuildStore({ url: 'http://store.test', fetchFn, retry: false })
    const signal = new AbortController().signal
    await expect(store.getEvents('build-a', 0, { signal })).rejects.toThrow('ECONNREFUSED')
    await expect(store.readStream('st_1', { signal })).rejects.toThrow('ECONNREFUSED')
  })

  test("the caller's signal is forwarded to fetch and not yet aborted", async () => {
    const { fetchFn, calls } = fakeFetch([{ body: [] }])
    const store = new RemoteBuildStore({ url: 'http://store.test', fetchFn })
    const controller = new AbortController()
    await store.getEvents('build-a', 0, { signal: controller.signal })
    expect(calls[0]?.signal).toBe(controller.signal)
    expect(calls[0]?.signal?.aborted).toBe(false)
  })
})

// ── Subscribe waits (AUT-334) ────────────────────────────────────────────────

describe('subscribe waits (AUT-334)', () => {
  test('a default subscribe long-polls with the bounded-wait window', async () => {
    const { fetchFn, calls } = fakeFetch([{ body: [] }])
    const store = new RemoteBuildStore({ url: 'http://store.test', fetchFn })
    // The first held read is issued synchronously by the poll loop.
    const stop = store.subscribe('build-a', {}, () => {})
    try {
      expect(calls[0]?.url).toBe(
        `http://store.test/builds/build-a/events?since=0&wait=${REMOTE_EVENT_WAIT_SECONDS}`,
      )
      expect(calls).toHaveLength(1)
    } finally {
      stop()
    }
  })

  test('waitSeconds: 0 forces the immediate interval loop without a wait parameter', async () => {
    const { fetchFn, calls } = fakeFetch([{ body: [] }, { body: [] }])
    const store = new RemoteBuildStore({ url: 'http://store.test', fetchFn })
    const stop = store.subscribe('build-a', { waitSeconds: 0 }, () => {})
    try {
      expect(calls[0]?.url).toBe('http://store.test/builds/build-a/events?since=0')
    } finally {
      stop()
    }
  })
})

// ── Scoped tokens (D8 — core owns minting and verification) ──────────────────

describe('scoped tokens (D8)', () => {
  const now = new Date(T0)
  const later = Date.parse(T0) + 60_000

  test('mint → verify round-trips every scope family', () => {
    const scopes: TokenScope[] = [
      { build: 'build-a', session: 's_9f2', exp: later },
      { resource: { kind: 'build', id: 'build-a' }, session: 's_9f2', exp: later },
      { resource: { kind: 'repo', id: 'acme/rate-limiter' }, session: '*', exp: later },
      {
        resource: { kind: 'session', id: 'os_1' },
        session: 'os_1',
        exp: later,
        via: { kind: 'session', id: 'os_1' },
      },
      { operator: { user: 'op' }, exp: later },
      { operator: { user: 'op' }, exp: later, via: { kind: 'mcp', client: 'ab' } },
      { operator: true, session: '*', exp: later },
    ]
    for (const scope of scopes) {
      expect(verifyToken('secret', mintToken('secret', scope), now)).toEqual(scope)
    }
  })

  test('a token minted with another secret → null', () => {
    const token = mintToken('other-secret', { build: 'build-a', session: 's_9f2', exp: later })
    expect(verifyToken('secret', token, now)).toBeNull()
  })

  test('expired (exp <= now) → null', () => {
    const atNow = mintToken('secret', { build: 'build-a', session: 's_9f2', exp: now.getTime() })
    expect(verifyToken('secret', atNow, now)).toBeNull()
    const past = mintToken('secret', { build: 'build-a', session: 's_9f2', exp: now.getTime() - 1 })
    expect(verifyToken('secret', past, now)).toBeNull()
  })

  test('a tampered payload fails the signature check', () => {
    const token = mintToken('secret', { build: 'build-a', session: 's_9f2', exp: later })
    const signature = token.split('.')[1]!
    const forged = Buffer.from(
      JSON.stringify({ build: 'build-b', session: 's_9f2', exp: later }),
      'utf8',
    ).toString('base64url')
    expect(verifyToken('secret', `${forged}.${signature}`, now)).toBeNull()
  })

  test('a well-signed scope missing the session dimension → null (D8: build AND session)', () => {
    const payload = Buffer.from(JSON.stringify({ build: 'build-a', exp: later }), 'utf8').toString(
      'base64url',
    )
    const signature = createHmac('sha256', 'secret').update(payload).digest('base64url')
    expect(verifyToken('secret', `${payload}.${signature}`, now)).toBeNull()
  })

  test('malformed tokens → null', () => {
    for (const bad of ['', 'nodot', 'a.b.c', '..', '!!.@@']) {
      expect(verifyToken('secret', bad, now)).toBeNull()
    }
    // A well-signed token over a non-scope payload → null too.
    const payload = Buffer.from('"just a string"', 'utf8').toString('base64url')
    const signature = createHmac('sha256', 'secret').update(payload).digest('base64url')
    expect(verifyToken('secret', `${payload}.${signature}`, now)).toBeNull()
  })
})

test('repository invalidation and discovery are single encoded requests with decimal precision', async () => {
  const { store, calls } = makeStore([{ body: { position: '9007199254740993' } }, { body: [] }])
  expect(await store.getRepoChangePosition('org/repo ?')).toBe('9007199254740993')
  expect(calls).toHaveLength(1)
  expect(calls[0]!.url).toContain('/repos/org%2Frepo%20%3F/change-position')
  expect(await store.listBuildsForRepo('org/repo ?')).toEqual([])
  expect(calls).toHaveLength(2)
  expect(calls[1]!.url).toContain('/repos/org%2Frepo%20%3F/builds')
  for (const position of [-1, 1, '-1', '01', '1.0', '', '1e3']) {
    const invalid = makeStore([{ body: { position } }]).store
    await expect(invalid.getRepoChangePosition('repo')).rejects.toThrow()
  }
})

test('operator presence wire shapes, strict validation and bounded writes', async () => {
  const identity = {
    id: 'registration',
    host: 'workstation',
    pid: 42,
    startedAt: '2026-10-24T12:00:00.000Z',
  }
  const record = { ...identity, repo: 'acme/repo', heartbeatAt: '2026-10-24T12:01:00.000Z' }
  const { store, calls } = makeStore([{ body: record }, { body: [record] }])
  expect(await store.upsertOperatorPresence('acme/repo', identity)).toEqual(record)
  expect(await store.listOperatorPresence('acme/repo')).toEqual([record])
  expect(calls.map((call) => [call.method, call.url])).toEqual([
    ['POST', 'http://store.test/repos/acme%2Frepo/operator-presence'],
    ['GET', 'http://store.test/repos/acme%2Frepo/operator-presence'],
  ])
  expect(calls[0]!.body).toEqual(identity)
  expect(calls[0]!.signal).toBeInstanceOf(AbortSignal)
  await expect(store.upsertOperatorPresence('acme/repo', { ...identity, pid: 0 })).rejects.toThrow()
  expect(calls).toHaveLength(2)
})

test('operator withdrawal encodes identities, validates success and only ignores missing routes', async () => {
  const { store, calls } = makeStore([{ body: { ok: true } }])
  await store.removeOperatorPresence('org/repo ?', 'id/ ?')
  expect(calls[0]!.method).toBe('DELETE')
  expect(calls[0]!.url).toBe(
    'http://store.test/repos/org%2Frepo%20%3F/operator-presence/id%2F%20%3F',
  )
  for (const status of [404, 405]) {
    const h = makeStore([{ status, body: { kind: 'not-found', error: 'old service' } }])
    await h.store.removeOperatorPresence('repo', 'id')
    expect(h.calls).toHaveLength(1)
  }
  for (const status of [401, 403, 409, 500]) {
    const h = makeStore([{ status, body: { kind: 'auth', error: 'denied' } }])
    await expect(h.store.removeOperatorPresence('repo', 'id')).rejects.toThrow()
    expect(h.calls).toHaveLength(1)
  }
  for (const body of [{}, { ok: false }, { ok: true, extra: true }])
    await expect(makeStore([{ body }]).store.removeOperatorPresence('repo', 'id')).rejects.toThrow()
})

test('operator withdrawal and heartbeat propagate cancellation to HTTP', async () => {
  const store = new RemoteBuildStore({
    url: 'http://store.test',
    fetchFn: (async (_url: RequestInfo | URL, init?: RequestInit) => {
      const signal = init?.signal
      expect(signal).toBeInstanceOf(AbortSignal)
      return new Promise<Response>((_resolve, reject) => {
        if (signal!.aborted) reject(signal!.reason)
        else signal!.addEventListener('abort', () => reject(signal!.reason), { once: true })
      })
    }) as typeof fetch,
  })
  for (const operation of ['remove', 'upsert']) {
    const controller = new AbortController()
    const pending =
      operation === 'remove'
        ? store.removeOperatorPresence('repo', 'one', controller.signal)
        : store.upsertOperatorPresence(
            'repo',
            { id: 'one', host: 'host', pid: 1, startedAt: new Date().toISOString() },
            controller.signal,
          )
    controller.abort(new Error('deadline'))
    await expect(pending).rejects.toThrow('deadline')
  }
})

for (const identity of [READ_CATALOG_IDENTITY, 'foreign', null, 'malformed']) {
  test(`canonical digest batch never discovers builds with catalog ${identity}`, async () => {
    const calls: string[] = []
    const client = new RemoteBuildStore({
      url: 'https://test',
      fetchFn: (async (url, init) => {
        calls.push(`${init?.method} ${url}`)
        return new Response(
          JSON.stringify([{ slug: 'server-only', terminal: 'done', observations: [] }]),
          {
            headers: identity === null ? {} : { [CATALOG_IDENTITY_HEADER]: identity },
          },
        )
      }) as typeof fetch,
    })
    expect(await client.getRepoBuildDigests('repo')).toEqual(
      new Map([['server-only', { slug: 'server-only', terminal: 'done', observations: [] }]]),
    )
    expect(calls).toEqual(['GET https://test/repos/repo/build-digests'])
  })
}

for (const change of ['newer', 'older', 'value', 'envelope'] as const) {
  test(`unrepresentable ${change} answer fails without event or snapshot reads`, async () => {
    const { resolveReducerValue } = await import('../reducer-values')
    const { ReducerValueIncompatibilityError } = await import('./compatibility')
    const scope = { kind: 'repo', repo: 'repo' } as const
    const request = { reducer: 'dispatchUpgrade' }
    const version = resolveReducerValue(scope, request).reducer.version
    const calls: string[] = []
    const body = {
      version: version + (change === 'newer' ? 1 : change === 'older' ? -1 : 0),
      cursor: 10,
      value: null,
    }
    const client = new RemoteBuildStore({
      url: 'https://test',
      fetchFn: (async (url) => {
        calls.push(String(url))
        return Response.json(change === 'envelope' ? { version } : body)
      }) as typeof fetch,
    })
    try {
      await client.getReducerValue(scope, request)
      throw new Error('expected incompatibility')
    } catch (error) {
      expect(error).toBeInstanceOf(ReducerValueIncompatibilityError)
      const incompatible = error as InstanceType<typeof ReducerValueIncompatibilityError>
      expect(incompatible.reducer).toBe('dispatchUpgrade')
      expect(incompatible.clientVersion).toBe(version)
      expect(incompatible.serverVersion).toBe(body.version)
      expect(incompatible.message).toContain(`client version ${version}`)
      expect(incompatible.message).toContain(`server version ${body.version}`)
    }
    expect(calls).toEqual(['https://test/repos/repo/reducer-values'])
  })
}

test('an older service digest without node targets fails typed at use, with no per-build reads', async () => {
  const { BuildDigestCapabilityError, digestNodeTargets } = await import('../digest')
  const calls: string[] = []
  const client = new RemoteBuildStore({
    url: 'https://test',
    fetchFn: (async (url, init) => {
      calls.push(`${init?.method} ${url}`)
      return Response.json([{ slug: 'old', observations: [] }])
    }) as typeof fetch,
  })
  const digest = (await client.getRepoBuildDigests('repo')).get('old')!
  expect(() => digestNodeTargets(digest)).toThrow(BuildDigestCapabilityError)
  expect(calls).toEqual(['GET https://test/repos/repo/build-digests'])
})

test('invalid digest batch fails schema validation without discovery fallback', async () => {
  let calls = 0
  const client = new RemoteBuildStore({
    url: 'https://test',
    fetchFn: (async () => {
      calls++
      return Response.json([{ slug: 123 }])
    }) as unknown as typeof fetch,
  })
  await expect(client.getRepoBuildDigests('repo')).rejects.toThrow()
  expect(calls).toBe(1)
})

describe('open-build listing compatibility', () => {
  const answer = (status: number, body: unknown) => {
    const paths: string[] = []
    const store = new RemoteBuildStore({
      url: 'http://store.test/store',
      retry: false,
      fetchFn: (async (input: RequestInfo | URL) => {
        const url = new URL(String(input))
        paths.push(url.pathname)
        return Response.json(
          body === 'route-miss'
            ? { kind: 'not-found', error: `no route: GET ${url.pathname}` }
            : body,
          { status },
        )
      }) as unknown as typeof fetch,
    })
    return { store, paths }
  }
  for (const [status, body] of [
    [404, 'route-miss'],
    [404, { kind: 'not-found', error: 'no route: GET /repos/:repo/open-builds' }],
    // The older server's repository-existence gate for a journal-less repo.
    [404, { kind: 'not-found', error: 'unknown repo "acme/repo"' }],
    [405, { kind: 'not-found', error: 'method not allowed' }],
    [501, { kind: 'unsupported-operation', error: 'unsupported' }],
  ] as const) {
    test(`an older server's ${status} is a typed capability failure with no fallback`, async () => {
      const { store, paths } = answer(status, body)
      await expect(store.listOpenBuilds('acme/repo')).rejects.toBeInstanceOf(
        OpenBuildsCapabilityError,
      )
      expect(paths).toEqual(['/store/repos/acme%2Frepo/open-builds'])
    })
  }
  for (const [status, body] of [
    [404, { kind: 'not-found', error: 'no route: GET /repos/:repo/build-digests' }],
    [404, { kind: 'not-found', error: 'unknown repo "other/repo"' }],
    [500, { kind: 'internal', error: 'outage' }],
  ] as const) {
    test(`a ${status} that is not a missing route stays an ordinary error`, async () => {
      const { store, paths } = answer(status, body)
      const error = await store.listOpenBuilds('acme/repo').catch((caught: unknown) => caught)
      expect(error).toBeInstanceOf(Error)
      expect(error).not.toBeInstanceOf(OpenBuildsCapabilityError)
      expect(paths).toHaveLength(1)
    })
  }
})

describe('latest artifact metadata compatibility', () => {
  for (const [status, kind, error] of [
    [501, 'unsupported-operation', 'latest artifact metadata is unsupported'],
    [404, 'not-found', 'no route: GET /builds/:slug/artifact-meta'],
    [404, 'not-found', 'no route: GET /builds/build/artifact-meta'],
  ] as const) {
    test(`remembers explicit unsupported response ${status}: ${error}`, async () => {
      let calls = 0
      const store = new RemoteBuildStore({
        url: 'http://store.test',
        fetchFn: (async () => {
          calls++
          return Response.json({ kind, error }, { status })
        }) as unknown as typeof fetch,
      })
      for (let i = 0; i < 3; i++) {
        await expect(store.getLatestArtifactMeta('build', 'pin')).rejects.toBeInstanceOf(
          ArtifactMetaUnsupportedError,
        )
      }
      expect(calls).toBe(1)
    })
  }
  test('recognizes hosted route misses with a base pathname and encoded slug', async () => {
    let calls = 0
    const store = new RemoteBuildStore({
      url: 'http://store.test/store',
      fetchFn: (async (input: RequestInfo | URL) => {
        calls++
        const url = new URL(String(input))
        expect(url.pathname).toBe('/store/builds/build%20name/artifact-meta')
        return Response.json(
          { kind: 'not-found', error: `no route: GET ${url.pathname}` },
          { status: 404 },
        )
      }) as unknown as typeof fetch,
    })
    for (let i = 0; i < 3; i++) {
      await expect(store.getLatestArtifactMeta('build name', 'pin')).rejects.toBeInstanceOf(
        ArtifactMetaUnsupportedError,
      )
    }
    expect(calls).toBe(1)
  })
  for (const [status, body] of [
    [401, { kind: 'auth', error: 'denied' }],
    [403, { kind: 'auth', error: 'denied' }],
    [404, { kind: 'not-found', error: 'unknown build "build"' }],
    [404, { kind: 'not-found', error: 'no route: GET /builds/build/artifacts' }],
    [404, { kind: 'not-found', error: 'no route: GET /builds/other/artifact-meta' }],
    [500, { kind: 'internal', error: 'outage' }],
    [200, { unexpected: true }],
    [502, 'gateway'],
  ] as const) {
    test(`does not downgrade or retain failure ${status}: ${JSON.stringify(body)}`, async () => {
      let calls = 0
      const store = new RemoteBuildStore({
        url: 'http://store.test',
        retry: false,
        fetchFn: (async () => {
          calls++
          return Response.json(calls === 1 ? body : null, { status: calls === 1 ? status : 200 })
        }) as unknown as typeof fetch,
      })
      await expect(store.getLatestArtifactMeta('build', 'pin')).rejects.toThrow()
      expect(await store.getLatestArtifactMeta('build', 'pin')).toBeNull()
      expect(calls).toBe(2)
    })
  }
})

describe('oversized store writes', () => {
  for (const body of [
    undefined,
    '<html>too large</html>',
    {},
    { error: 'artifact exceeds 512 bytes', kind: 'validation' },
  ]) {
    test(`413 response ${JSON.stringify(body)} preserves request diagnostics`, async () => {
      const { store, calls } = makeStore([
        { status: 413, body, jsonThrows: typeof body === 'string' },
      ])
      const error = await rejectionOf(
        store.putArtifact('build-a', { kind: 'plan', content: 'é🙂' }),
      )
      expect(error).toBeInstanceOf(StoreWriteTooLargeError)
      expect(error).toMatchObject({
        method: 'POST',
        route: '/builds/build-a/artifacts',
        requestBytes: Buffer.byteLength(JSON.stringify(calls[0]!.body)),
      })
      expect(error.message).toContain('oversized store write')
      if (body && typeof body === 'object' && 'error' in body)
        expect(error.message).toContain(body.error!)
    })
  }
  test('PUT snapshot measures sent UTF-8 JSON', async () => {
    const { store, calls } = makeStore([{ status: 413 }])
    const error = await rejectionOf(
      store.putReducerSnapshot({ kind: 'build', slug: 'build-a' }, 'test', {
        version: 1,
        cursor: 0,
        state: 'é🙂',
      }),
    )
    expect(error).toBeInstanceOf(StoreWriteTooLargeError)
    expect(error).toMatchObject({
      method: 'PUT',
      requestBytes: Buffer.byteLength(JSON.stringify(calls[0]!.body)),
    })
  })
})

test('pre-serialized ticket asset requests retain general and specialized 413 errors', async () => {
  for (const message of ['platform body limit', 'ticket asset exceeds 100-byte ceiling']) {
    const { store, calls } = makeStore([
      { body: { maxBytes: 26214400, maxEntries: 1000 } },
      { status: 413, body: wireError(message, 'validation') },
    ])
    const error = await rejectionOf(
      store.putTicketAsset('repo', 'ticket', {
        kind: 'reference',
        name: 'note',
        layout: 'file',
        entries: [{ type: 'file', path: 'note.txt', content: new TextEncoder().encode('é🙂') }],
      }),
    )
    if (message.startsWith('ticket asset')) {
      expect(error.name).toBe('TicketAssetValidationError')
      expect(error.message).toBe(message)
    } else {
      expect(error).toBeInstanceOf(StoreWriteTooLargeError)
      expect(error).toMatchObject({
        requestBytes: Buffer.byteLength(JSON.stringify(calls.at(-1)!.body)),
      })
    }
  }
})

describe('build creation identity capability', () => {
  function probing(health: () => Response) {
    const paths: string[] = []
    const store = new RemoteBuildStore({
      url: 'http://store.test',
      retry: false,
      fetchFn: (async (input: string | URL | Request) => {
        const path = new URL(String(input)).pathname
        paths.push(path)
        if (path === '/health') return health()
        return Response.json({ status: 'unknown', reason: 'unsupported-capability' })
      }) as typeof fetch,
    })
    return { store, paths }
  }

  test('an advertised creation key is keyed; its absence or a missing route is allocated', async () => {
    for (const [health, expected] of [
      [() => Response.json({ capabilities: ['build-creation-key-v1'] }), 'keyed'],
      [() => Response.json({ capabilities: ['dispatch-placement-v1'] }), 'allocated'],
      [() => Response.json({ ok: true }), 'allocated'],
      [() => new Response('missing', { status: 404 }), 'allocated'],
    ] as const) {
      const { store, paths } = probing(health)
      expect(await store.buildCreationIdentity()).toBe(expected)
      expect(await store.buildCreationIdentity()).toBe(expected)
      await store.getDispatchPlacement('/r')
      // One probe per instance, shared with the placement capability.
      expect(paths.filter((path) => path === '/health')).toHaveLength(1)
    }
  })

  test('a failed probe throws and is retried rather than cached', async () => {
    let failing = true
    const { store, paths } = probing(() =>
      failing
        ? Response.json({ error: 'unavailable', kind: 'error' }, { status: 503 })
        : Response.json({ capabilities: ['build-creation-key-v1'] }),
    )
    await expect(store.buildCreationIdentity()).rejects.toThrow()
    failing = false
    expect(await store.buildCreationIdentity()).toBe('keyed')
    expect(paths).toEqual(['/health', '/health'])
  })

  test('createBuild sends the creation key on the wire', async () => {
    const { fetchFn, calls } = fakeFetch([
      { body: { slug: 's', repo: '/r', createdAt: 'x', updatedAt: 'x' }, status: 201 },
    ])
    const store = new RemoteBuildStore({ url: 'http://store.test', fetchFn })
    await store.createBuild({ slug: 's', repo: '/r', creationKey: 'prep_1' })
    expect(calls[0]?.body).toMatchObject({ creationKey: 'prep_1' })
  })
})

describe('changed-builds feed and paged listing compatibility', () => {
  const unsupported = [
    [501, 'unsupported-operation', 'feed unsupported'],
    [404, 'not-found', 'no route: GET /repos/:repo/ROUTE'],
    [404, 'not-found', 'no route: GET /repos/org%2Frepo/ROUTE'],
    [404, 'not-found', 'unknown repo "org/repo"'],
  ] as const
  const operations = [
    {
      route: 'changed-builds',
      capability: 'changedBuilds',
      act: (store: RemoteBuildStore) => store.listBuildsChangedSince('org/repo', '0'),
    },
    {
      route: 'build-page',
      capability: 'buildPage',
      act: (store: RemoteBuildStore) => store.listBuildsPage('org/repo'),
    },
    {
      route: 'build-page',
      capability: 'buildPageFilters',
      act: (store: RemoteBuildStore) => store.listBuildsPage('org/repo', { kind: 'node' }),
    },
    {
      route: 'merged-build-page',
      capability: 'mergedBuildPage',
      act: (store: RemoteBuildStore) => store.listMergedBuildsPage('org/repo'),
    },
    {
      route: 'changed-builds',
      capability: 'wakeFeed',
      act: (store: RemoteBuildStore) =>
        store.listBuildsChangedSince('org/repo', '0', { wake: true }),
    },
    {
      route: 'wake-head',
      capability: 'wakeHead',
      act: (store: RemoteBuildStore) => store.getRepoWakeHead('org/repo'),
    },
    {
      route: 'work-builds',
      capability: 'workBuilds',
      act: (store: RemoteBuildStore) => store.listWorkBuilds('org/repo', { prNumber: 7 }),
    },
    {
      route: 'related-builds',
      capability: 'relatedBuilds',
      act: (store: RemoteBuildStore) => store.listRelatedBuilds('org/repo', { childrenOf: 'n' }),
    },
    {
      route: 'readiness',
      capability: 'readiness',
      act: (store: RemoteBuildStore) => store.getRepoReadiness('org/repo'),
    },
    {
      route: 'landing-revision',
      capability: 'landingRevision',
      act: (store: RemoteBuildStore) => store.getRepoLandingRevision('org/repo'),
    },
  ] as const
  for (const operation of operations)
    for (const [status, kind, error] of unsupported)
      test(`${operation.route}: ${status} ${error} is a typed capability error after one request`, async () => {
        const urls: string[] = []
        const store = new RemoteBuildStore({
          url: 'http://store.test',
          fetchFn: (async (input: RequestInfo | URL) => {
            urls.push(String(input))
            return Response.json(
              { kind, error: error.replace('ROUTE', operation.route) },
              { status },
            )
          }) as unknown as typeof fetch,
        })
        const failure = await operation.act(store).catch((caught: unknown) => caught)
        expect(failure).toBeInstanceOf(BuildFeedUnsupportedError)
        expect((failure as BuildFeedUnsupportedError).capability).toBe(operation.capability)
        expect(urls).toHaveLength(1)
        expect(new URL(urls[0]!).pathname).toBe(`/repos/org%2Frepo/${operation.route}`)
      })
  for (const operation of operations)
    for (const [status, body] of [
      [404, { kind: 'not-found', error: 'unknown repo "other"' }],
      [404, { kind: 'not-found', error: 'no route: GET /repos/:repo/builds' }],
      [500, { kind: 'internal', error: 'outage' }],
      [400, { kind: 'validation', error: 'bad' }],
    ] as const)
      test(`${operation.route}: ${status} ${body.error} is not a capability error`, async () => {
        let calls = 0
        const store = new RemoteBuildStore({
          url: 'http://store.test',
          retry: false,
          fetchFn: (async () => {
            calls++
            return Response.json(body, { status })
          }) as unknown as typeof fetch,
        })
        const failure = await operation.act(store).catch((caught: unknown) => caught)
        expect(failure).toBeInstanceOf(Error)
        expect(failure).not.toBeInstanceOf(BuildFeedUnsupportedError)
        expect(calls).toBe(1)
      })
  test('a filter answer without its query echo, or a missing slot-idle route, is a capability error', async () => {
    const requests: { url: string; method: string }[] = []
    const answers: Response[] = []
    const store = new RemoteBuildStore({
      url: 'http://store.test',
      fetchFn: (async (input: RequestInfo | URL, init?: RequestInit) => {
        requests.push({ url: String(input), method: init?.method ?? 'GET' })
        return answers.shift()!
      }) as unknown as typeof fetch,
    })
    const build = {
      slug: 'a',
      wakePosition: '3',
      duties: ['open' as const],
      changePosition: '5',
    }
    // An older server ignores the filter and answers every work build.
    answers.push(Response.json({ builds: [build] }))
    const failure = await store
      .listWorkBuilds('org/repo', { slotCandidates: 'r1' })
      .catch((caught: unknown) => caught)
    expect((failure as BuildFeedUnsupportedError).capability).toBe('workBuildFilters')
    expect(requests).toHaveLength(1)
    expect(new URL(requests[0]!.url).search).toBe('?slotCandidates=r1')
    answers.push(Response.json({ query: 'slotCandidates', builds: [build] }))
    expect(await store.listWorkBuilds('org/repo', { slotCandidates: 'r1' })).toEqual([build])
    answers.push(Response.json({ query: 'all', builds: [] }))
    await expect(store.listWorkBuilds('org/repo', { execution: true })).rejects.toThrow(
      BuildFeedUnsupportedError,
    )
    expect(new URL(requests.at(-1)!.url).search).toBe('?execution=1')

    requests.length = 0
    answers.push(
      Response.json(
        { kind: 'not-found', error: 'no route: POST /repos/:repo/slot-idle' },
        { status: 404 },
      ),
    )
    const verdict = { position: '5', rules: 'r1' }
    const missing = await store
      .recordSlotIdle('org/repo', 'a', verdict)
      .catch((caught: unknown) => caught)
    expect((missing as BuildFeedUnsupportedError).capability).toBe('slotIdle')
    expect(requests).toEqual([
      { url: 'http://store.test/repos/org%2Frepo/slot-idle', method: 'POST' },
    ])
    answers.push(Response.json({ recorded: true }))
    expect(await store.recordSlotIdle('org/repo', 'a', verdict)).toBe(true)
  })

  test('a landing answer needs its query echo; a missing landings route is a capability error', async () => {
    const requests: { url: string; method: string; body: unknown }[] = []
    const answers: Response[] = []
    const store = new RemoteBuildStore({
      url: 'http://store.test',
      fetchFn: (async (input: RequestInfo | URL, init?: RequestInit) => {
        requests.push({
          url: String(input),
          method: init?.method ?? 'GET',
          body: init?.body === undefined ? undefined : JSON.parse(String(init.body)),
        })
        return answers.shift()!
      }) as unknown as typeof fetch,
    })
    const query = { shas: ['b', 'a', 'a'] }
    const landing = { slug: 'n', sha: 'a', contribution: ['build:x'] }
    for (const answer of [
      Response.json(
        { kind: 'not-found', error: 'no route: POST /repos/:repo/landings' },
        { status: 404 },
      ),
      Response.json({ landings: [landing] }),
      Response.json({ query: 'unrecordedNodes', landings: [landing] }),
    ]) {
      answers.push(answer)
      const failure = await store.listLandings('org/repo', query).catch((caught: unknown) => caught)
      expect((failure as BuildFeedUnsupportedError).capability).toBe('landings')
    }
    // One request each, the validated query as the body; never a fallback.
    expect(requests).toHaveLength(3)
    for (const request of requests)
      expect(request).toEqual({
        url: 'http://store.test/repos/org%2Frepo/landings',
        method: 'POST',
        body: { slugs: [], shas: ['a', 'b'], transports: [] },
      })
    answers.push(Response.json({ query: 'keys', landings: [{ ...landing, extra: 1 }] }))
    expect(await store.listLandings('org/repo', query)).toEqual([landing])
    answers.push(Response.json({ query: 'unrecordedNodes', landings: [{ slug: 'n', sha: 'a' }] }))
    expect(await store.listLandings('org/repo', { unrecordedNodes: true })).toEqual([
      { slug: 'n', sha: 'a' },
    ])
    expect(requests.at(-1)!.body).toEqual({ unrecordedNodes: true })
  })

  test('arguments are validated before any request', async () => {
    let calls = 0
    const store = new RemoteBuildStore({
      url: 'http://store.test',
      fetchFn: (async () => {
        calls++
        return Response.json({})
      }) as unknown as typeof fetch,
    })
    await expect(store.listBuildsChangedSince('repo', '01')).rejects.toThrow(
      BuildFeedValidationError,
    )
    await expect(store.listBuildsPage('repo', { limit: 0 })).rejects.toThrow(
      BuildFeedValidationError,
    )
    await expect(store.listBuildsPage('repo', { cursor: '!' })).rejects.toThrow(
      BuildFeedValidationError,
    )
    await expect(
      store.listBuildsPage('repo', { kind: 'work' as unknown as 'leaf' }),
    ).rejects.toThrow(BuildFeedValidationError)
    const createdOrder = btoa(JSON.stringify({ v: 1, at: 'x', slug: 'y' })).replace(/=+$/, '')
    await expect(
      store.listBuildsPage('repo', { cursor: createdOrder, activeSince: '2026-11-24T00:00:00Z' }),
    ).rejects.toThrow(BuildFeedValidationError)
    for (const opts of [
      { limit: 0 },
      { cursor: createdOrder },
      { since: 'yesterday' },
      { since: '2026-11-25T00:00:00Z', until: '2026-11-24T00:00:00Z' },
    ])
      await expect(store.listMergedBuildsPage('repo', opts)).rejects.toThrow(
        BuildFeedValidationError,
      )
    expect(calls).toBe(0)
  })
  test('the wake feed requires the server to echo the wake option', async () => {
    const urls: string[] = []
    let echo = false
    const store = new RemoteBuildStore({
      url: 'http://store.test',
      fetchFn: (async (input: RequestInfo | URL) => {
        urls.push(String(input))
        return Response.json({
          position: '9',
          builds: [{ slug: 'b', position: '9' }],
          ...(echo ? { wake: true } : {}),
        })
      }) as unknown as typeof fetch,
    })
    // An older server ignores `wake` and answers the change feed.
    const failure = await store
      .listBuildsChangedSince('repo', '3', { wake: true })
      .catch((caught: unknown) => caught)
    expect(failure).toBeInstanceOf(BuildFeedUnsupportedError)
    expect((failure as BuildFeedUnsupportedError).capability).toBe('wakeFeed')
    expect(Object.fromEntries(new URL(urls[0]!).searchParams)).toEqual({ since: '3', wake: '1' })
    echo = true
    expect(await store.listBuildsChangedSince('repo', '3', { wake: true })).toEqual({
      position: '9',
      builds: [{ slug: 'b', position: '9' }],
    })
  })
  test('a filtered page requires the server to echo the filters it applied', async () => {
    const urls: string[] = []
    let echo: unknown
    const store = new RemoteBuildStore({
      url: 'http://store.test',
      fetchFn: (async (input: RequestInfo | URL) => {
        urls.push(String(input))
        return Response.json({
          builds: [],
          next: null,
          ...(echo === undefined ? {} : { filters: echo }),
        })
      }) as unknown as typeof fetch,
    })
    const opts = {
      kind: 'leaf',
      outcome: 'merged',
      activeSince: '2026-11-24T02:00:00+02:00',
    } as const
    // An older server ignores the parameters and answers without the echo.
    for (const answer of [undefined, { kind: 'leaf', outcome: 'merged' }]) {
      echo = answer
      const failure = await store.listBuildsPage('repo', opts).catch((caught: unknown) => caught)
      expect(failure).toBeInstanceOf(BuildFeedUnsupportedError)
      expect((failure as BuildFeedUnsupportedError).capability).toBe('buildPageFilters')
    }
    expect(urls).toHaveLength(2)
    const query = new URL(urls[0]!).searchParams
    expect(query.get('kind')).toBe('leaf')
    expect(query.get('outcome')).toBe('merged')
    expect(query.get('activeSince')).toBe('2026-11-24T00:00:00.000Z')
    echo = { kind: 'leaf', outcome: 'merged', activeSince: '2026-11-24T00:00:00.000Z' }
    expect(await store.listBuildsPage('repo', opts)).toEqual({ builds: [], next: null })
  })
})

describe('rollup values (SPEC §7.7)', () => {
  const scope = { kind: 'rollup', repo: 'org/repo' } as const
  const request = { reducer: 'stepDurations', read: { window: '30d' } }
  const canonical = async () => {
    const { stepDurationsRollup } = await import('../../kernel/step-durations')
    return {
      version: stepDurationsRollup.version,
      cursor: 0,
      value: { position: '7', window: '30d', steps: [] },
    }
  }
  const client = (respond: () => Response) => {
    const urls: string[] = []
    const store = new RemoteBuildStore({
      url: 'http://store.test',
      retry: false,
      fetchFn: (async (url: string | URL | Request, init?: RequestInit) => {
        urls.push(`${init?.method ?? 'GET'} ${new URL(String(url)).pathname}`)
        return respond()
      }) as unknown as typeof fetch,
    })
    return { store, urls }
  }

  test('one POST answers the canonical value', async () => {
    const body = await canonical()
    const { store, urls } = client(() => Response.json(body))
    expect(await store.getReducerValue(scope, request)).toEqual(body)
    expect(urls).toEqual(['POST /repos/org%2Frepo/rollup-values'])
  })

  for (const [name, respond] of [
    [
      'an absent route',
      async () => Response.json({ kind: 'not-found', error: 'no route' }, { status: 404 }),
    ],
    ['a disallowed method', async () => new Response(null, { status: 405 })],
    [
      'an older server refusing the rollup name',
      async () =>
        Response.json(
          { kind: 'validation', error: 'unknown rollup "buildRoster"' },
          { status: 400 },
        ),
    ],
    ['a different version', async () => Response.json({ ...(await canonical()), version: 999 })],
    [
      'an unrepresentable value',
      async () => Response.json({ ...(await canonical()), value: { steps: 1 } }),
    ],
    ['an invalid envelope', async () => Response.json({ value: {} })],
    ['a non-JSON body', async () => new Response('<html>', { status: 200 })],
  ] as const)
    test(`${name} is a typed incompatibility and makes no other request`, async () => {
      const { ReducerValueIncompatibilityError } = await import('./compatibility')
      const response = await respond()
      const { store, urls } = client(() => response)
      const failure = await store.getReducerValue(scope, request).catch((caught: unknown) => caught)
      expect(failure).toBeInstanceOf(ReducerValueIncompatibilityError)
      expect((failure as InstanceType<typeof ReducerValueIncompatibilityError>).scope).toEqual(
        scope,
      )
      expect(urls).toEqual(['POST /repos/org%2Frepo/rollup-values'])
    })

  test('the roster is one POST answering the canonical value', async () => {
    const { buildRosterRollup } = await import('../../kernel/build-roster')
    const body = {
      version: buildRosterRollup.version,
      cursor: 0,
      value: {
        position: '3',
        live: [{ slug: 'b', kind: 'work', createdAt: '2026-11-24T00:00:00.000Z' }],
        finished: [
          { slug: 'a', kind: 'node', outcome: 'aborted', completedAt: '2026-11-23T00:00:00.000Z' },
        ],
      },
    }
    const { store, urls } = client(() => Response.json(body))
    expect(await store.getReducerValue(scope, { reducer: 'buildRoster' })).toEqual(body)
    expect(urls).toEqual(['POST /repos/org%2Frepo/rollup-values'])
  })

  test('other refusals keep their own errors', async () => {
    const { ReducerValueIncompatibilityError } = await import('./compatibility')
    const refused = (status: number, kind: string) =>
      client(() => Response.json({ kind, error: 'no' }, { status }))
        .store.getReducerValue(scope, request)
        .catch((caught: unknown) => caught)
    expect(await refused(401, 'auth')).toBeInstanceOf(AuthError)
    for (const failure of [await refused(400, 'conflict'), await refused(500, 'internal')]) {
      expect(failure).toBeInstanceOf(Error)
      expect(failure).not.toBeInstanceOf(ReducerValueIncompatibilityError)
    }
  })

  test('invalid requests reject before any request', async () => {
    const { store, urls } = client(() => Response.json({}))
    await expect(store.getReducerValue(scope, { reducer: 'nope' })).rejects.toThrow(
      'unknown rollup',
    )
    await expect(
      store.getReducerValue(scope, { reducer: 'stepDurations', read: { window: '1y' } }),
    ).rejects.toThrow()
    expect(urls).toEqual([])
  })
})

// ── Transient retries (#1357) ────────────────────────────────────────────────

describe('transient retries', () => {
  /** Fake retry seams: no real timers; `fire` aborts the retry bound. */
  function retrying(
    answers: Array<Response | ((signal?: AbortSignal) => Response | Promise<Response>)>,
  ) {
    const calls: { path: string; signal: AbortSignal | undefined }[] = []
    const timeouts: number[] = []
    let controller: AbortController | undefined
    const fetchFn = (async (input: string | URL | Request, init?: RequestInit) => {
      calls.push({ path: new URL(String(input)).pathname, signal: init?.signal ?? undefined })
      const next = answers.shift()
      if (next === undefined) throw new Error('no answer left')
      return typeof next === 'function' ? next(init?.signal ?? undefined) : next
    }) as typeof fetch
    const store = new RemoteBuildStore({
      url: 'http://store.test',
      fetchFn,
      retry: {
        sleep: async () => {},
        timeout: (ms) => {
          timeouts.push(ms)
          controller = new AbortController()
          return { signal: controller.signal, cancel: () => {} }
        },
      },
    })
    return { store, calls, timeouts, fire: () => controller!.abort(new Error('bound')) }
  }
  const unavailable = (status = 503, headers: Record<string, string> = {}) =>
    Response.json({ error: 'hosted store is unavailable', kind: 'internal' }, { status, headers })
  const stalled = (status: number, headers: Record<string, string> = {}) =>
    new Response(
      new ReadableStream({
        start(controller) {
          controller.enqueue(new TextEncoder().encode('{'))
        },
      }),
      { status, headers },
    )

  test('idempotent reads and holder-checked writes retry; the retry carries a signal', async () => {
    const read = retrying([unavailable(), Response.json(wireRepo())])
    expect(await read.store.getRepo('acme/rate-limiter')).toEqual(wireRepo())
    expect(read.calls).toHaveLength(2)
    expect(read.calls[1]!.signal).toBeInstanceOf(AbortSignal)

    const memory = new MemoryBuildStore()
    await memory.ensureRepo('r')
    const { catalogIdentity: _identity, ...value } = await memory.getReducerValue(
      { kind: 'repo', repo: 'r' },
      { reducer: 'repositoryAttention' },
    )
    const post = retrying([unavailable(500), Response.json(value)])
    expect(
      (
        await post.store.getReducerValue(
          { kind: 'repo', repo: 'r' },
          { reducer: 'repositoryAttention' },
        )
      ).value,
    ).toEqual(value.value)
    expect(post.calls).toHaveLength(2)

    const lease = retrying([unavailable(), Response.json({ ok: true })])
    expect(await lease.store.claimRepoLease('r', 'holder', 1000)).toBe(true)
    expect(lease.calls).toHaveLength(2)
  })

  test('a plain append is not retried and fails typed', async () => {
    const { store, calls, timeouts } = retrying([unavailable()])
    const error = await rejectionOf(
      store.appendRepo('r', {
        actor: DISPATCHER,
        type: 'dispatcher.tick-yielded',
        payload: { holder: 'h' },
      }),
    )
    expect(error).toBeInstanceOf(RemoteUnavailableError)
    expect(error.message).toBe('hosted store is unavailable')
    expect(calls).toHaveLength(1)
    expect(timeouts).toEqual([])
  })

  test('a keyed creation retries only where the server honors the key', async () => {
    const build = { slug: 's', repo: '/r', createdAt: T0, updatedAt: T0 }
    const keyed = retrying([
      unavailable(),
      Response.json({ capabilities: ['build-creation-key-v1'] }),
      Response.json(build, { status: 201 }),
    ])
    await keyed.store.createBuild({ slug: 's', repo: '/r', creationKey: 'k' })
    expect(keyed.calls.map((call) => call.path)).toEqual(['/builds', '/health', '/builds'])

    // A first attempt that landed but lost its response: the retry's conflict
    // adopts the build at the key's own slug instead of failing the creation.
    const slug = creationBuildSlug('/r', 's', 'k')
    const conflict = () =>
      Response.json({ error: 'already exists', kind: 'conflict' }, { status: 409 })
    const lost = retrying([
      () => {
        throw new Error('create response lost')
      },
      Response.json({ capabilities: ['build-creation-key-v1'] }),
      conflict(),
      Response.json({ ...build, slug }),
    ])
    expect((await lost.store.createBuild({ slug: 's', repo: '/r', creationKey: 'k' })).slug).toBe(
      slug,
    )
    expect(lost.calls.map((call) => call.path)).toEqual([
      '/builds',
      '/health',
      '/builds',
      `/builds/${slug}`,
    ])
    // A conflict on the first attempt is not this call's lost response.
    const repeat = retrying([conflict()])
    await expect(
      repeat.store.createBuild({ slug: 's', repo: '/r', creationKey: 'k' }),
    ).rejects.toThrow('already exists')
    expect(repeat.calls).toHaveLength(1)

    // The adoption read belongs to the creation's retry bound: a stalled body
    // or a hung request ends there, never past the invocation deadline.
    const hung = (signal?: AbortSignal) =>
      new Promise<Response>((_, reject) =>
        signal?.addEventListener('abort', () => reject(signal.reason), { once: true }),
      )
    for (const adoption of [stalled(200), hung]) {
      const { store, calls, fire } = retrying([
        () => {
          throw new Error('create response lost')
        },
        Response.json({ capabilities: ['build-creation-key-v1'] }),
        conflict(),
        adoption,
      ])
      const pending = store.createBuild({ slug: 's', repo: '/r', creationKey: 'k' })
      for (let i = 0; i < 100 && calls.length < 4; i++) await Promise.resolve()
      for (let i = 0; i < 5; i++) await Promise.resolve()
      expect(calls[3]?.signal?.aborted).toBe(false)
      fire()
      expect(await rejectionOf(pending)).toBeInstanceOf(RemoteUnavailableError)
    }

    const allocated = retrying([unavailable(), Response.json({ capabilities: [] })])
    await expect(
      allocated.store.createBuild({ slug: 's', repo: '/r', creationKey: 'k' }),
    ).rejects.toBeInstanceOf(RemoteUnavailableError)
    expect(allocated.calls.map((call) => call.path)).toEqual(['/builds', '/health'])
  })

  test('success and auth failures make one request with no bound', async () => {
    const ok = retrying([Response.json(wireRepo())])
    await ok.store.getRepo('acme/rate-limiter')
    const denied = retrying([Response.json({ error: 'expired', kind: 'auth' }, { status: 401 })])
    expect(await rejectionOf(denied.store.getRepo('r'))).toBeInstanceOf(AuthError)
    for (const { calls, timeouts } of [ok, denied]) {
      expect(calls).toHaveLength(1)
      expect(timeouts).toEqual([])
    }
  })

  test('a stalled body after a failure is cut off at the bound, never left hanging', async () => {
    for (const answers of [
      [unavailable(), stalled(200)],
      [stalled(503, { 'retry-after': '30' })],
    ]) {
      const { store, fire } = retrying(answers)
      const pending = store.getRepo('r')
      for (let i = 0; i < 5; i++) await Promise.resolve()
      fire()
      expect(await rejectionOf(pending)).toBeInstanceOf(RemoteUnavailableError)
    }
  })
})

test('readiness answers strip extras and reject malformed scalar facts', async () => {
  for (const body of [
    { head: '7', everNode: true, extra: 1 },
    { head: '07', everNode: true },
    { head: '7' },
  ]) {
    const store = new RemoteBuildStore({
      url: 'http://store.test',
      fetchFn: (async () => Response.json(body)) as unknown as typeof fetch,
    })
    if ('extra' in body)
      expect(await store.getRepoReadiness('org/repo')).toEqual({ head: '7', everNode: true })
    else await expect(store.getRepoReadiness('org/repo')).rejects.toThrow()
  }
})

test('related ticket lookup forwards a hosted readable id unchanged without listing builds', async () => {
  const urls: URL[] = []
  const store = new RemoteBuildStore({
    url: 'http://store.test',
    fetchFn: (async (input: RequestInfo | URL) => {
      urls.push(new URL(String(input)))
      return Response.json({ builds: [{ slug: 'settled-generation' }] })
    }) as unknown as typeof fetch,
  })
  expect(await store.listRelatedBuilds('org/repo', { ticketId: 'AUT-1522' })).toEqual([
    { slug: 'settled-generation' },
  ])
  expect(urls).toHaveLength(1)
  expect(urls[0]!.pathname).toEndWith('/related-builds')
  expect(urls[0]!.searchParams.get('ticketId')).toBe('AUT-1522')
})
