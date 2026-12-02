/**
 * Client-only unit coverage for HostedTicketSource: the client is driven
 * against a recording fake fetch whose canned responses are parsed through
 * the wire schemas in remote-protocol.ts — the same vocabulary the hosted
 * ticket server composes (the linear.test.ts fake-fetch pattern). The other
 * half of the seam — client → real HTTP → ticket server over a real socket —
 * runs in packages/hosted-store-service/src/ticket-server.seam.test.ts; no
 * server fixture is created here.
 *
 * Pinned as core surface: every operation POSTs `{context, input}` to
 * `{base}/tickets/{operation}` with the bearer token and both version
 * headers, the response projection onto the hosted source identity, and the
 * error rehydration (401/403 → AuthError, protocol bodies → the server's
 * message, non-protocol bodies → the status-line fallback).
 */
import { describe, expect, test } from 'bun:test'
import { STORE_CALLER_HEADER, withStoreCaller } from '../../store/caller-attribution'
import { AuthError } from '../../store/remote/client'
import { RemoteUnavailableError } from '../../store/remote/retry'
import { errorBodySchema } from '../../store/remote/protocol'
import {
  AUTOBUILD_VERSION,
  AUTOBUILD_VERSION_HEADER,
  REMOTE_STORE_PROTOCOL_VERSION,
  REMOTE_STORE_PROTOCOL_VERSION_HEADER,
} from '../../store/remote/version'
import {
  claimWireSchema,
  hostedTicketRequestSchemas,
  TICKET_REVISIONS_HEADER,
  TICKET_REVISIONS_CAPABILITY,
  TICKET_TARGETING_HEADER,
  TICKET_TARGETING_CAPABILITY,
  TICKET_TARGETING_PROBE_NODE,
  TICKET_PAGING_HEADER,
  TICKET_PAGING_CAPABILITY,
  TICKET_COMPLETION_HEADER,
  TICKET_COMPLETION_CAPABILITY,
  TICKET_SEARCH_HEADER,
  TICKET_SEARCH_CAPABILITY,
  dependencyStatesWireSchema,
  successWireSchema,
  ticketStateCountsWireSchema,
  ticketListingWireSchema,
  ticketPageWireSchema,
  ticketWireSchema,
} from './remote-protocol'
import {
  hostedTicketPolicySchema,
  projectTicketPolicy,
  publishedTicketPolicy,
  type HostedTicketPolicy,
} from './remote-protocol'
import {
  HostedTicketPagingError,
  HostedTicketSource,
  hostedTicketPolicy,
  type HostedTicketFetch,
} from './remote'
import type { TicketSource } from '../types'
import { TicketSearchCursorInvalid, TicketSearchUnsupported } from './search'
import { TicketCompletionRangeTooBroad } from './completion'
import { ticketsSchema } from '../../config/schema'

// ── The fake fetch ───────────────────────────────────────────────────────────

interface RecordedCall {
  url: string
  method: string
  headers: Record<string, string>
  body: { context: unknown; input: unknown }
}

interface CannedResponse {
  status?: number
  body?: unknown
  /** Simulate a non-JSON response (a gateway error page): `json()` rejects. */
  jsonThrows?: boolean
  headers?: Record<string, string>
}

/** Canned-exchange fetch: dequeues one response per request, records each. */
function fakeTickets(responses: CannedResponse[]) {
  const calls: RecordedCall[] = []
  const fetchFn: HostedTicketFetch = async (input, init) => {
    calls.push({
      url: typeof input === 'string' ? input : input instanceof URL ? input.toString() : input.url,
      method: init?.method ?? 'GET',
      headers: (init?.headers ?? {}) as Record<string, string>,
      body: JSON.parse(init?.body as string) as { context: unknown; input: unknown },
    })
    const next = responses.shift()
    if (!next) throw new Error('fakeTickets: no canned response left')
    const status = next.status ?? 200
    return {
      ok: status < 400,
      status,
      headers: new Headers(next.headers),
      json: async () => {
        if (next.jsonThrows) throw new Error('invalid json')
        return next.body
      },
    } as Response
  }
  return { fetchFn, calls }
}

// ── Canned responses, built with the protocol's wire schemas ─────────────────

const CONTEXT = { teamKey: 'ENG', claimedState: 'Doing', createState: 'Triage' }

function wireError(error: string, kind: 'auth' | 'validation' | 'internal' | 'conflict') {
  return errorBodySchema.parse({ error, kind })
}

/** A ticket as the *backend source* shapes it — the client must project the
 * ref onto its own 'hosted' identity, so the canned ref says 'linear'. */
const TICKET = ticketWireSchema.parse({
  revision: 'fixture',
  ref: {
    source: 'linear',
    id: 'ENG-42',
    url: 'https://linear.app/acme/issue/ENG-42',
    title: 'Rate-limit auth',
  },
  creationKey: 'uuid-42',
  title: 'Rate-limit auth',
  body: '# Spec\n\nToken bucket on /auth/*.',
  state: 'Ready',
  resolved: false,
  labels: ['autobuild'],
  blockedBy: ['ENG-8'],
})

const OK = successWireSchema.parse({ ok: true })

function makeSource(
  responses: CannedResponse[],
  opts: { url?: string } = {},
): { source: HostedTicketSource; calls: RecordedCall[] } {
  const { fetchFn, calls } = fakeTickets(responses)
  const source = new HostedTicketSource({
    url: opts.url ?? 'https://tickets.example',
    token: 't0k',
    ...CONTEXT,
    fetchFn,
    // Canned exchanges map one response each; retries have their own tests.
    retry: false,
  })
  return { source, calls }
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

describe('HostedTicketSource (client half)', () => {
  test('every operation POSTs {context, input} to {base}/tickets/{operation}', async () => {
    const { source, calls } = makeSource([
      { body: ticketListingWireSchema.parse({ tickets: [], diagnostics: [] }) },
      { body: null }, // get: the ticket server answers JSON null for unknown ids
      { body: claimWireSchema.parse({ claimed: true }) },
      { body: OK }, // comment
      { body: OK }, // transition
      { body: TICKET }, // create
      { body: OK }, // update
      { body: OK }, // add-blocker
      { body: OK }, // remove-blocker
      { body: dependencyStatesWireSchema.parse([]) },
    ])

    await source.listReady({ labels: ['autobuild'], state: 'Ready' })
    expect(await source.get('ENG-42')).toBeNull()
    expect(await source.claim('ENG-42')).toBe(true)
    await source.comment('ENG-42', 'claimed')
    await source.transition('ENG-42', 'Done')
    await source.create({ title: 'X', body: 'y' })
    await source.update('ENG-42', { title: 'Renamed' })
    await source.addBlocker('ENG-42', 'ENG-8')
    await source.removeBlocker('ENG-42', 'ENG-8')
    await source.dependencyStates(['ENG-42'])

    expect(calls.map((c) => c.url)).toEqual([
      'https://tickets.example/tickets/list-ready',
      'https://tickets.example/tickets/get',
      'https://tickets.example/tickets/claim',
      'https://tickets.example/tickets/comment',
      'https://tickets.example/tickets/transition',
      'https://tickets.example/tickets/create',
      'https://tickets.example/tickets/update',
      'https://tickets.example/tickets/add-blocker',
      'https://tickets.example/tickets/remove-blocker',
      'https://tickets.example/tickets/dependency-states',
    ])
    for (const call of calls) {
      expect(call.method).toBe('POST')
      expect(call.headers).toEqual({
        'content-type': 'application/json',
        'x-autobuild-ticket-tree': '1',
        'x-autobuild-ticket-completion': '1',
        'x-autobuild-ticket-comments': '1',
        'x-autobuild-ticket-issue-links': '1',
        'x-autobuild-ticket-priority': '1',
        'x-autobuild-ticket-priority-levels': '1',
        'x-autobuild-ticket-dependency-state': '1',
        'x-autobuild-ticket-policy-create-labels': '1',
        'x-autobuild-ticket-policy-roles': '1',
        'x-autobuild-ticket-targeting': '1',
        'x-autobuild-ticket-paging': '1',
        'x-autobuild-ticket-search': '1',
        authorization: 'Bearer t0k',
        [TICKET_REVISIONS_HEADER]: TICKET_REVISIONS_CAPABILITY,
        [AUTOBUILD_VERSION_HEADER]: AUTOBUILD_VERSION,
        [REMOTE_STORE_PROTOCOL_VERSION_HEADER]: REMOTE_STORE_PROTOCOL_VERSION,
      })
      expect(call.body.context).toEqual(CONTEXT)
    }
    expect(calls.map((c) => c.body.input)).toEqual([
      { labels: ['autobuild'], state: 'Ready' },
      { id: 'ENG-42' },
      { id: 'ENG-42' },
      { id: 'ENG-42', body: 'claimed' },
      { id: 'ENG-42', state: 'Done' },
      { draft: { title: 'X', body: 'y' }, options: {} },
      { id: 'ENG-42', patch: { title: 'Renamed' } },
      { id: 'ENG-42', blockerId: 'ENG-8' },
      { id: 'ENG-42', blockerId: 'ENG-8' },
      { ids: ['ENG-42'] },
    ])
  })

  test('requests carry the ambient caller attribution', async () => {
    const { source, calls } = makeSource([{ body: OK }])
    await withStoreCaller({ kind: 'runner', runner: 'harvest', harvest: 'h1' }, () =>
      source.transition('ENG-42', 'Done'),
    )
    expect(calls[0]?.headers[STORE_CALLER_HEADER]).toBe('kind=runner;runner=harvest;harvest=h1')
  })

  test('a trailing slash on the base URL is normalized away', async () => {
    const { source, calls } = makeSource([{ body: OK }], { url: 'https://tickets.example/' })
    await source.transition('ENG-42', 'Done')
    expect(calls[0]?.url).toBe('https://tickets.example/tickets/transition')
  })

  test('create forwards per-create state and idempotency options', async () => {
    const { source, calls } = makeSource([{ body: TICKET }])
    await source.create(
      { title: 'X', body: 'y', labels: ['ready'], blockedBy: ['ENG-8'] },
      { state: 'Triage', idempotencyKey: 'creation-1', requestedId: 'ENG-706' },
    )
    expect(calls[0]?.body.input).toEqual({
      draft: { title: 'X', body: 'y', labels: ['ready'], blockedBy: ['ENG-8'] },
      options: { state: 'Triage', idempotencyKey: 'creation-1', requestedId: 'ENG-706' },
    })
  })

  test('create keeps the reservation time off the wire', async () => {
    const { source, calls } = makeSource([{ body: TICKET }])
    await source.create(
      { title: 'X', body: 'y' },
      {
        state: 'Triage',
        idempotencyKey: 'creation-1',
        idempotencyKeyReservedAt: '2026-11-06T00:00:00.000Z',
      },
    )
    expect(calls[0]?.body.input).toEqual({
      draft: { title: 'X', body: 'y' },
      options: { state: 'Triage', idempotencyKey: 'creation-1' },
    })
  })

  test('listReady/get/create project the ticket ref onto the hosted source', async () => {
    const { source } = makeSource([
      {
        body: ticketListingWireSchema.parse({ tickets: [TICKET], diagnostics: ['dropped ENG-9'] }),
      },
      { body: TICKET },
      { body: TICKET },
    ])
    const listing = await source.listReady({})
    expect(listing.tickets.every((ticket) => ticket.ref.source === 'hosted')).toBe(true)
    expect(listing.diagnostics).toEqual(['dropped ENG-9'])
    expect((await source.get('ENG-42'))?.ref.source).toBe('hosted')
    expect(
      (await source.create({ title: 'X', body: 'y' }, { idempotencyKey: 'k1' })).ref.source,
    ).toBe('hosted')
  })

  test('the rest of the ticket shape survives the projection unchanged', async () => {
    const { source } = makeSource([{ body: TICKET }])
    expect(await source.get('ENG-42')).toEqual({
      kind: 'work',
      revision: 'fixture',
      ref: {
        source: 'hosted',
        id: 'ENG-42',
        url: 'https://linear.app/acme/issue/ENG-42',
        title: 'Rate-limit auth',
      },
      creationKey: 'uuid-42',
      title: 'Rate-limit auth',
      body: '# Spec\n\nToken bucket on /auth/*.',
      state: 'Ready',
      resolved: false,
      labels: ['autobuild'],
      blockedBy: ['ENG-8'],
    })
  })

  test('claim reads its boolean from the claim response', async () => {
    const won = makeSource([{ body: claimWireSchema.parse({ claimed: true }) }])
    expect(await won.source.claim('ENG-42')).toBe(true)
    const lost = makeSource([{ body: claimWireSchema.parse({ claimed: false }) }])
    expect(await lost.source.claim('ENG-42')).toBe(false)
  })

  test('dependencyStates parses the wire list unchanged', async () => {
    const { source } = makeSource([
      {
        body: dependencyStatesWireSchema.parse([
          { id: 'ENG-8', exists: true, resolved: true, blockedBy: [] },
          { id: 'ENG-9', exists: false, resolved: false, blockedBy: ['ENG-8'] },
        ]),
      },
    ])
    expect(await source.dependencyStates(['ENG-8', 'ENG-9'])).toEqual([
      { id: 'ENG-8', exists: true, resolved: true, blockedBy: [] },
      { id: 'ENG-9', exists: false, resolved: false, blockedBy: ['ENG-8'] },
    ])
  })

  test('countStates posts the requested names and decodes counts only', async () => {
    const { source, calls } = makeSource([
      { body: ticketStateCountsWireSchema.parse([{ name: 'Triage', tickets: 3 }]) },
    ])
    expect(await source.countStates(['triage'])).toEqual([{ name: 'Triage', tickets: 3 }])
    expect(calls[0]?.url).toBe('https://tickets.example/tickets/state-counts')
    expect(calls[0]?.body.input).toEqual({ names: ['triage'] })
    expect(hostedTicketRequestSchemas['state-counts'].safeParse(calls[0]?.body).success).toBe(true)
  })

  test('countStates rejects when an older server does not know the operation', async () => {
    const missing = makeSource([
      { status: 404, body: wireError('unknown ticket operation', 'validation') },
    ])
    await expect(missing.source.countStates(['Triage'])).rejects.toThrow()
    const invalid = makeSource([
      { status: 400, body: wireError('invalid request body', 'validation') },
    ])
    await expect(invalid.source.countStates(['Triage'])).rejects.toThrow()
    const rows = makeSource([{ body: [{ name: 'Triage', tickets: 1, about: 'x' }] }])
    await expect(rows.source.countStates(['Triage'])).rejects.toThrow()
  })

  test('dependencyStates decodes an opted-in blocker state', async () => {
    const { source } = makeSource([
      {
        body: [{ id: 'ENG-8', exists: true, resolved: false, state: 'rejected', blockedBy: [] }],
      },
    ])
    expect(await source.dependencyStates(['ENG-8'])).toEqual([
      { id: 'ENG-8', exists: true, resolved: false, state: 'rejected', blockedBy: [] },
    ])
  })

  // ── Error rehydration ────────────────────────────────────────────────────

  test('401 and 403 surface as AuthError carrying the server message', async () => {
    const denied = makeSource([{ status: 401, body: wireError('missing bearer token', 'auth') }])
    const deniedErr = await rejectionOf(denied.source.get('ENG-42'))
    expect(deniedErr).toBeInstanceOf(AuthError)
    expect(deniedErr.message).toBe('missing bearer token')

    const forbidden = makeSource([
      {
        status: 403,
        body: wireError('token scoped to build "b" may not access ticket operations', 'auth'),
      },
    ])
    const forbiddenErr = await rejectionOf(forbidden.source.listReady({}))
    expect(forbiddenErr).toBeInstanceOf(AuthError)
    expect(forbiddenErr.message).toBe('token scoped to build "b" may not access ticket operations')
  })

  test('other protocol error bodies reject with the server message', async () => {
    const { source } = makeSource([
      { status: 500, body: wireError('blob provider offline', 'internal') },
    ])
    const err = await rejectionOf(source.get('ENG-42'))
    expect(err).toBeInstanceOf(Error)
    expect(err).not.toBeInstanceOf(AuthError)
    expect(err.message).toBe('blob provider offline')
  })

  test('a non-protocol body falls back to the status line', async () => {
    const { source } = makeSource([{ status: 502, body: '<html>bad gateway</html>' }])
    expect((await rejectionOf(source.claim('ENG-42'))).message).toBe('ticket service responded 502')
  })

  test('a non-JSON gateway response also falls back to the status line', async () => {
    const { source } = makeSource([{ status: 504, jsonThrows: true }])
    expect((await rejectionOf(source.transition('ENG-42', 'Done'))).message).toBe(
      'ticket service responded 504',
    )
  })
})

test('ticket wire requires a native completion boolean', () => {
  const { resolved: _resolved, ...missing } = TICKET
  expect(ticketWireSchema.safeParse(missing).success).toBe(false)
  expect(ticketWireSchema.safeParse({ ...TICKET, resolved: 'false' }).success).toBe(false)
  expect(ticketWireSchema.parse({ ...TICKET, resolved: true }).resolved).toBe(true)
})

test.each([true, false, undefined])(
  'hosted wire preserves optional blockersResolved %s',
  async (hint) => {
    const ticket = { ...TICKET, ...(hint === undefined ? {} : { blockersResolved: hint }) }
    const { source } = makeSource([{ body: { tickets: [ticket], diagnostics: [] } }])
    const result = (await source.listReady({})).tickets[0]!
    expect(result.blockersResolved).toBe(hint)
    expect(Object.hasOwn(result, 'blockersResolved')).toBe(hint !== undefined)
  },
)

test('hosted detail preserves exact comment bodies, ordering and optional authors', async () => {
  const comments = [
    { body: '  ☃\r\n\r\nend\n', createdAt: '2026-01-01T00:00:00.000Z', author: 'Ada' },
    { body: 'Attached asset: evidence/test.png\n', createdAt: '2026-01-02T00:00:00.000Z' },
  ]
  const { source } = makeSource([{ body: { ...TICKET, comments } }])
  expect((await source.get('ENG-42'))?.comments).toEqual(comments)
  for (const comment of [
    { body: 1, createdAt: 'now' },
    { body: 'x' },
    { body: 'x', createdAt: 'now', author: 1 },
    { body: 'x', createdAt: 'now', extra: true },
  ]) {
    expect(ticketWireSchema.safeParse({ ...TICKET, comments: [comment] }).success).toBe(false)
  }
})

test('hosted assets reuse the selected ticket URL, credential and injected fetch', async () => {
  const calls: { url: string; authorization: string | null }[] = []
  const source = new HostedTicketSource({
    url: 'https://tickets.example.test/',
    token: 'ticket-only',
    teamKey: 'ENG',
    fetchFn: async (input, init) => {
      calls.push({
        url: String(input),
        authorization: new Headers(init?.headers).get('authorization'),
      })
      return Response.json([])
    },
  })
  expect(await source.assets.listTicketAssets('https://github.com/acme/repo', 'T-1')).toEqual([])
  expect(calls).toEqual([
    {
      url: 'https://tickets.example.test/repos/https%3A%2F%2Fgithub.com%2Facme%2Frepo/tickets/T-1/assets/list',
      authorization: 'Bearer ticket-only',
    },
  ])
  const failing = new HostedTicketSource({
    url: 'https://tickets.example.test',
    token: 'ticket-only',
    teamKey: 'ENG',
    fetchFn: async () => Response.json({ error: 'denied', kind: 'auth' }, { status: 403 }),
  })
  await expect(failing.assets.listTicketAssets('repo', 'T')).rejects.toThrow('denied')
})

test('hosted metadata survives reads and forwards updates including clears', async () => {
  const node = { ...TICKET, kind: 'node', target: 'ENG-1' }
  const { source, calls } = makeSource([
    { body: node },
    { body: { ok: true } },
    { body: { ok: true } },
  ])
  expect(source.integrationTree).toBe(true)
  expect(await source.get('ENG-2')).toMatchObject({ kind: 'node', target: 'ENG-1' })
  await source.update('ENG-2', { target: null })
  await source.mutateIfRevision('ENG-2', '1', { kind: 'update', patch: { kind: 'work' } })
  expect(calls[1]!.body.input).toEqual({ id: 'ENG-2', patch: { target: null } })
  expect(calls[0]!.headers['x-autobuild-ticket-tree']).toBe('1')
})

test('hosted create permits an explicit root target and rejects blank targets', () => {
  const request = {
    context: { teamKey: 'ENG' },
    input: { draft: { title: 'Root', body: 'Body', target: null } },
  }
  expect(hostedTicketRequestSchemas.create.safeParse(request).success).toBe(true)
  expect(
    hostedTicketRequestSchemas.create.safeParse({
      ...request,
      input: { draft: { ...request.input.draft, target: ' ' } },
    }).success,
  ).toBe(false)
})

// ── Project ticket policy roles ──────────────────────────────────────────────

function policy(tickets: Partial<HostedTicketPolicy['tickets']> = {}): HostedTicketPolicy {
  return {
    version: 1,
    tickets: {
      source: 'hosted',
      teamKey: 'AUT',
      readyState: 'ready',
      triageState: 'triage',
      claimedState: 'doing',
      doneState: 'done',
      createState: 'triage',
      proposalState: 'triage',
      ...tickets,
    },
  }
}

test('policy carries optional backlog and rejected roles and refuses overlaps by key', () => {
  expect(
    hostedTicketPolicySchema.parse(policy({ backlogState: 'icebox', rejectedState: 'rejected' }))
      .tickets,
  ).toMatchObject({ backlogState: 'icebox', rejectedState: 'rejected' })
  expect(hostedTicketPolicySchema.safeParse(policy({ backlogState: ' ' })).success).toBe(false)
  for (const [tickets, message] of [
    [{ backlogState: 'Ready' }, 'backlogState "Ready" names the same state as the ready role'],
    [{ rejectedState: 'DONE' }, 'rejectedState "DONE" names the same state as the done role'],
    [
      { backlogState: 'icebox', rejectedState: 'Icebox' },
      'backlogState "icebox" names the same state as the rejected role',
    ],
  ] as const) {
    const result = hostedTicketPolicySchema.safeParse(policy(tickets))
    expect(result.success).toBe(false)
    expect(result.error!.issues.map((issue) => issue.message).join('\n')).toContain(message)
  }
  // Create is not checked, as in config.
  expect(
    hostedTicketPolicySchema.safeParse(policy({ createState: 'icebox', backlogState: 'icebox' }))
      .success,
  ).toBe(true)
})

test('publishedTicketPolicy replaces, retains, and keeps the saved policy on a collision', () => {
  const saved = policy({ backlogState: 'icebox', rejectedState: 'rejected' })
  expect(publishedTicketPolicy(saved, policy(), 'replace')).toEqual({
    policy: policy(),
  })
  expect(publishedTicketPolicy(null, policy(), 'retain-roles')).toEqual({
    policy: policy(),
  })
  expect(publishedTicketPolicy(saved, policy({ readyState: 'Ready' }), 'retain-roles')).toEqual({
    policy: policy({
      readyState: 'Ready',
      backlogState: 'icebox',
      rejectedState: 'rejected',
    }),
  })
  // An explicit role is never altered by the saved one.
  expect(
    publishedTicketPolicy(saved, policy({ backlogState: 'later' }), 'retain-roles').policy.tickets,
  ).toMatchObject({ backlogState: 'later', rejectedState: 'rejected' })
  const ready = publishedTicketPolicy(saved, policy({ readyState: 'icebox' }), 'retain-roles')
  expect(ready.policy).toBe(saved)
  expect(ready.kept).toEqual([
    'legacy publish names readyState "icebox", which the saved backlogState holds',
  ])
  const done = publishedTicketPolicy(saved, policy({ doneState: 'Rejected' }), 'retain-roles')
  expect(done.policy).toBe(saved)
  expect(done.kept).toEqual([
    'legacy publish names doneState "Rejected", which the saved rejectedState holds',
  ])
})

test('projectTicketPolicy hides the roles from readers predating them', () => {
  const saved = policy({ backlogState: 'icebox', rejectedState: 'rejected' })
  expect(projectTicketPolicy(saved, true, true)).toEqual(saved)
  expect(projectTicketPolicy(saved, false, true)).toEqual(policy())
})

test('policy createLabels: schema, publish, retention and projection', () => {
  expect(
    hostedTicketPolicySchema.parse(policy({ createLabels: ['autobuild'] })).tickets.createLabels,
  ).toEqual(['autobuild'])
  for (const bad of ['', ' autobuild', 'autobuild '])
    expect(hostedTicketPolicySchema.safeParse(policy({ createLabels: [bad] })).success).toBe(false)

  const base = { source: 'hosted', teamKey: 'AUT' }
  expect(hostedTicketPolicy(ticketsSchema.parse({ ...base, createLabels: [] }))).toEqual(policy())
  expect(hostedTicketPolicy(ticketsSchema.parse({ ...base, createLabels: ['autobuild'] }))).toEqual(
    policy({ createLabels: ['autobuild'] }),
  )

  const saved = policy({ createLabels: ['autobuild'], backlogState: 'icebox' })
  // A publisher predating createLabels keeps the saved value; one that knows
  // the field replaces it, so omitting it is a deliberate removal.
  expect(
    publishedTicketPolicy(saved, policy({ backlogState: 'icebox' }), 'replace', {
      retainCreateLabels: true,
    }).policy,
  ).toEqual(saved)
  expect(
    publishedTicketPolicy(saved, policy({ backlogState: 'icebox' }), 'replace').policy,
  ).toEqual(policy({ backlogState: 'icebox' }))
  expect(
    publishedTicketPolicy(saved, policy({ createLabels: ['team'] }), 'retain-roles', {
      retainCreateLabels: true,
    }).policy,
  ).toEqual(policy({ createLabels: ['team'], backlogState: 'icebox' }))
  // A roles-unaware publisher is createLabels-unaware too: both are retained.
  expect(
    publishedTicketPolicy(saved, policy(), 'retain-roles', { retainCreateLabels: true }).policy,
  ).toEqual(saved)
  expect(
    publishedTicketPolicy(null, policy(), 'replace', { retainCreateLabels: true }).policy,
  ).toEqual(policy())

  expect(projectTicketPolicy(saved, true, true)).toEqual(saved)
  expect(projectTicketPolicy(saved, true, false)).toEqual(policy({ backlogState: 'icebox' }))
  expect(projectTicketPolicy(saved, false, false)).toEqual(policy())
})

test('a service predating createLabels is named only when the policy carries them', async () => {
  const refusal = {
    status: 400,
    body: wireError('invalid ticket policy envelope', 'validation'),
    headers: { 'x-autobuild-ticket-policy-roles': '1' },
  }
  const labelled = policy({ createLabels: ['autobuild'] })
  const old = makeSource([refusal])
  expect((await rejectionOf(old.source.synchronizePolicy(labelled))).message).toBe(
    'ticket service predates createLabels in ticket policy; upgrade the service or unset [tickets].createLabels',
  )
  expect(old.calls[0]!.headers['x-autobuild-ticket-policy-create-labels']).toBe('1')
  expect(old.calls[0]!.body.input).toEqual(labelled)
  const plain = makeSource([refusal])
  expect((await rejectionOf(plain.source.synchronizePolicy(policy()))).message).toBe(
    'invalid ticket policy envelope',
  )
  const current = makeSource([
    {
      ...refusal,
      body: wireError('invalid ticket policy envelope: bad', 'validation'),
      headers: {
        'x-autobuild-ticket-policy-roles': '1',
        'x-autobuild-ticket-policy-create-labels': '1',
      },
    },
  ])
  expect((await rejectionOf(current.source.synchronizePolicy(labelled))).message).toBe(
    'invalid ticket policy envelope: bad',
  )
})

test('hostedTicketPolicy publishes the roles only when configured', () => {
  const base = { source: 'hosted', teamKey: 'AUT' }
  expect(hostedTicketPolicy(ticketsSchema.parse(base))).toEqual(policy())
  expect(
    hostedTicketPolicy(
      ticketsSchema.parse({
        ...base,
        backlogState: 'icebox',
        rejectedState: 'rejected',
      }),
    ),
  ).toEqual(policy({ backlogState: 'icebox', rejectedState: 'rejected' }))
})

test('a service predating the roles is named only when the policy maps one', async () => {
  const refusal = {
    status: 400,
    body: wireError('invalid ticket policy envelope', 'validation'),
  }
  const roles = policy({ backlogState: 'icebox' })
  const old = makeSource([refusal])
  expect((await rejectionOf(old.source.synchronizePolicy(roles))).message).toBe(
    'ticket service predates backlog/rejected roles in ticket policy; upgrade the service or unset [tickets].backlogState and rejectedState',
  )
  expect(old.calls[0]!.headers['x-autobuild-ticket-policy-roles']).toBe('1')
  expect(old.calls[0]!.body.input).toEqual(roles)
  const plain = makeSource([refusal])
  expect((await rejectionOf(plain.source.synchronizePolicy(policy()))).message).toBe(
    'invalid ticket policy envelope',
  )
  const current = makeSource([
    {
      ...refusal,
      body: wireError('invalid ticket policy envelope: bad', 'validation'),
      headers: { 'x-autobuild-ticket-policy-roles': '1' },
    },
  ])
  expect((await rejectionOf(current.source.synchronizePolicy(roles))).message).toBe(
    'invalid ticket policy envelope: bad',
  )
  const ok = makeSource([{ body: OK }])
  await ok.source.synchronizePolicy(policy())
  expect(ok.calls[0]!.body.input).toEqual(policy())
})

test('hosted priority: writes carry it as given, plain creates omit it, reads keep only urgent', async () => {
  const { source, calls } = makeSource([
    { body: { ...TICKET, priority: 'urgent' } },
    { body: { ...TICKET, priority: 'normal' } },
    { body: OK },
    { body: OK },
    { body: OK },
    { body: OK },
    { body: { ...TICKET, priority: 'normal' } },
    {
      body: ticketListingWireSchema.parse({
        tickets: [{ ...TICKET, priority: 'urgent' }],
        diagnostics: [],
      }),
    },
  ])
  expect((source as TicketSource).priority).toBe(true)
  const urgent = await source.create({ title: 'Hotfix', body: 'spec', priority: 'urgent' })
  expect(urgent.priority).toBe('urgent')
  const normal = await source.create({ title: 'Chore', body: 'spec', priority: 'normal' })
  expect('priority' in normal).toBe(false)
  await source.update('ENG-42', { priority: 'urgent' })
  await source.update('ENG-42', { priority: 'normal' })
  await source.mutateIfRevision('ENG-42', 'fixture', {
    kind: 'update',
    patch: { priority: 'urgent' },
  })
  await source.mutateIfRevision('ENG-42', 'fixture', {
    kind: 'update',
    patch: { priority: 'normal' },
  })
  expect('priority' in ((await source.get('ENG-42')) ?? {})).toBe(false)
  expect((await source.listReady({})).tickets[0]!.priority).toBe('urgent')

  expect(calls.map((call) => call.body.input)).toEqual([
    { draft: { title: 'Hotfix', body: 'spec', priority: 'urgent' }, options: {} },
    { draft: { title: 'Chore', body: 'spec' }, options: {} },
    { id: 'ENG-42', patch: { priority: 'urgent' } },
    { id: 'ENG-42', patch: { priority: 'normal' } },
    {
      id: 'ENG-42',
      expectedRevision: 'fixture',
      mutation: { kind: 'update', patch: { priority: 'urgent' } },
    },
    {
      id: 'ENG-42',
      expectedRevision: 'fixture',
      mutation: { kind: 'update', patch: { priority: 'normal' } },
    },
    { id: 'ENG-42' },
    {},
  ])
  for (const call of calls) expect(call.headers['x-autobuild-ticket-priority']).toBe('1')
})

test('hosted priority: a typed conflict or an older service refusing the key is TicketPriorityUnsupported', async () => {
  const { source } = makeSource([
    {
      status: 409,
      body: { kind: 'conflict', error: 'cannot store priority', code: 'priority-unsupported' },
      headers: { 'x-autobuild-ticket-priority': '1' },
    },
    { status: 400, body: wireError('Unrecognized key: "priority"', 'validation') },
    { status: 400, body: wireError('Unrecognized key: "priority"', 'validation') },
    { status: 400, body: wireError('title must be nonblank', 'validation') },
    {
      status: 400,
      body: wireError('Unrecognized key: "priority"', 'validation'),
      headers: { 'x-autobuild-ticket-priority': '1' },
    },
  ])
  expect((await rejectionOf(source.update('ENG-42', { priority: 'urgent' }))).name).toBe(
    'TicketPriorityUnsupported',
  )
  expect(
    (await rejectionOf(source.create({ title: 'Hotfix', body: 'spec', priority: 'urgent' }))).name,
  ).toBe('TicketPriorityUnsupported')
  expect(
    (
      await rejectionOf(
        source.mutateIfRevision('ENG-42', 'fixture', {
          kind: 'update',
          patch: { priority: 'normal' },
        }),
      )
    ).name,
  ).toBe('TicketPriorityUnsupported')
  const generic = await rejectionOf(source.update('ENG-42', { title: '', priority: 'urgent' }))
  expect(generic.name).toBe('Error')
  expect(generic.message).toBe('title must be nonblank')
  // A current service echoing the capability refuses for an ordinary reason.
  const echoed = await rejectionOf(source.update('ENG-42', { priority: 'urgent' }))
  expect(echoed.name).toBe('Error')
})

describe('hosted targeted listing negotiation', () => {
  const ECHO = { [TICKET_TARGETING_HEADER]: TICKET_TARGETING_CAPABILITY }
  const EMPTY = ticketListingWireSchema.parse({ tickets: [], diagnostics: [] })
  const NO_ROUTE = errorBodySchema.parse({ error: 'no route', kind: 'not-found' })

  test('a fresh source declares nothing and has made no request', () => {
    const { source, calls } = makeSource([])
    expect(source.listTargeting).toBeUndefined()
    expect(calls).toHaveLength(0)
  })

  test('a current service settles support with one probe for the reserved node', async () => {
    const { source, calls } = makeSource([{ body: EMPTY, headers: ECHO }])
    expect(await source.negotiateTargeting()).toBe(true)
    expect(calls.map((call) => call.url)).toEqual([
      'https://tickets.example/tickets/list-targeting',
    ])
    const request = hostedTicketRequestSchemas['list-targeting'].parse(calls[0]!.body)
    expect(request.input.nodeId).toBe(TICKET_TARGETING_PROBE_NODE)
    expect(source.listTargeting).toBeDefined()
    expect(source.listTargeting).toBe(source.listTargeting)
    expect(await source.negotiateTargeting()).toBe(true)
    expect(calls).toHaveLength(1)
  })

  test.each([403, 409])('an echoing %i still settles support', async (status) => {
    const { source } = makeSource([
      { status, body: wireError('refused', status === 403 ? 'auth' : 'conflict'), headers: ECHO },
    ])
    expect(await source.negotiateTargeting()).toBe(true)
    expect(source.listTargeting).toBeDefined()
  })

  test.each([404, 400])(
    'an older service answering %i without the echo settles no support',
    async (status) => {
      const { source, calls } = makeSource([{ status, body: NO_ROUTE }])
      expect(await source.negotiateTargeting()).toBe(false)
      expect(source.listTargeting).toBeUndefined()
      expect(await source.negotiateTargeting()).toBe(false)
      expect(calls).toHaveLength(1)
    },
  )

  test('an inconclusive answer throws, stays unknown, and a later negotiation settles it', async () => {
    const { source } = makeSource([
      { status: 502, jsonThrows: true },
      { body: EMPTY, headers: ECHO },
    ])
    expect((await rejectionOf(source.negotiateTargeting())).message).toBe(
      'could not negotiate targeted listing with the ticket service (HTTP 502)',
    )
    expect(source.listTargeting).toBeUndefined()
    expect(await source.negotiateTargeting()).toBe(true)
  })

  test('a fetch rejection leaves support unknown', async () => {
    const source = new HostedTicketSource({
      url: 'https://tickets.example',
      token: 't0k',
      ...CONTEXT,
      retry: false,
      fetchFn: async () => {
        throw new Error('connection refused')
      },
    })
    expect((await rejectionOf(source.negotiateTargeting())).message).toBe('connection refused')
    expect(source.listTargeting).toBeUndefined()
  })

  test.each([true, false])(
    'an ok policy sync settles support (echo: %p) without a probe',
    async (echo) => {
      const { source, calls } = makeSource([{ body: OK, ...(echo ? { headers: ECHO } : {}) }])
      await source.synchronizePolicy(
        hostedTicketPolicy(ticketsSchema.parse({ source: 'hosted', teamKey: 'ENG' })),
      )
      expect(await source.negotiateTargeting()).toBe(echo)
      expect(calls).toHaveLength(1)
      expect(source.listTargeting === undefined).toBe(!echo)
    },
  )

  test('support follows the service over the source life', async () => {
    const { source } = makeSource([
      { body: EMPTY, headers: ECHO },
      { body: OK }, // an ok answer without the echo: the service was downgraded
      { body: EMPTY, headers: ECHO },
      { status: 404, body: NO_ROUTE },
      { body: OK, headers: ECHO },
    ])
    await source.negotiateTargeting()
    expect(source.listTargeting).toBeDefined()
    await source.comment('ENG-1', 'x')
    expect(source.listTargeting).toBeUndefined()
    await source.listReady({})
    const list = source.listTargeting!
    expect((await rejectionOf(list('ENG-1'))).message).toBe(
      'ticket service predates targeted listing (list-targeting); upgrade the service',
    )
    expect(source.listTargeting).toBeUndefined()
    await source.comment('ENG-1', 'y')
    expect(source.listTargeting).toBeDefined()
  })

  test('a targeted read posts the node id and projects the hosted identity', async () => {
    const { source, calls } = makeSource([
      { body: EMPTY, headers: ECHO },
      {
        body: ticketListingWireSchema.parse({ tickets: [TICKET], diagnostics: [] }),
        headers: ECHO,
      },
      {
        status: 409,
        body: {
          kind: 'conflict',
          error: 'ticket source does not support targeted listing',
          code: 'targeting-unsupported',
        },
        headers: ECHO,
      },
    ])
    await source.negotiateTargeting()
    const listing = await source.listTargeting!('ENG-7')
    expect(calls[1]!.body).toEqual({ context: CONTEXT, input: { nodeId: 'ENG-7' } })
    expect(listing.tickets.map((ticket) => ticket.ref.source)).toEqual(['hosted'])
    expect((await rejectionOf(source.listTargeting!('ENG-7'))).message).toBe(
      'ticket source does not support targeted listing',
    )
    expect(source.listTargeting).toBeDefined()
  })
})

describe('hosted native paging negotiation', () => {
  const ECHO = { [TICKET_PAGING_HEADER]: TICKET_PAGING_CAPABILITY }
  const NO_ROUTE = errorBodySchema.parse({ error: 'no route', kind: 'not-found' })
  const page = (tickets: unknown[], total: number) =>
    ticketPageWireSchema.parse({ tickets, diagnostics: [], total })

  async function pagingSource(responses: CannedResponse[]) {
    const made = makeSource([{ body: OK, headers: ECHO }, ...responses])
    await made.source.comment('ENG-1', 'settle')
    expect(made.source.listPage).toBeDefined()
    made.calls.length = 0
    return made
  }

  test('a fresh source declares no paging and has made no request', () => {
    const { source, calls } = makeSource([])
    expect(source.listPage).toBeUndefined()
    expect(calls).toHaveLength(0)
  })

  test('an ok response without the echo leaves paging undeclared', async () => {
    const { source } = makeSource([{ body: OK }])
    await source.comment('ENG-1', 'x')
    expect(source.listPage).toBeUndefined()
  })

  test('a declared page posts criteria and window and projects the hosted identity', async () => {
    const { source, calls } = await pagingSource([{ body: page([TICKET], 7), headers: ECHO }])
    expect(source.listPage).toBe(source.listPage)
    const listing = await source.listPage!(
      { labels: ['autobuild'], state: 'Ready' },
      { limit: 1, offset: 2, order: 'newest' },
    )
    expect(calls.map((call) => call.url)).toEqual(['https://tickets.example/tickets/list-page'])
    expect(calls[0]!.body).toEqual({
      context: CONTEXT,
      input: {
        criteria: { labels: ['autobuild'], state: 'Ready' },
        page: { limit: 1, offset: 2, order: 'newest' },
      },
    })
    expect(hostedTicketRequestSchemas['list-page'].parse(calls[0]!.body).input.page.limit).toBe(1)
    expect(listing.total).toBe(7)
    expect(listing.tickets.map((ticket) => ticket.ref.source)).toEqual(['hosted'])
  })

  test.each([404, 400])(
    'a declared page refused %i without the echo fails typed, with no listing fallback',
    async (status) => {
      const { source, calls } = await pagingSource([{ status, body: NO_ROUTE }])
      const list = source.listPage!
      const error = await rejectionOf(list({}, { limit: 2 }))
      expect(error).toBeInstanceOf(HostedTicketPagingError)
      expect((error as HostedTicketPagingError).code).toBe('service-predates')
      expect(source.listPage).toBeUndefined()
      expect(calls.map((call) => call.url)).toEqual(['https://tickets.example/tickets/list-page'])
    },
  )

  test('a paging-unsupported answer fails typed and keeps paging declared', async () => {
    const { source } = await pagingSource([
      {
        status: 409,
        body: {
          kind: 'conflict',
          error: 'ticket source does not support paged listing',
          code: 'paging-unsupported',
        },
        headers: ECHO,
      },
    ])
    const error = await rejectionOf(source.listPage!({}, { limit: 2 }))
    expect(error).toBeInstanceOf(HostedTicketPagingError)
    expect((error as HostedTicketPagingError).code).toBe('paging-unsupported')
    expect(error.message).toBe('ticket source does not support paged listing')
    expect(source.listPage).toBeDefined()
  })

  test.each([
    ['more tickets than the limit', page([TICKET, TICKET], 5), { limit: 1 }],
    ['a total smaller than the window', page([TICKET], 2), { limit: 1, offset: 2 }],
    ['no total', ticketListingWireSchema.parse({ tickets: [], diagnostics: [] }), { limit: 1 }],
  ] as const)('an answer with %s fails as an invalid page', async (_name, body, window) => {
    const { source, calls } = await pagingSource([{ body, headers: ECHO }])
    const error = await rejectionOf(source.listPage!({}, window))
    expect(error).toBeInstanceOf(HostedTicketPagingError)
    expect((error as HostedTicketPagingError).code).toBe('invalid-page')
    expect(calls).toHaveLength(1)
  })

  test('an assignee gate is refused without a request', async () => {
    const { source, calls } = await pagingSource([])
    expect((await rejectionOf(source.listPage!({ assignee: 'me' }, { limit: 1 }))).message).toBe(
      'the hosted ticket source does not support an assignee gate',
    )
    expect(calls).toHaveLength(0)
  })
})

describe('hosted completion negotiation', () => {
  const PAGING = { [TICKET_PAGING_HEADER]: TICKET_PAGING_CAPABILITY }
  const BOTH = { ...PAGING, [TICKET_COMPLETION_HEADER]: TICKET_COMPLETION_CAPABILITY }
  const DONE = ticketWireSchema.parse({
    ...TICKET,
    state: 'Done',
    resolved: true,
    resolvedAt: '2026-06-01T00:00:00.000Z',
    kind: 'work',
    target: 'ENG-1',
    targetTitle: 'Feature',
  })

  async function settled(headers: Record<string, string>, responses: CannedResponse[]) {
    const made = makeSource([{ body: OK, headers }, ...responses])
    await made.source.comment('ENG-1', 'settle')
    made.calls.length = 0
    return made
  }

  test('completion paging is declared only after both echoes; criteria need it before any request', async () => {
    const page = ticketPageWireSchema.parse({ tickets: [], diagnostics: [], total: 0 })
    const { source, calls } = await settled(PAGING, [{ body: page, headers: PAGING }])
    // An empty exclusion is no completion criterion and is never serialized.
    await source.listPage!({ state: 'Done', excludeLabels: [] }, { limit: 1 })
    expect(calls[0]!.body).toEqual({
      context: CONTEXT,
      input: { criteria: { state: 'Done' }, page: { limit: 1 } },
    })
    calls.length = 0
    expect(source.listPage).toBeDefined()
    expect(source.completionPaging).toBe(false)
    const error = await rejectionOf(
      source.listPage!({ state: 'Done', excludeLabels: ['internal'] }, { limit: 1 }),
    )
    expect((error as HostedTicketPagingError).code).toBe('service-predates')
    expect(calls).toHaveLength(0)
  })

  test('a declared completion page forwards its criteria and decodes completion fields', async () => {
    const page = ticketPageWireSchema.parse({ tickets: [DONE], diagnostics: [], total: 1 })
    const { source, calls } = await settled(BOTH, [{ body: page, headers: BOTH }])
    expect(source.completionPaging).toBe(true)
    const criteria = {
      state: 'Done',
      excludeLabels: ['internal'],
      since: '2026-06-01T00:00:00.000Z',
      until: '2026-06-02T00:00:00.000Z',
    }
    const listing = await source.listPage!(criteria, { limit: 1, order: 'completed' })
    expect(calls[0]!.headers[TICKET_COMPLETION_HEADER]).toBe(TICKET_COMPLETION_CAPABILITY)
    expect(calls[0]!.body).toEqual({
      context: CONTEXT,
      input: { criteria, page: { limit: 1, order: 'completed' } },
    })
    expect(listing.tickets[0]).toMatchObject({
      resolvedAt: '2026-06-01T00:00:00.000Z',
      targetTitle: 'Feature',
    })
  })

  test('a range too broad fails typed with the service limit after one request', async () => {
    const { source, calls } = await settled(BOTH, [
      {
        status: 409,
        body: {
          kind: 'conflict',
          error: 'database ticket source refuses a completion query over more than 7 tickets',
          code: 'completion-range-too-broad',
          limit: 7,
        },
        headers: BOTH,
      },
    ])
    const error = await rejectionOf(
      source.listPage!({ state: 'Done', since: '2020-01-01T00:00:00Z' }, { limit: 1 }),
    )
    expect(error).toBeInstanceOf(TicketCompletionRangeTooBroad)
    expect((error as TicketCompletionRangeTooBroad).limit).toBe(7)
    expect(calls).toHaveLength(1)
  })
})

describe('hosted search negotiation', () => {
  const ECHO = { [TICKET_SEARCH_HEADER]: TICKET_SEARCH_CAPABILITY }
  const NO_ROUTE = errorBodySchema.parse({ error: 'no route', kind: 'not-found' })
  const HIT = {
    id: 'ENG-42',
    title: 'Rate-limit auth',
    state: 'Ready',
    labels: [] as string[],
    kind: 'work' as const,
  }
  const QUERY = { text: 'rate', state: 'Ready', labels: ['autobuild'], limit: 1, cursor: '9' }

  async function searchSource(responses: CannedResponse[]) {
    const made = makeSource([{ body: OK, headers: ECHO }, ...responses])
    await made.source.comment('ENG-1', 'settle')
    expect(made.source.search).toBeDefined()
    made.calls.length = 0
    return made
  }

  test('a fresh source declares no search and has made no request', () => {
    const { source, calls } = makeSource([])
    expect(source.search).toBeUndefined()
    expect(calls).toHaveLength(0)
  })

  test('an ok response without the echo leaves search undeclared', async () => {
    const { source } = makeSource([{ body: OK }])
    await source.comment('ENG-1', 'x')
    expect(source.search).toBeUndefined()
  })

  test('a declared search posts the query and returns the service page', async () => {
    const answer = { tickets: [HIT], cursor: '42', diagnostics: [] }
    const { source, calls } = await searchSource([{ body: answer, headers: ECHO }])
    expect(await source.search!(QUERY)).toEqual(answer)
    expect(calls.map((call) => call.url)).toEqual(['https://tickets.example/tickets/search'])
    expect(calls[0]!.body).toEqual({ context: CONTEXT, input: QUERY })
    expect(hostedTicketRequestSchemas.search.parse(calls[0]!.body).input).toEqual(QUERY)
  })

  test.each([404, 400])(
    'a declared search refused %i without the echo refuses typed, with no listing fallback',
    async (status) => {
      const { source, calls } = await searchSource([{ status, body: NO_ROUTE }])
      const error = await rejectionOf(source.search!(QUERY))
      expect(error).toBeInstanceOf(TicketSearchUnsupported)
      expect((error as TicketSearchUnsupported).source).toBe('hosted')
      expect(source.search).toBeUndefined()
      expect(calls).toHaveLength(1)
    },
  )

  test('a search-unsupported answer refuses typed and keeps search declared', async () => {
    const { source } = await searchSource([
      {
        status: 409,
        body: { kind: 'conflict', error: 'no search', code: 'search-unsupported' },
        headers: ECHO,
      },
    ])
    expect(await rejectionOf(source.search!(QUERY))).toBeInstanceOf(TicketSearchUnsupported)
    expect(source.search).toBeDefined()
  })

  test('a search-cursor-invalid answer rejects with the cursor', async () => {
    const { source } = await searchSource([
      {
        status: 400,
        body: { kind: 'validation', error: 'bad', code: 'search-cursor-invalid', cursor: '9' },
        headers: ECHO,
      },
    ])
    const error = await rejectionOf(source.search!(QUERY))
    expect(error).toBeInstanceOf(TicketSearchCursorInvalid)
    expect((error as TicketSearchCursorInvalid).cursor).toBe('9')
    expect((error as TicketSearchCursorInvalid).source).toBe('hosted')
  })

  test.each([
    ['more hits than the limit', { tickets: [HIT, HIT], diagnostics: [] }],
    ['a full ticket body', { tickets: [{ ...HIT, body: 'x' }], diagnostics: [] }],
  ] as const)('an answer with %s fails as an invalid search page', async (_name, body) => {
    const { source } = await searchSource([{ body, headers: ECHO }])
    expect((await rejectionOf(source.search!(QUERY))).message).toStartWith(
      'ticket service answered an invalid search page',
    )
  })
})

describe('hosted ticket retries (#1357)', () => {
  function retrying(answers: Array<Response | (() => Response)>) {
    const calls: { operation: string; signal: AbortSignal | undefined }[] = []
    let controller: AbortController | undefined
    const source = new HostedTicketSource({
      url: 'https://tickets.example',
      token: 't0k',
      ...CONTEXT,
      fetchFn: async (input, init) => {
        calls.push({
          operation: new URL(String(input)).pathname.slice('/tickets/'.length),
          signal: init?.signal ?? undefined,
        })
        const next = answers.shift()
        if (next === undefined) throw new Error('no answer left')
        return typeof next === 'function' ? next() : next
      },
      retry: {
        sleep: async () => {},
        timeout: () => {
          controller = new AbortController()
          return { signal: controller.signal, cancel: () => {} }
        },
      },
    })
    return { source, calls, fire: () => controller!.abort(new Error('bound')) }
  }
  const unavailable = () =>
    Response.json({ error: 'hosted store is unavailable', kind: 'internal' }, { status: 503 })
  const policy = hostedTicketPolicy(ticketsSchema.parse({ source: 'hosted', teamKey: 'ENG' }))

  test('policy sync retries a blip; exhausted preparation fails typed before negotiating', async () => {
    const blip = retrying([unavailable(), Response.json(OK)])
    await blip.source.synchronizePolicy(policy)
    expect(blip.calls.map((call) => call.operation)).toEqual(['policy', 'policy'])
    expect(blip.calls[1]!.signal).toBeInstanceOf(AbortSignal)

    const down = retrying([unavailable(), unavailable(), unavailable()])
    const error = await rejectionOf(down.source.prepareForDispatch(policy))
    expect(error).toBeInstanceOf(RemoteUnavailableError)
    expect(error.message).toBe('hosted store is unavailable')
    expect(down.calls.map((call) => call.operation)).toEqual(['policy', 'policy', 'policy'])
  })

  test('a stalled retry body is cut off at the bound', async () => {
    const { source, fire } = retrying([
      unavailable(),
      () =>
        new Response(
          new ReadableStream({
            start(controller) {
              controller.enqueue(new TextEncoder().encode('{'))
            },
          }),
        ),
    ])
    const pending = source.synchronizePolicy(policy)
    for (let i = 0; i < 5; i++) await Promise.resolve()
    fire()
    expect(await rejectionOf(pending)).toBeInstanceOf(RemoteUnavailableError)
  })

  test('claims, comments and unkeyed creates are not retried; keyed creates and auth follow their class', async () => {
    for (const act of [
      (source: HostedTicketSource) => source.claim('ENG-42'),
      (source: HostedTicketSource) => source.comment('ENG-42', 'hi'),
      (source: HostedTicketSource) => source.create({ title: 't', body: 'b' }),
    ]) {
      const { source, calls } = retrying([unavailable()])
      expect(await rejectionOf(act(source))).toBeInstanceOf(RemoteUnavailableError)
      expect(calls).toHaveLength(1)
    }
    const keyed = retrying([unavailable(), Response.json(TICKET)])
    await keyed.source.create({ title: 't', body: 'b' }, { idempotencyKey: 'k' })
    expect(keyed.calls).toHaveLength(2)

    const denied = retrying([Response.json(wireError('expired', 'auth'), { status: 401 })])
    expect(await rejectionOf(denied.source.get('ENG-42'))).toBeInstanceOf(AuthError)
    expect(denied.calls).toHaveLength(1)
  })
})
