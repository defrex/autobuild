import { describe, expect, test } from 'bun:test'
import { projectTicketTree } from './tree'
import { TicketSourceRateLimitError } from '../types'
import { LINEAR_API_URL, LinearTicketSource, type LinearFetch } from './linear'
import { TicketIssueLinksUnsupported } from './issue-links'
import { TicketRevisionUnsupported, mutateTicketIfRevision, ticketRevision } from './revision'
import { TicketSearchCursorInvalid, type TicketSearchInput, searchTickets } from './search'
import { type TicketSearchRow, ticketSearchRequestBudget } from '../../testing/dispatch-read-budget'
import { dispatcherTicketSource } from '../../cli/dispatch-tickets'
import { createPluginRegistry } from '../../plugins/registry'
import {
  budgetedFetch,
  InvocationDeadlineError,
  withInvocationSignal,
} from '../../processes/invocation-budget'

interface RecordedCall {
  url: string
  headers: Record<string, string>
  query: string
  variables: Record<string, unknown>
}

/** Canned-exchange fetch: dequeues one response per request, records each. */
function fakeLinear(
  responses: Array<{ status?: number; body: unknown; headers?: Record<string, string> }>,
) {
  const calls: RecordedCall[] = []
  const fetchFn: LinearFetch = async (url, init) => {
    const parsed = JSON.parse(init.body) as {
      query: string
      variables: Record<string, unknown>
    }
    calls.push({ url, headers: init.headers, ...parsed })
    const next = responses.shift()
    if (!next) throw new Error('fakeLinear: no canned response left')
    const status = next.status ?? 200
    return {
      ok: status < 400,
      status,
      headers: new Headers(next.headers),
      json: async () => next.body,
    }
  }
  return { fetchFn, calls }
}

function connection<T>(nodes: T[], hasNextPage = false, endCursor: string | null = null) {
  return { nodes, pageInfo: { hasNextPage, endCursor } }
}

function makeSource(fetchFn: LinearFetch, claimedState?: string) {
  return new LinearTicketSource({
    apiKey: 'lin_api_test',
    teamKey: 'ENG',
    fetchFn,
    ...(claimedState ? { claimedState } : {}),
  })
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

/** Mirrors what ISSUE_FIELDS actually selects — `state.type` and
 * `inverseRelations` included, so every canned issue looks like a real one. */
function gqlIssue(over: Record<string, unknown> = {}) {
  return {
    team: { key: 'ENG' },
    parent: null as null | {
      team: { key: string }
      id: string
      identifier: string
      title?: string
      labels: {
        nodes: { name: string }[]
        pageInfo: { hasNextPage: boolean; endCursor: string | null }
      }
    },
    id: 'uuid-42',
    identifier: 'ENG-42',
    title: 'Rate-limit auth',
    description: '# Spec\n\nToken bucket on /auth/*.',
    url: 'https://linear.app/acme/issue/ENG-42',
    priority: 0,
    state: { name: 'Ready', type: 'unstarted' },
    labels: connection([{ name: 'autobuild' }]),
    comments: connection([]),
    inverseRelations: { nodes: [], pageInfo: { hasNextPage: false, endCursor: null } },
    ...over,
  }
}

/** A `blocks` relation as it appears on the BLOCKED issue: the relation's
 * `issue` side is the blocker. */
function blocksRelation(
  blockerIdentifier: string,
  relationId = `relation-${blockerIdentifier}`,
  blockerId = `uuid-${blockerIdentifier}`,
) {
  return {
    id: relationId,
    type: 'blocks',
    issue: { id: blockerId, identifier: blockerIdentifier },
  }
}

const TEAM_INFO_RESPONSE = {
  body: {
    data: {
      teams: {
        nodes: [
          {
            id: 'team-uuid',
            states: {
              nodes: [
                { id: 'st-ready', name: 'Ready' },
                { id: 'st-progress', name: 'In Progress' },
                { id: 'st-done', name: 'Done' },
              ],
            },
            labels: {
              nodes: [
                { id: 'lb-auto', name: 'autobuild' },
                { id: 'lb-bug', name: 'bug' },
              ],
            },
          },
        ],
      },
    },
  },
}

describe('LinearTicketSource', () => {
  test('exposes exact workflow state names in provider order and caches team metadata', async () => {
    const { fetchFn, calls } = fakeLinear([TEAM_INFO_RESPONSE])
    const source = makeSource(fetchFn)
    expect(await source.workflowStateNames()).toEqual(['Ready', 'In Progress', 'Done'])
    expect(await source.workflowStateNames()).toEqual(['Ready', 'In Progress', 'Done'])
    expect(calls).toHaveLength(1)
  })

  test('listReady adds an isMe assignee predicate for "me", conjunctive with state and labels', async () => {
    const { fetchFn, calls } = fakeLinear([
      {
        body: {
          data: { issues: { nodes: [], pageInfo: { hasNextPage: false, endCursor: null } } },
        },
      },
    ])
    await makeSource(fetchFn).listReady({
      labels: ['autobuild', 'bug'],
      state: 'Ready',
      assignee: 'me',
    })
    expect(calls[0]?.variables).toEqual({
      first: 10,
      after: null,
      filter: {
        team: { key: { eq: 'ENG' } },
        state: { name: { eq: 'Ready' } },
        assignee: { isMe: { eq: true } },
        and: [
          { labels: { some: { name: { eq: 'autobuild' } } } },
          { labels: { some: { name: { eq: 'bug' } } } },
        ],
      },
    })
  })

  test('listReady filters by assignee email and omits the predicate when absent', async () => {
    const { fetchFn, calls } = fakeLinear([
      {
        body: {
          data: { issues: { nodes: [], pageInfo: { hasNextPage: false, endCursor: null } } },
        },
      },
      {
        body: {
          data: { issues: { nodes: [], pageInfo: { hasNextPage: false, endCursor: null } } },
        },
      },
    ])
    const source = makeSource(fetchFn)
    await source.listReady({ state: 'Ready', assignee: 'p@example.com' })
    await source.listReady({ state: 'Ready' })
    expect(calls[0]?.variables).toEqual({
      first: 10,
      after: null,
      filter: {
        team: { key: { eq: 'ENG' } },
        state: { name: { eq: 'Ready' } },
        assignee: { email: { eq: 'p@example.com' } },
      },
    })
    expect(calls[1]?.variables).toEqual({
      first: 10,
      after: null,
      filter: { team: { key: { eq: 'ENG' } }, state: { name: { eq: 'Ready' } } },
    })
  })

  test('resolveAssignee resolves me through the viewer and an email through users', async () => {
    const user = { id: 'u1', name: 'Pat', email: 'p@example.com' }
    const { fetchFn, calls } = fakeLinear([
      { body: { data: { viewer: user } } },
      { body: { data: { users: { nodes: [user] } } } },
      { body: { data: { users: { nodes: [] } } } },
    ])
    const source = makeSource(fetchFn)
    expect(await source.resolveAssignee('me')).toEqual(user)
    expect(await source.resolveAssignee('p@example.com')).toEqual(user)
    expect(calls[1]?.variables).toEqual({ email: 'p@example.com' })
    expect(await source.resolveAssignee('nobody@example.com')).toBeNull()
  })

  test('listReady sends team + state + and-of-label filters and maps issues to Tickets', async () => {
    const { fetchFn, calls } = fakeLinear([
      {
        body: {
          data: {
            issues: { nodes: [gqlIssue()], pageInfo: { hasNextPage: false, endCursor: null } },
          },
        },
      },
    ])
    const source = makeSource(fetchFn)

    const tickets = await source.listReady({
      labels: ['autobuild', 'bug'],
      state: 'Ready',
    })

    expect(calls).toHaveLength(1)
    expect(calls[0]?.url).toBe(LINEAR_API_URL)
    expect(calls[0]?.headers).toEqual({
      Authorization: 'lin_api_test',
      'Content-Type': 'application/json',
    })
    expect(calls[0]?.variables).toEqual({
      first: 10,
      after: null,
      filter: {
        team: { key: { eq: 'ENG' } },
        state: { name: { eq: 'Ready' } },
        and: [
          { labels: { some: { name: { eq: 'autobuild' } } } },
          { labels: { some: { name: { eq: 'bug' } } } },
        ],
      },
    })
    expect(tickets).toEqual({
      tickets: [
        {
          kind: 'work',
          revision: expect.any(String),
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
          blockersResolved: true,
          labels: ['autobuild'],
        },
      ],
      diagnostics: [],
    })
  })

  test('listReady with no criteria sends only the team filter', async () => {
    const { fetchFn, calls } = fakeLinear([
      {
        body: {
          data: { issues: { nodes: [], pageInfo: { hasNextPage: false, endCursor: null } } },
        },
      },
    ])

    expect(await makeSource(fetchFn).listReady({})).toEqual({
      tickets: [],
      diagnostics: [],
    })
    expect(calls[0]?.variables).toEqual({
      first: 10,
      after: null,
      filter: { team: { key: { eq: 'ENG' } } },
    })
  })

  test('get sends the identifier, maps the issue, and turns a null issue into null', async () => {
    const { fetchFn, calls } = fakeLinear([
      { body: { data: { issue: gqlIssue({ description: null, state: null }) } } },
      { body: { data: { issue: null } } },
    ])
    const source = makeSource(fetchFn)

    const found = await source.get('ENG-42')
    expect(calls[0]?.variables).toEqual({ id: 'ENG-42' })
    expect(found?.body).toBe('')
    expect(found?.state).toBeUndefined()
    expect(found?.ref.id).toBe('ENG-42')

    expect(await source.get('ENG-404')).toBeNull()
  })

  test('claim refuses when the issue already sits in the claimed state (§12)', async () => {
    const { fetchFn, calls } = fakeLinear([
      {
        body: {
          data: {
            issue: { id: 'uuid-42', state: { name: 'In Progress', type: 'started' } },
          },
        },
      },
    ])

    expect(await makeSource(fetchFn).claim('ENG-42')).toBe(false)
    expect(calls).toHaveLength(1)
    expect(calls[0]?.variables).toEqual({ id: 'ENG-42' })
    expect(calls[0]?.query).toContain('state { name type }')
  })

  test('claim refuses completed and canceled issues without issuing a mutation', async () => {
    const { fetchFn, calls } = fakeLinear([
      {
        body: {
          data: { issue: { id: 'uuid-done', state: { name: 'Done', type: 'completed' } } },
        },
      },
      {
        body: {
          data: {
            issue: { id: 'uuid-canceled', state: { name: 'Canceled', type: 'canceled' } },
          },
        },
      },
    ])
    const source = makeSource(fetchFn)

    expect(await source.claim('ENG-42')).toBe(false)
    expect(await source.claim('ENG-43')).toBe(false)
    expect(calls).toHaveLength(2)
    expect(calls.every((call) => call.query.includes('state { name type }'))).toBe(true)
    expect(calls.some((call) => call.query.includes('mutation'))).toBe(false)
  })

  test('claim moves an unclaimed issue to the claimed state', async () => {
    const { fetchFn, calls } = fakeLinear([
      {
        body: {
          data: { issue: { id: 'uuid-42', state: { name: 'Ready', type: 'unstarted' } } },
        },
      },
      TEAM_INFO_RESPONSE,
      { body: { data: { issueUpdate: { success: true } } } },
    ])

    expect(await makeSource(fetchFn).claim('ENG-42')).toBe(true)
    expect(calls).toHaveLength(3)
    expect(calls[1]?.variables).toEqual({ teamKey: 'ENG' })
    expect(calls[2]?.variables).toEqual({ id: 'uuid-42', stateId: 'st-progress' })
  })

  test('claim honors a configured claimed state name', async () => {
    const { fetchFn, calls } = fakeLinear([
      {
        body: {
          data: { issue: { id: 'uuid-42', state: { name: 'Ready', type: 'unstarted' } } },
        },
      },
      TEAM_INFO_RESPONSE,
      { body: { data: { issueUpdate: { success: true } } } },
    ])

    expect(await makeSource(fetchFn, 'Done').claim('ENG-42')).toBe(true)
    expect(calls[2]?.variables).toEqual({ id: 'uuid-42', stateId: 'st-done' })
  })

  test('claim returns false for unknown issues without mutating', async () => {
    const { fetchFn, calls } = fakeLinear([{ body: { data: { issue: null } } }])

    expect(await makeSource(fetchFn).claim('ENG-404')).toBe(false)
    expect(calls).toHaveLength(1)
  })

  test('comment resolves the issue UUID then sends commentCreate', async () => {
    const { fetchFn, calls } = fakeLinear([
      { body: { data: { issue: { id: 'uuid-42' } } } },
      { body: { data: { commentCreate: { success: true } } } },
    ])

    await makeSource(fetchFn).comment('ENG-42', 'Build finished: PR #7')

    expect(calls).toHaveLength(2)
    expect(calls[0]?.variables).toEqual({ id: 'ENG-42' })
    expect(calls[1]?.variables).toEqual({
      issueId: 'uuid-42',
      body: 'Build finished: PR #7',
    })
  })

  test('the state-id cache means one team states query across two transitions', async () => {
    const { fetchFn, calls } = fakeLinear([
      { body: { data: { issue: { id: 'uuid-1' } } } },
      TEAM_INFO_RESPONSE,
      { body: { data: { issueUpdate: { success: true } } } },
      { body: { data: { issue: { id: 'uuid-2' } } } },
      { body: { data: { issueUpdate: { success: true } } } },
    ])
    const source = makeSource(fetchFn)

    await source.transition('ENG-1', 'In Progress')
    await source.transition('ENG-2', 'Done')

    expect(calls).toHaveLength(5)
    const teamQueries = calls.filter((c) => c.query.includes('states { nodes'))
    expect(teamQueries).toHaveLength(1)
    expect(calls[2]?.variables).toEqual({ id: 'uuid-1', stateId: 'st-progress' })
    expect(calls[4]?.variables).toEqual({ id: 'uuid-2', stateId: 'st-done' })
  })

  test('the issue-UUID cache means claim then comment resolves the issue once', async () => {
    const { fetchFn, calls } = fakeLinear([
      {
        body: {
          data: { issue: { id: 'uuid-42', state: { name: 'Ready', type: 'unstarted' } } },
        },
      },
      TEAM_INFO_RESPONSE,
      { body: { data: { issueUpdate: { success: true } } } },
      { body: { data: { commentCreate: { success: true } } } },
    ])
    const source = makeSource(fetchFn)

    await source.claim('ENG-42')
    await source.comment('ENG-42', 'claimed')

    expect(calls).toHaveLength(4)
    expect(calls[3]?.variables).toEqual({ issueId: 'uuid-42', body: 'claimed' })
  })

  test('transition to a state name the team lacks throws with the known states', async () => {
    const { fetchFn } = fakeLinear([
      { body: { data: { issue: { id: 'uuid-1' } } } },
      TEAM_INFO_RESPONSE,
    ])

    await expect(makeSource(fetchFn).transition('ENG-1', 'Shipped')).rejects.toThrow(
      /Shipped.*Ready, In Progress, Done/,
    )
  })

  test('create resolves team and label ids by name and maps the created issue', async () => {
    const { fetchFn, calls } = fakeLinear([
      TEAM_INFO_RESPONSE,
      {
        body: {
          data: { issueCreate: { success: true, issue: gqlIssue() } },
        },
      },
    ])

    const created = await makeSource(fetchFn).create({
      title: 'Rate-limit auth',
      body: '# Spec\n\nToken bucket on /auth/*.',
      labels: ['autobuild'],
    })

    expect(calls).toHaveLength(2)
    expect(calls[0]?.variables).toEqual({ teamKey: 'ENG' })
    expect(calls[1]?.variables).toEqual({
      input: {
        teamId: 'team-uuid',
        title: 'Rate-limit auth',
        description: '# Spec\n\nToken bucket on /auth/*.',
        labelIds: ['lb-auto'],
      },
    })
    expect(created.ref.id).toBe('ENG-42')
    expect(created.labels).toEqual(['autobuild'])
  })

  test('create with createState resolves the state id and files the issue there', async () => {
    const { fetchFn, calls } = fakeLinear([
      TEAM_INFO_RESPONSE,
      {
        body: {
          data: { issueCreate: { success: true, issue: gqlIssue() } },
        },
      },
    ])
    const source = new LinearTicketSource({
      apiKey: 'lin_api_test',
      teamKey: 'ENG',
      fetchFn,
      createState: 'Ready',
    })

    await source.create({ title: 'X', body: 'y' })

    expect(calls[1]?.variables).toEqual({
      input: {
        teamId: 'team-uuid',
        title: 'X',
        description: 'y',
        labelIds: [],
        stateId: 'st-ready',
      },
    })
  })

  test('per-create state and idempotency key override adapter defaults', async () => {
    const { fetchFn, calls } = fakeLinear([
      TEAM_INFO_RESPONSE,
      {
        body: {
          data: { issueCreate: { success: true, issue: gqlIssue() } },
        },
      },
    ])
    const source = new LinearTicketSource({
      apiKey: 'lin_api_test',
      teamKey: 'ENG',
      fetchFn,
      createState: 'Ready',
    })
    const reservedId = crypto.randomUUID()
    await source.create({ title: 'X', body: 'y' }, { state: 'Done', idempotencyKey: reservedId })
    const input = (calls[1]!.variables as { input: Record<string, unknown> }).input
    expect(input.stateId).toBe('st-done')
    expect(input.id).toBe(reservedId)
  })

  test('create with readyAssignee assigns the issue to the resolved user', async () => {
    const viewer = { id: 'user-me', name: 'Pat', email: 'p@example.com' }
    const { fetchFn, calls } = fakeLinear([
      { body: { data: { viewer } } },
      TEAM_INFO_RESPONSE,
      { body: { data: { issueCreate: { success: true, issue: gqlIssue() } } } },
    ])
    await makeSource(fetchFn).create(
      { title: 'X', body: 'y', labels: ['autobuild'] },
      { state: 'Ready', readyAssignee: 'me' },
    )
    expect(calls).toHaveLength(3)
    expect(calls[2]?.variables).toMatchObject({
      input: { assigneeId: 'user-me', stateId: 'st-ready', labelIds: ['lb-auto'] },
    })
  })

  test('create with a readyAssignee naming no user writes nothing', async () => {
    const { fetchFn, calls } = fakeLinear([{ body: { data: { users: { nodes: [] } } } }])
    const error = await rejectionOf(
      makeSource(fetchFn).create(
        { title: 'X', body: 'y' },
        { readyAssignee: 'nobody@example.com' },
      ),
    )
    expect(error.message).toContain('readyAssignee "nobody@example.com" matches no Linear user')
    expect(calls).toHaveLength(1)
  })

  test('an adopted idempotent create is assigned to the readyAssignee', async () => {
    const reservedId = crypto.randomUUID()
    const viewer = { id: 'user-me', name: 'Pat', email: 'p@example.com' }
    const { fetchFn, calls } = fakeLinear([
      { body: { data: { viewer } } },
      TEAM_INFO_RESPONSE,
      { body: { data: { issueCreate: { success: false, issue: null } } } },
      { body: { data: { issue: gqlIssue({ id: reservedId, identifier: 'ENG-88' }) } } },
      { body: { data: { issueUpdate: { success: true } } } },
    ])
    const adopted = await makeSource(fetchFn).create(
      { title: 'X', body: 'y' },
      { idempotencyKey: reservedId, readyAssignee: 'me' },
    )
    expect(adopted.ref.id).toBe('ENG-88')
    expect(calls[4]?.variables).toEqual({ id: reservedId, input: { assigneeId: 'user-me' } })
  })

  test('a duplicate idempotent create adopts the exact reserved issue id', async () => {
    const reservedId = crypto.randomUUID()
    const { fetchFn, calls } = fakeLinear([
      TEAM_INFO_RESPONSE,
      {
        body: {
          errors: [
            {
              message: 'Issue id already exists',
              extensions: { code: 'INPUT_ERROR' },
            },
          ],
        },
      },
      { body: { data: { issue: gqlIssue({ id: reservedId, identifier: 'ENG-88' }) } } },
    ])
    const adopted = await makeSource(fetchFn).create(
      { title: 'X', body: 'y' },
      { idempotencyKey: reservedId },
    )
    expect(adopted.ref.id).toBe('ENG-88')
    expect(adopted.creationKey).toBe(reservedId)
    expect(calls[1]?.variables).toMatchObject({
      input: { id: reservedId },
    })
    expect(calls[2]?.variables).toEqual({ id: reservedId })
  })

  test('an unsuccessful idempotent mutation also adopts the exact reserved id', async () => {
    const { fetchFn, calls } = fakeLinear([
      TEAM_INFO_RESPONSE,
      {
        body: {
          data: { issueCreate: { success: false, issue: null } },
        },
      },
      { body: { data: { issue: gqlIssue({ identifier: 'ENG-89' }) } } },
    ])
    const reservedId = crypto.randomUUID()

    expect(
      (await makeSource(fetchFn).create({ title: 'X', body: 'y' }, { idempotencyKey: reservedId }))
        .ref.id,
    ).toBe('ENG-89')
    expect(calls[2]?.variables).toEqual({ id: reservedId })
  })

  test('idempotent adoption reconciles one missing blocker from duplicate draft ids', async () => {
    const { fetchFn, calls } = fakeLinear([
      TEAM_INFO_RESPONSE,
      {
        body: {
          errors: [{ message: 'Issue id already exists', extensions: { code: 'INPUT_ERROR' } }],
        },
      },
      {
        body: {
          data: { issue: gqlIssue({ id: 'uuid-new', identifier: 'ENG-88' }) },
        },
      },
      { body: { data: { issue: { id: 'uuid-blocker' } } } },
      { body: { data: { issueRelationCreate: { success: true } } } },
    ])
    const reservedId = crypto.randomUUID()

    const adopted = await makeSource(fetchFn).create(
      { title: 'X', body: 'y', blockedBy: ['ENG-8', 'ENG-8'] },
      { idempotencyKey: reservedId },
    )

    expect(adopted.blockedBy).toEqual(['ENG-8'])
    const relations = calls.filter((call) => call.query.includes('issueRelationCreate'))
    expect(relations).toHaveLength(1)
    expect(relations[0]?.variables).toEqual({
      issueId: 'uuid-blocker',
      relatedIssueId: 'uuid-new',
    })
  })

  test('idempotent adoption skips a recorded blocker and creates only the missing relation', async () => {
    const { fetchFn, calls } = fakeLinear([
      TEAM_INFO_RESPONSE,
      {
        body: {
          errors: [{ message: 'Issue id already exists', extensions: { code: 'INPUT_ERROR' } }],
        },
      },
      {
        body: {
          data: {
            issue: gqlIssue({
              id: 'uuid-new',
              identifier: 'ENG-88',
              inverseRelations: {
                nodes: [blocksRelation('ENG-8', 'relation-8', 'uuid-8')],
              },
            }),
          },
        },
      },
      { body: { data: { issue: { id: 'uuid-9' } } } },
      { body: { data: { issueRelationCreate: { success: true } } } },
    ])
    const reservedId = crypto.randomUUID()

    const adopted = await makeSource(fetchFn).create(
      { title: 'X', body: 'y', blockedBy: ['ENG-8', 'ENG-9'] },
      { idempotencyKey: reservedId },
    )

    expect(adopted.blockedBy).toEqual(['ENG-8', 'ENG-9'])
    expect(calls.filter((call) => call.query.includes('query ResolveIssue'))).toHaveLength(1)
    expect(calls.filter((call) => call.query.includes('issueRelationCreate'))).toHaveLength(1)
    expect(calls.at(-1)?.variables).toEqual({ issueId: 'uuid-9', relatedIssueId: 'uuid-new' })
  })

  test('failed adoption-time blocker reconciliation remains retry-safe and actionable', async () => {
    const { fetchFn } = fakeLinear([
      TEAM_INFO_RESPONSE,
      {
        body: {
          errors: [{ message: 'Issue id already exists', extensions: { code: 'INPUT_ERROR' } }],
        },
      },
      {
        body: {
          data: {
            issue: gqlIssue({
              id: 'uuid-new',
              identifier: 'ENG-88',
              inverseRelations: {
                nodes: [blocksRelation('ENG-8', 'relation-8', 'uuid-8')],
              },
            }),
          },
        },
      },
      { body: { data: { issue: { id: 'uuid-9' } } } },
      { body: { data: { issueRelationCreate: { success: false } } } },
    ])
    const reservedId = crypto.randomUUID()

    const error = await rejectionOf(
      makeSource(fetchFn).create(
        { title: 'X', body: 'y', blockedBy: ['ENG-8', 'ENG-9'] },
        { idempotencyKey: reservedId },
      ),
    )

    expect(error.message).toContain('ticket "ENG-88" already exists')
    expect(error.message).toContain('Blockers recorded: "ENG-8"')
    expect(error.message).toContain('Blockers not recorded: "ENG-9"')
    expect(error.message).toContain('Retry with the same idempotency key')
    expect(error.message).not.toContain('Do not rerun ticket creation')
  })

  test('invalid and non-v4 idempotency keys fail before issuing a Linear request', async () => {
    const { fetchFn, calls } = fakeLinear([])

    for (const idempotencyKey of ['not-a-uuid', Bun.randomUUIDv5('cluster-retry', 'dns')]) {
      await expect(
        makeSource(fetchFn).create({ title: 'X', body: 'y' }, { idempotencyKey }),
      ).rejects.toThrow('linear create: idempotency key must be a UUID v4')
    }
    expect(calls).toHaveLength(0)
  })

  test('writes naming issue links are refused before any Linear request', async () => {
    const { fetchFn, calls } = fakeLinear([])
    const source = makeSource(fetchFn)
    const links = [{ issue: 824, intent: 'closes' as const }]
    for (const write of [
      () => source.create({ title: 'X', body: 'y', issueLinks: links }),
      () => source.create({ title: 'X', body: 'y', issueLinks: [] }),
      () => source.update('ENG-42', { issueLinks: links }),
      () => source.update('ENG-42', { title: 'Renamed', issueLinks: [] }),
    ]) {
      const error = await rejectionOf(write())
      expect(error).toBeInstanceOf(TicketIssueLinksUnsupported)
      expect((error as TicketIssueLinksUnsupported).source).toBe('linear')
    }
    expect(calls).toHaveLength(0)
  })

  test('create without createState sends no stateId — the team default applies', async () => {
    const { fetchFn, calls } = fakeLinear([
      TEAM_INFO_RESPONSE,
      {
        body: {
          data: { issueCreate: { success: true, issue: gqlIssue() } },
        },
      },
    ])

    await makeSource(fetchFn).create({ title: 'X', body: 'y' })

    const input = (calls[1]!.variables as { input: Record<string, unknown> }).input
    expect(input.stateId).toBeUndefined()
    expect(input.id).toBeUndefined()
  })

  test('create with a createState the team lacks throws with the known states', async () => {
    const { fetchFn, calls } = fakeLinear([TEAM_INFO_RESPONSE])
    const source = new LinearTicketSource({
      apiKey: 'lin_api_test',
      teamKey: 'ENG',
      fetchFn,
      createState: 'Icebox',
    })

    await expect(source.create({ title: 'X', body: 'y' })).rejects.toThrow(
      /no workflow state "Icebox".*Ready, In Progress, Done/,
    )
    expect(calls).toHaveLength(1) // resolved team info, mutated nothing
  })

  test('create creates an unknown label and uses its returned id', async () => {
    const { fetchFn, calls } = fakeLinear([
      TEAM_INFO_RESPONSE,
      {
        body: {
          data: {
            issueLabelCreate: {
              success: true,
              issueLabel: { id: 'lb-urgent', name: 'urgent' },
            },
          },
        },
      },
      {
        body: {
          data: {
            issueCreate: {
              success: true,
              issue: gqlIssue({ labels: connection([{ name: 'urgent' }]) }),
            },
          },
        },
      },
    ])

    const created = await makeSource(fetchFn).create({
      title: 'X',
      body: 'y',
      labels: ['urgent'],
    })

    expect(calls).toHaveLength(3)
    expect(calls[1]?.query).toContain('$input: IssueLabelCreateInput!')
    expect(calls[1]?.variables).toEqual({
      input: { name: 'urgent', teamId: 'team-uuid' },
    })
    expect(calls[2]?.variables).toEqual({
      input: {
        teamId: 'team-uuid',
        title: 'X',
        description: 'y',
        labelIds: ['lb-urgent'],
      },
    })
    expect(created.labels).toEqual(['urgent'])
  })

  test('a failed label create adopts an exact-name winner from a concurrent writer', async () => {
    const { fetchFn, calls } = fakeLinear([
      TEAM_INFO_RESPONSE,
      {
        body: {
          errors: [{ message: 'Label name must be unique', extensions: { code: 'INPUT_ERROR' } }],
        },
      },
      {
        body: {
          data: {
            team: {
              labels: {
                nodes: [
                  { id: 'lb-near', name: 'Urgent' },
                  { id: 'lb-winner', name: 'urgent' },
                ],
              },
            },
          },
        },
      },
      {
        body: {
          data: { issueCreate: { success: true, issue: gqlIssue() } },
        },
      },
    ])

    await makeSource(fetchFn).create({ title: 'X', body: 'y', labels: ['urgent'] })

    expect(calls[2]?.query).toContain('labels(filter: { name: { eq: $name } })')
    expect(calls[2]?.variables).toEqual({ teamId: 'team-uuid', name: 'urgent' })
    expect(calls[3]?.variables).toMatchObject({ input: { labelIds: ['lb-winner'] } })
  })

  test('an unsuccessful label payload also adopts an exact-name winner', async () => {
    const { fetchFn, calls } = fakeLinear([
      TEAM_INFO_RESPONSE,
      {
        body: {
          data: { issueLabelCreate: { success: false, issueLabel: null } },
        },
      },
      {
        body: {
          data: {
            team: { labels: { nodes: [{ id: 'lb-winner', name: 'urgent' }] } },
          },
        },
      },
      {
        body: {
          data: { issueCreate: { success: true, issue: gqlIssue() } },
        },
      },
    ])

    await makeSource(fetchFn).create({ title: 'X', body: 'y', labels: ['urgent'] })

    expect(calls[3]?.variables).toMatchObject({ input: { labelIds: ['lb-winner'] } })
  })

  test('a failed label create preserves the provider error when exact lookup finds no winner', async () => {
    const { fetchFn, calls } = fakeLinear([
      TEAM_INFO_RESPONSE,
      {
        body: {
          errors: [{ message: 'label registry unavailable', extensions: { code: 'INTERNAL' } }],
        },
      },
      {
        body: {
          data: { team: { labels: { nodes: [] } } },
        },
      },
    ])

    await expect(
      makeSource(fetchFn).create({ title: 'X', body: 'y', labels: ['urgent'] }),
    ).rejects.toThrow('label registry unavailable')
    expect(calls.some((call) => call.query.includes('$input: IssueCreateInput!'))).toBe(false)
  })

  test('an HTTP error throws with status and operation context', async () => {
    const { fetchFn } = fakeLinear([{ status: 500, body: {} }])

    await expect(makeSource(fetchFn).get('ENG-42')).rejects.toThrow('linear get: HTTP 500')
  })

  test('a GraphQL errors array throws with the messages and operation context', async () => {
    const { fetchFn } = fakeLinear([
      { body: { errors: [{ message: 'rate limited' }, { message: 'try later' }] } },
    ])

    await expect(makeSource(fetchFn).listReady({})).rejects.toThrow(
      'linear listReady: GraphQL errors — rate limited; try later',
    )
  })

  test('comment on an unknown issue throws naming the ticket', async () => {
    const { fetchFn } = fakeLinear([{ body: { data: { issue: null } } }])

    await expect(makeSource(fetchFn).comment('ENG-404', 'hi')).rejects.toThrow(
      'unknown ticket "ENG-404"',
    )
  })

  // ── Dependencies (§13) ─────────────────────────────────────────────────────

  test('toTicket maps inverse blocks-relations to blockedBy, ignoring other types', async () => {
    const { fetchFn } = fakeLinear([
      {
        body: {
          data: {
            issue: gqlIssue({
              inverseRelations: {
                nodes: [
                  blocksRelation('ENG-8'),
                  { type: 'related', issue: { identifier: 'ENG-77' } },
                  { type: 'duplicate', issue: { identifier: 'ENG-78' } },
                  blocksRelation('ENG-9'),
                ],
                pageInfo: { hasNextPage: false, endCursor: null },
              },
            }),
          },
        },
      },
    ])

    const ticket = await makeSource(fetchFn).get('ENG-42')

    expect(ticket?.blockedBy).toEqual(['ENG-8', 'ENG-9'])
  })

  test('an issue with no relations reports no blockedBy at all', async () => {
    const { fetchFn } = fakeLinear([{ body: { data: { issue: gqlIssue() } } }])

    const ticket = await makeSource(fetchFn).get('ENG-42')

    expect(ticket?.blockedBy).toBeUndefined()
  })

  /**
   * The direction guard. Linear's `blocks` relation reads "issueId blocks
   * relatedIssueId", so recording "the new issue is blocked by ENG-8" means
   * issueId = ENG-8's uuid and relatedIssueId = the NEW issue's uuid.
   * Transposing these records the exact inverse relationship — and no other
   * test in this file would notice.
   */
  test("create with blockedBy sends Linear's bare blocks enum with the BLOCKER as issueId", async () => {
    const { fetchFn, calls } = fakeLinear([
      TEAM_INFO_RESPONSE,
      {
        body: {
          data: {
            issueCreate: { success: true, issue: gqlIssue({ id: 'uuid-new' }) },
          },
        },
      },
      { body: { data: { issue: { id: 'uuid-blocker-8' } } } }, // resolve ENG-8
      { body: { data: { issueRelationCreate: { success: true } } } },
    ])

    const created = await makeSource(fetchFn).create({
      title: 'X',
      body: 'y',
      blockedBy: ['ENG-8'],
    })

    expect(calls).toHaveLength(4)
    expect(calls[2]?.variables).toEqual({ id: 'ENG-8' })
    expect(calls[3]?.query).toContain('issueRelationCreate')
    expect(calls[3]?.query).toContain('type: blocks')
    expect(calls[3]?.query).not.toContain('type: "blocks"')
    expect(calls[3]?.variables).toEqual({
      issueId: 'uuid-blocker-8', // the blocker blocks…
      relatedIssueId: 'uuid-new', // …the newly created issue
    })
    expect(created.blockedBy).toEqual(['ENG-8'])
  })

  test('create with several blockers records correctly shaped relations in order', async () => {
    const { fetchFn, calls } = fakeLinear([
      TEAM_INFO_RESPONSE,
      {
        body: {
          data: {
            issueCreate: { success: true, issue: gqlIssue({ id: 'uuid-new' }) },
          },
        },
      },
      { body: { data: { issue: { id: 'uuid-8' } } } },
      { body: { data: { issueRelationCreate: { success: true } } } },
      { body: { data: { issue: { id: 'uuid-9' } } } },
      { body: { data: { issueRelationCreate: { success: true } } } },
    ])

    const created = await makeSource(fetchFn).create({
      title: 'X',
      body: 'y',
      blockedBy: ['ENG-8', 'ENG-9'],
    })

    const relationCalls = calls.filter((call) => call.query.includes('issueRelationCreate'))
    expect(relationCalls.map((call) => call.variables)).toEqual([
      { issueId: 'uuid-8', relatedIssueId: 'uuid-new' },
      { issueId: 'uuid-9', relatedIssueId: 'uuid-new' },
    ])
    expect(
      relationCalls.every(
        (call) => call.query.includes('type: blocks') && !call.query.includes('type: "blocks"'),
      ),
    ).toBe(true)
    expect(created.blockedBy).toEqual(['ENG-8', 'ENG-9'])
  })

  test('a success: false relation reports the ticket that already exists', async () => {
    const { fetchFn } = fakeLinear([
      TEAM_INFO_RESPONSE,
      {
        body: {
          data: {
            issueCreate: { success: true, issue: gqlIssue({ id: 'uuid-new' }) },
          },
        },
      },
      { body: { data: { issue: { id: 'uuid-8' } } } },
      { body: { data: { issueRelationCreate: { success: false } } } },
    ])

    const error = await rejectionOf(
      makeSource(fetchFn).create({ title: 'X', body: 'y', blockedBy: ['ENG-8'] }),
    )

    expect(error.message).toContain('ticket "ENG-42" was created')
    expect(error.message).toContain('https://linear.app/acme/issue/ENG-42')
    expect(error.message).toContain('its blockers were not all recorded')
    expect(error.message).toContain('Blockers recorded: none')
    expect(error.message).toContain('Blockers not recorded: "ENG-8"')
    expect(error.message).toContain('Do not rerun ticket creation')
    expect(error.message).toContain('repair the blockers on the existing ticket')
    expect(error.message).toContain('issueRelationCreate failed')
    expect((error.cause as Error).message).toContain('issueRelationCreate failed')
  })

  test('a relation HTTP failure retains its cause inside partial-create guidance', async () => {
    const { fetchFn } = fakeLinear([
      TEAM_INFO_RESPONSE,
      {
        body: {
          data: {
            issueCreate: { success: true, issue: gqlIssue({ id: 'uuid-new' }) },
          },
        },
      },
      { body: { data: { issue: { id: 'uuid-8' } } } },
      { status: 400, body: {} },
    ])

    const error = await rejectionOf(
      makeSource(fetchFn).create({ title: 'X', body: 'y', blockedBy: ['ENG-8'] }),
    )

    expect(error.message).toContain('ticket "ENG-42" was created')
    expect(error.message).toContain('https://linear.app/acme/issue/ENG-42')
    expect(error.message).toContain('Blockers not recorded: "ENG-8"')
    expect(error.message).toContain('Underlying failure: linear create: HTTP 400')
    expect((error.cause as Error).message).toBe('linear create: HTTP 400')
  })

  test('a later relation failure distinguishes recorded from unrecorded blockers', async () => {
    const { fetchFn, calls } = fakeLinear([
      TEAM_INFO_RESPONSE,
      {
        body: {
          data: {
            issueCreate: { success: true, issue: gqlIssue({ id: 'uuid-new' }) },
          },
        },
      },
      { body: { data: { issue: { id: 'uuid-8' } } } },
      { body: { data: { issueRelationCreate: { success: true } } } },
      { body: { data: { issue: { id: 'uuid-9' } } } },
      { body: { errors: [{ message: 'relation denied' }] } },
    ])

    const error = await rejectionOf(
      makeSource(fetchFn).create({
        title: 'X',
        body: 'y',
        blockedBy: ['ENG-8', 'ENG-9', 'ENG-10'],
      }),
    )

    expect(calls).toHaveLength(6) // stop on ENG-9; ENG-10 was never attempted
    expect(error.message).toContain('Blockers recorded: "ENG-8"')
    expect(error.message).toContain('Blockers not recorded: "ENG-9", "ENG-10"')
    expect(error.message).toContain('relation denied')
  })

  test('a missing created UUID still reports the created ticket and every blocker', async () => {
    const { fetchFn, calls } = fakeLinear([
      TEAM_INFO_RESPONSE,
      {
        body: {
          data: {
            issueCreate: { success: true, issue: gqlIssue({ id: undefined }) },
          },
        },
      },
    ])

    const error = await rejectionOf(
      makeSource(fetchFn).create({
        title: 'X',
        body: 'y',
        blockedBy: ['ENG-8', 'ENG-9'],
      }),
    )

    expect(calls).toHaveLength(2)
    expect(error.message).toContain('ticket "ENG-42" was created')
    expect(error.message).toContain('Blockers recorded: none')
    expect(error.message).toContain('Blockers not recorded: "ENG-8", "ENG-9"')
    expect(error.message).toContain('issueCreate returned no id')
  })

  test('a blocker resolution failure reports the ticket created before it failed', async () => {
    const { fetchFn } = fakeLinear([
      TEAM_INFO_RESPONSE,
      {
        body: {
          data: {
            issueCreate: { success: true, issue: gqlIssue({ id: 'uuid-new' }) },
          },
        },
      },
      { body: { data: { issue: null } } },
    ])

    const error = await rejectionOf(
      makeSource(fetchFn).create({
        title: 'X',
        body: 'y',
        blockedBy: ['ENG-404'],
      }),
    )

    expect(error.message).toContain('ticket "ENG-42" was created')
    expect(error.message).toContain('Blockers not recorded: "ENG-404"')
    expect(error.message).toContain('unknown ticket "ENG-404"')
  })

  test('dependencyStates maps Linear state types to resolution, failing closed', async () => {
    const types: Array<[string, boolean]> = [
      ['completed', true],
      ['canceled', true],
      ['started', false],
      ['unstarted', false],
      ['backlog', false],
      ['someFutureType', false], // unrecognized fails CLOSED
    ]
    const { fetchFn } = fakeLinear(
      types.map(([type]) => ({
        body: { data: { issue: gqlIssue({ state: { name: type, type } }) } },
      })),
    )

    const states = await makeSource(fetchFn).dependencyStates(types.map(([type]) => type))

    expect(states.map((s) => [s.id, s.resolved])).toEqual(
      types.map(([type, resolved]) => [type, resolved]),
    )
    expect(states.every((s) => s.exists)).toBe(true)
  })

  /**
   * The shape below is copied from a LIVE Linear response, not guessed: an
   * unknown identifier comes back HTTP 200 with a GraphQL `errors` array
   * (`Entity not found: Issue`, extensions.code INPUT_ERROR) and `data: null`
   * — NOT the `{issue: null}` the query's shape implies. Before checking
   * against the real API, this adapter turned a typo'd blocker into a thrown
   * dependency check instead of an actionable "does not exist" diagnostic.
   */
  const ENTITY_NOT_FOUND = {
    body: {
      data: null,
      errors: [
        {
          message: 'Entity not found: Issue',
          path: ['issue'],
          extensions: {
            type: 'invalid input',
            code: 'INPUT_ERROR',
            userPresentableMessage: 'Could not find referenced Issue.',
          },
        },
      ],
    },
  }

  test('get maps the live "Entity not found" response to null', async () => {
    const { fetchFn } = fakeLinear([ENTITY_NOT_FOUND])

    expect(await makeSource(fetchFn).get('AUT-99999')).toBeNull()
  })

  test('get does not hide a mixed not-found and provider failure', async () => {
    const { fetchFn } = fakeLinear([
      {
        body: {
          data: null,
          errors: [
            ...ENTITY_NOT_FOUND.body.errors,
            { message: 'rate limited', extensions: { code: 'RATELIMITED' } },
          ],
        },
      },
    ])

    await expect(makeSource(fetchFn).get('AUT-99999')).rejects.toThrow('rate limited')
  })

  test('dependencyStates maps a live "Entity not found" error to exists: false', async () => {
    const { fetchFn } = fakeLinear([ENTITY_NOT_FOUND])

    expect(await makeSource(fetchFn).dependencyStates(['legacy-lookup'])).toEqual([
      { id: 'legacy-lookup', exists: false, resolved: false, blockedBy: [] },
    ])
  })

  test('a not-found for one blocker does not stop the rest from resolving', async () => {
    const { fetchFn } = fakeLinear([
      {
        body: {
          data: { issues: connection([gqlIssue({ state: { name: 'Done', type: 'completed' } })]) },
        },
      },
      ENTITY_NOT_FOUND,
    ])

    const states = await makeSource(fetchFn).dependencyStates(['legacy-lookup', 'ENG-42'])

    expect(states.map((s) => [s.id, s.exists, s.resolved])).toEqual([
      ['legacy-lookup', false, false],
      ['ENG-42', true, true],
    ])
  })

  /** The discrimination that matters: a real outage must NOT read as "the
   * ticket does not exist" — that would dispatch on a false diagnostic. */
  test('dependencyStates rethrows a non-not-found GraphQL error rather than reporting absence', async () => {
    const { fetchFn } = fakeLinear([
      {
        body: {
          errors: [{ message: 'rate limited', extensions: { code: 'RATELIMITED' } }],
        },
      },
    ])

    await expect(makeSource(fetchFn).dependencyStates(['ENG-42'])).rejects.toThrow('rate limited')
  })

  test('a mixed error set (not-found + rate limit) is a failure, not an absence', async () => {
    const { fetchFn } = fakeLinear([
      {
        body: {
          errors: [
            {
              message: 'Entity not found: Issue',
              extensions: { code: 'INPUT_ERROR' },
            },
            { message: 'rate limited', extensions: { code: 'RATELIMITED' } },
          ],
        },
      },
    ])

    await expect(makeSource(fetchFn).dependencyStates(['ENG-42'])).rejects.toThrow('rate limited')
  })

  test('an unknown blocker on create keeps adapter prose inside created-ticket context', async () => {
    const { fetchFn } = fakeLinear([
      TEAM_INFO_RESPONSE,
      {
        body: {
          data: {
            issueCreate: { success: true, issue: gqlIssue({ id: 'uuid-new' }) },
          },
        },
      },
      ENTITY_NOT_FOUND,
    ])

    const error = await rejectionOf(
      makeSource(fetchFn).create({
        title: 'X',
        body: 'y',
        blockedBy: ['ENG-404'],
      }),
    )

    expect(error.message).toContain('ticket "ENG-42" was created')
    expect(error.message).toContain('linear create: unknown ticket "ENG-404"')
    expect(error.message).not.toContain('Entity not found: Issue')
  })

  test('dependencyStates reports a missing issue in request order', async () => {
    const { fetchFn } = fakeLinear([
      {
        body: {
          data: {
            issues: connection([
              gqlIssue({
                state: { type: 'completed' },
                inverseRelations: connection([blocksRelation('ENG-1')]),
              }),
            ]),
          },
        },
      },
    ])
    expect(await makeSource(fetchFn).dependencyStates(['ENG-404', 'ENG-42'])).toEqual([
      { id: 'ENG-404', exists: false, resolved: false, blockedBy: [] },
      { id: 'ENG-42', exists: true, resolved: true, blockedBy: ['ENG-1'] },
    ])
  })

  test('dependencyStates re-reads workflow state every call', async () => {
    const { fetchFn } = fakeLinear(
      ['unstarted', 'completed'].map((type) => ({
        body: { data: { issues: connection([gqlIssue({ state: { type } })]) } },
      })),
    )
    const source = makeSource(fetchFn)
    expect((await source.dependencyStates(['ENG-42']))[0]?.resolved).toBe(false)
    expect((await source.dependencyStates(['ENG-42']))[0]?.resolved).toBe(true)
  })

  // ── Post-create grooming writes ───────────────────────────────────────────

  test('detail issue selections request paginated inverse relations and relation ids', async () => {
    const { fetchFn, calls } = fakeLinear([{ body: { data: { issue: gqlIssue() } } }])

    await makeSource(fetchFn).get('ENG-42')

    expect(calls[0]?.query).toContain('inverseRelations(first: 100)')
    expect(calls[0]?.query).toContain('nodes { id type issue { id identifier state { type } } }')
  })

  test('update maps a missing target to an id-specific error before mutation', async () => {
    const { fetchFn, calls } = fakeLinear([ENTITY_NOT_FOUND])

    await expect(makeSource(fetchFn).update('ENG-404', { title: 'Renamed' })).rejects.toThrow(
      'unknown ticket "ENG-404"',
    )
    expect(calls).toHaveLength(1)
  })

  test('update sends one exact partial IssueUpdateInput and never state or assignee', async () => {
    const { fetchFn, calls } = fakeLinear([
      { body: { data: { issue: gqlIssue() } } },
      TEAM_INFO_RESPONSE,
      { body: { data: { issueUpdate: { success: true } } } },
    ])

    await makeSource(fetchFn).update('ENG-42', {
      title: 'Renamed',
      body: '# Replacement spec',
      labels: ['bug'],
    })

    expect(calls).toHaveLength(3)
    expect(calls[2]?.query).toContain('$input: IssueUpdateInput!')
    expect(calls[2]?.variables).toEqual({
      id: 'uuid-42',
      input: {
        title: 'Renamed',
        description: '# Replacement spec',
        labelIds: ['lb-bug'],
      },
    })
    expect(JSON.stringify(calls[2]?.variables)).not.toContain('stateId')
    expect(JSON.stringify(calls[2]?.variables)).not.toContain('assignee')
  })

  test('a body-only update does not query team metadata or send unnamed fields', async () => {
    const { fetchFn, calls } = fakeLinear([
      { body: { data: { issue: gqlIssue() } } },
      { body: { data: { issueUpdate: { success: true } } } },
    ])

    await makeSource(fetchFn).update('ENG-42', { body: 'New body' })

    expect(calls).toHaveLength(2)
    expect(calls[1]?.variables).toEqual({
      id: 'uuid-42',
      input: { description: 'New body' },
    })
  })

  test('an explicit empty label replacement clears without a team lookup', async () => {
    const { fetchFn, calls } = fakeLinear([
      { body: { data: { issue: gqlIssue() } } },
      { body: { data: { issueUpdate: { success: true } } } },
    ])

    await makeSource(fetchFn).update('ENG-42', { labels: [] })

    expect(calls).toHaveLength(2)
    expect(calls[1]?.variables).toEqual({
      id: 'uuid-42',
      input: { labelIds: [] },
    })
  })

  test('update creates an unknown label and uses its returned id', async () => {
    const { fetchFn, calls } = fakeLinear([
      { body: { data: { issue: gqlIssue() } } },
      TEAM_INFO_RESPONSE,
      {
        body: {
          data: {
            issueLabelCreate: {
              success: true,
              issueLabel: { id: 'lb-urgent', name: 'urgent' },
            },
          },
        },
      },
      { body: { data: { issueUpdate: { success: true } } } },
    ])

    await makeSource(fetchFn).update('ENG-42', { labels: ['urgent'] })

    expect(calls).toHaveLength(4)
    expect(calls[2]?.variables).toEqual({
      input: { name: 'urgent', teamId: 'team-uuid' },
    })
    expect(calls[3]?.variables).toEqual({
      id: 'uuid-42',
      input: { labelIds: ['lb-urgent'] },
    })
  })

  test('concurrent unknown-label updates share one same-instance label create', async () => {
    const calls: RecordedCall[] = []
    let labelCreates = 0
    const fetchFn: LinearFetch = async (url, init) => {
      const parsed = JSON.parse(init.body) as {
        query: string
        variables: Record<string, unknown>
      }
      calls.push({ url, headers: init.headers, ...parsed })
      let data: unknown
      if (parsed.query.includes('query GetIssue')) {
        const id = String(parsed.variables.id)
        data = { issue: gqlIssue({ id: `uuid-${id}`, identifier: id }) }
      } else if (parsed.query.includes('query ResolveIssue')) {
        const id = String(parsed.variables.id)
        data = { issue: { id: `uuid-${id}` } }
      } else if (parsed.query.includes('query TeamInfo')) {
        data = TEAM_INFO_RESPONSE.body.data
      } else if (parsed.query.includes('mutation CreateIssueLabel')) {
        labelCreates += 1
        await Promise.resolve()
        data = {
          issueLabelCreate: {
            success: true,
            issueLabel: { id: 'lb-shared', name: 'shared-fresh' },
          },
        }
      } else if (parsed.query.includes('mutation UpdateIssue')) {
        data = { issueUpdate: { success: true } }
      } else {
        throw new Error(`unexpected Linear operation: ${parsed.query}`)
      }
      return { ok: true, status: 200, json: async () => ({ data }) }
    }
    const source = makeSource(fetchFn)

    await Promise.all([
      source.update('ENG-41', { labels: ['shared-fresh'] }),
      source.update('ENG-42', { labels: ['shared-fresh'] }),
    ])

    expect(labelCreates).toBe(1)
    const updates = calls.filter((call) => call.query.includes('mutation UpdateIssue'))
    expect(updates).toHaveLength(2)
    expect(updates.map((call) => call.variables)).toEqual([
      { id: 'uuid-ENG-41', input: { labelIds: ['lb-shared'] } },
      { id: 'uuid-ENG-42', input: { labelIds: ['lb-shared'] } },
    ])
  })

  test('addBlocker creates a native blocks relation in the correct direction', async () => {
    const { fetchFn, calls } = fakeLinear([
      {
        body: {
          data: { issue: gqlIssue({ id: 'uuid-target', identifier: 'ENG-42' }) },
        },
      },
      { body: { data: { issue: { id: 'uuid-blocker' } } } },
      { body: { data: { issueRelationCreate: { success: true } } } },
    ])

    await makeSource(fetchFn).addBlocker('ENG-42', 'ENG-8')

    expect(calls).toHaveLength(3)
    expect(calls[0]?.query).toContain('inverseRelations(first: 250)')
    expect(calls[2]?.query).toContain('type: blocks')
    expect(calls[2]?.variables).toEqual({
      issueId: 'uuid-blocker',
      relatedIssueId: 'uuid-target',
    })
  })

  test('addBlocker retries return without resolving or recreating an existing relation', async () => {
    const { fetchFn, calls } = fakeLinear([
      {
        body: {
          data: {
            issue: gqlIssue({
              id: 'uuid-target',
              inverseRelations: {
                nodes: [blocksRelation('ENG-8', 'relation-8', 'uuid-blocker')],
              },
            }),
          },
        },
      },
    ])

    await makeSource(fetchFn).addBlocker('ENG-42', 'ENG-8')

    expect(calls).toHaveLength(1)
    expect(calls.some((call) => call.query.includes('issueRelationCreate'))).toBe(false)
  })

  test('addBlocker maps a missing blocker to an id-specific error before mutation', async () => {
    const { fetchFn, calls } = fakeLinear([
      { body: { data: { issue: gqlIssue({ id: 'uuid-target' }) } } },
      ENTITY_NOT_FOUND,
    ])

    await expect(makeSource(fetchFn).addBlocker('ENG-42', 'ENG-404')).rejects.toThrow(
      'unknown ticket "ENG-404"',
    )
    expect(calls).toHaveLength(2)
    expect(calls.some((call) => call.query.includes('issueRelationCreate'))).toBe(false)
  })

  test('addBlocker rejects direct and UUID-alias self-blocks', async () => {
    const direct = fakeLinear([{ body: { data: { issue: gqlIssue({ id: 'uuid-target' }) } } }])
    await expect(makeSource(direct.fetchFn).addBlocker('ENG-42', 'ENG-42')).rejects.toThrow(
      'ENG-42',
    )
    expect(direct.calls).toHaveLength(1)

    const alias = fakeLinear([
      { body: { data: { issue: gqlIssue({ id: 'uuid-target' }) } } },
      { body: { data: { issue: { id: 'uuid-target' } } } },
    ])
    await expect(makeSource(alias.fetchFn).addBlocker('ENG-42', 'alias-for-42')).rejects.toThrow(
      'ENG-42',
    )
    expect(alias.calls).toHaveLength(2)
  })

  test('removeBlocker deletes every matching native relation id', async () => {
    const { fetchFn, calls } = fakeLinear([
      {
        body: {
          data: {
            issue: gqlIssue({
              id: 'uuid-target',
              inverseRelations: {
                nodes: [
                  blocksRelation('ENG-8', 'relation-a', 'uuid-blocker'),
                  blocksRelation('ENG-8', 'relation-b', 'uuid-blocker'),
                  blocksRelation('ENG-9', 'relation-c', 'uuid-other'),
                ],
              },
            }),
          },
        },
      },
      { body: { data: { issueRelationDelete: { success: true } } } },
      { body: { data: { issueRelationDelete: { success: true } } } },
    ])

    await makeSource(fetchFn).removeBlocker('ENG-42', 'ENG-8')

    expect(calls.slice(1).map((call) => call.variables)).toEqual([
      { id: 'relation-a' },
      { id: 'relation-b' },
    ])
    expect(calls.slice(1).every((call) => call.query.includes('issueRelationDelete'))).toBe(true)
  })

  test('removeBlocker is a no-op when the relation or blocker issue is absent', async () => {
    const { fetchFn, calls } = fakeLinear([
      { body: { data: { issue: gqlIssue({ id: 'uuid-target' }) } } },
    ])

    await makeSource(fetchFn).removeBlocker('ENG-42', 'ENG-404')

    expect(calls).toHaveLength(1)
  })

  test('new writes map an unknown target to operation-specific errors', async () => {
    for (const operation of ['add', 'remove'] as const) {
      const { fetchFn, calls } = fakeLinear([ENTITY_NOT_FOUND])
      const source = makeSource(fetchFn)
      const promise =
        operation === 'add'
          ? source.addBlocker('ENG-404', 'ENG-8')
          : source.removeBlocker('ENG-404', 'ENG-8')
      await expect(promise).rejects.toThrow('unknown ticket "ENG-404"')
      expect(calls).toHaveLength(1)
    }
  })
})

describe('Linear rate limiting', () => {
  const start = 1_800_000_000_000
  const limited = { errors: [{ message: 'Budget exhausted', extensions: { code: 'RATELIMITED' } }] }

  test('cooldown suppresses reads and mutations and resumes exactly at reset', async () => {
    let now = start
    const resetAt = start + 120_000
    const fake = fakeLinear([
      { status: 400, body: limited, headers: { 'X-RateLimit-Requests-Reset': String(resetAt) } },
      { body: { data: { issue: gqlIssue() } } },
      { body: limited, headers: { 'x-ratelimit-requests-reset': String(resetAt + 120_000) } },
    ])
    const source = new LinearTicketSource({
      apiKey: 'test',
      teamKey: 'ENG',
      fetchFn: fake.fetchFn,
      now: () => now,
    })
    const error = await rejectionOf(source.get('ENG-42'))
    expect(error).toBeInstanceOf(TicketSourceRateLimitError)
    expect(error).toMatchObject({ source: 'linear', resetAt })
    expect(error.message).toContain(new Date(resetAt).toISOString())
    expect(await rejectionOf(source.dependencyStates(['ENG-42']))).toBe(error)
    expect(await rejectionOf(source.comment('ENG-42', 'test'))).toBe(error)
    now = resetAt - 1
    expect(await rejectionOf(source.get('ENG-42'))).toBe(error)
    expect(fake.calls).toHaveLength(1)
    now = resetAt
    expect(await source.get('ENG-42')).not.toBeNull()
    expect(await rejectionOf(source.get('ENG-42'))).toMatchObject({ resetAt: resetAt + 120_000 })
    expect(fake.calls).toHaveLength(3)
  })

  for (const header of [
    undefined,
    'invalid',
    'Infinity',
    '0',
    String(start - 1),
    '8640000000000001',
  ]) {
    test(`unusable reset ${header} uses a 60-second fallback`, async () => {
      const fake = fakeLinear([
        {
          status: 400,
          body: limited,
          headers: header ? { 'x-ratelimit-requests-reset': header } : {},
        },
      ])
      const source = new LinearTicketSource({
        apiKey: 'test',
        teamKey: 'ENG',
        fetchFn: fake.fetchFn,
        now: () => start,
      })
      expect(await rejectionOf(source.get('ENG-42'))).toMatchObject({ resetAt: start + 60_000 })
      expect(await rejectionOf(source.get('ENG-42'))).toBeInstanceOf(TicketSourceRateLimitError)
      expect(fake.calls).toHaveLength(1)
    })
  }

  test('HTTP-200 mixed errors prioritize rate limiting over missing issues', async () => {
    const fake = fakeLinear([
      {
        body: {
          errors: [
            { message: 'Entity not found: Issue', extensions: { code: 'INPUT_ERROR' } },
            ...limited.errors,
          ],
        },
      },
    ])
    expect(await rejectionOf(makeSource(fake.fetchFn).get('ENG-42'))).toBeInstanceOf(
      TicketSourceRateLimitError,
    )
  })

  test('ordinary non-2xx GraphQL errors include code, message and status', async () => {
    const fake = fakeLinear([
      {
        status: 400,
        body: { errors: [{ message: 'Bad query', extensions: { code: 'INPUT_ERROR' } }] },
      },
    ])
    expect((await rejectionOf(makeSource(fake.fetchFn).get('ENG-42'))).message).toContain(
      'HTTP 400: GraphQL errors — INPUT_ERROR: Bad query',
    )
  })

  test('non-JSON and data-only HTTP failures retain HTTP status', async () => {
    const source = makeSource(async () => ({
      ok: false,
      status: 502,
      json: async () => {
        throw new SyntaxError('not JSON')
      },
    }))
    expect((await rejectionOf(source.get('ENG-42'))).message).toBe('linear get: HTTP 502')
    const fake = fakeLinear([{ status: 400, body: { data: { issue: gqlIssue() } } }])
    expect((await rejectionOf(makeSource(fake.fetchFn).get('ENG-42'))).message).toBe(
      'linear get: HTTP 400',
    )
  })

  test('successful zero-quota responses and independent instances remain callable', async () => {
    const fake = fakeLinear([
      { body: limited },
      { body: { data: { issue: gqlIssue() } }, headers: { 'x-ratelimit-requests-remaining': '0' } },
      { body: { data: { issue: gqlIssue() } } },
    ])
    await rejectionOf(makeSource(fake.fetchFn).get('ENG-42'))
    const other = makeSource(fake.fetchFn)
    await other.get('ENG-42')
    await other.get('ENG-42')
    expect(fake.calls).toHaveLength(3)
  })

  test('an older in-flight success does not clear a newer active limit', async () => {
    let complete!: (value: { ok: boolean; status: number; json(): Promise<unknown> }) => void
    let calls = 0
    const source = makeSource(async () => {
      calls += 1
      if (calls === 1)
        return new Promise((resolve) => {
          complete = resolve
        })
      return { ok: false, status: 400, json: async () => limited }
    })
    const older = source.get('ENG-42')
    const error = await rejectionOf(source.get('ENG-42'))
    complete({ ok: true, status: 200, json: async () => ({ data: { issue: gqlIssue() } }) })
    await older
    expect(await rejectionOf(source.get('ENG-42'))).toBe(error)
    expect(calls).toBe(2)
  })
})

test('listing carries native completion without additional requests', async () => {
  const states = [
    { name: 'Shipped', type: 'completed' },
    { name: 'Dropped', type: 'canceled' },
    { name: 'Working', type: 'started' },
    null,
    { name: 'Unfamiliar', type: 'future-type' },
  ]
  const { fetchFn, calls } = fakeLinear([
    {
      body: {
        data: {
          issues: {
            nodes: states.map((state) => gqlIssue({ state })),
            pageInfo: { hasNextPage: false, endCursor: null },
          },
        },
      },
    },
  ])
  const listing = await makeSource(fetchFn).listReady({ state: 'Anything' })
  expect(listing.tickets.map((ticket) => ticket.resolved)).toEqual([
    true,
    true,
    false,
    false,
    false,
  ])
  expect(calls).toHaveLength(1)
  expect(calls[0]?.query).toMatch(/state\s*\{\s*name\s+type\s*\}/)
})

function response(
  issues: ReturnType<typeof gqlIssue>[],
  more = false,
  cursor: string | null = null,
) {
  return { body: { data: { issues: connection(issues, more, cursor) } } }
}

describe('Linear collection pagination', () => {
  test('25 identifiers are batched, reordered, deduplicated and missing siblings survive', async () => {
    const ids = Array.from({ length: 25 }, (_, i) => `ENG-${i + 1}`)
    const { fetchFn, calls } = fakeLinear([
      response(
        ids
          .slice(1)
          .reverse()
          .map((identifier) => gqlIssue({ identifier })),
      ),
    ])
    const states = await makeSource(fetchFn).dependencyStates([...ids, ids[1]!])
    expect(states.map((s) => s.id)).toEqual([...ids, ids[1]!])
    expect(states[0]?.exists).toBe(false)
    expect(states.slice(1).every((s) => s.exists)).toBe(true)
    expect(calls).toHaveLength(1)
    expect(calls[0]?.variables).toEqual({
      filter: {
        team: { key: { eq: 'ENG' } },
        number: { in: Array.from({ length: 25 }, (_, i) => i + 1) },
      },
      first: 25,
      after: null,
    })
    expect(calls[0]?.query).toContain('includeArchived: true')
    expect(calls[0]?.query).toContain('inverseRelations(first: 100)')
    expect(calls[0]?.query).not.toMatch(/description|labels|title|url/)
  })

  test('team filters keep overlapping numbers separate and page cursors local', async () => {
    const { fetchFn, calls } = fakeLinear([
      response([gqlIssue({ identifier: 'TEAM-X-1' })], true, 'a'),
      response([gqlIssue({ identifier: 'TEAM-X-2' })]),
      response([gqlIssue({ identifier: 'ENG-1' })]),
    ])
    // Request group order follows first occurrence, independent of result order.
    const source = makeSource(fetchFn)
    const result = await source.dependencyStates(['TEAM-X-2', 'TEAM-X-1', 'ENG-1'])
    expect(result.every((s) => s.exists)).toBe(true)
    expect(calls).toHaveLength(3)
    expect(calls[0]?.variables.filter).toEqual({
      team: { key: { eq: 'TEAM-X' } },
      number: { in: [2, 1] },
    })
    expect(calls[1]?.variables).toEqual({ ...calls[0]!.variables, after: 'a' })
    expect(calls[2]?.variables.filter).toEqual({
      team: { key: { eq: 'ENG' } },
      number: { in: [1] },
    })
  })

  test('UUID group and fallback preserve aliases, with no request for empty inputs', async () => {
    const uuid = '12345678-1234-4123-8123-123456789abc'
    const { fetchFn, calls } = fakeLinear([
      response([gqlIssue()]),
      response([gqlIssue({ id: uuid })]),
      { body: { data: { issue: gqlIssue() } } },
    ])
    const source = makeSource(fetchFn)
    expect(await source.dependencyStates([])).toEqual([])
    expect(calls).toHaveLength(0)
    const ids = ['ENG-42', uuid.toUpperCase(), 'legacy']
    expect((await source.dependencyStates(ids)).map((s) => [s.id, s.exists])).toEqual(
      ids.map((id) => [id, true]),
    )
    expect(calls[1]?.variables.filter).toEqual({ id: { in: [uuid] } })
    expect(calls[2]?.query).not.toMatch(/description|labels|title|url/)
  })

  test.each([null, 'same'])('outer pagination rejects invalid cursor %s', async (cursor) => {
    const { fetchFn } = fakeLinear([response([], true, 'same'), response([], true, cursor)])
    await expect(makeSource(fetchFn).dependencyStates(['ENG-1'])).rejects.toThrow('cursor')
  })

  test('dependency relation continuations batch distinct cursors and retain 250 relations', async () => {
    const relations = (start: number, count: number) =>
      Array.from({ length: count }, (_, i) => blocksRelation(`ENG-${start + i}`))
    const { fetchFn, calls } = fakeLinear([
      response([
        gqlIssue({
          identifier: 'ENG-1',
          id: 'uuid-1',
          inverseRelations: connection(relations(100, 100), true, 'a'),
        }),
        gqlIssue({
          identifier: 'ENG-2',
          id: 'uuid-2',
          inverseRelations: connection([], true, 'b'),
        }),
      ]),
      {
        body: {
          data: {
            r0: { inverseRelations: connection(relations(200, 100), true, 'aa') },
            r1: { inverseRelations: connection([blocksRelation('ENG-9')]) },
          },
        },
      },
      { body: { data: { r0: { inverseRelations: connection(relations(300, 50), true, 'aaa') } } } },
    ])
    const result = await makeSource(fetchFn).dependencyStates(['ENG-1', 'ENG-2'])
    expect(result[0]?.blockedBy).toHaveLength(250)
    expect(result[1]?.blockedBy).toEqual(['ENG-9'])
    expect(calls[1]?.variables).toEqual({
      id0: 'uuid-1',
      first0: 100,
      after0: 'a',
      id1: 'uuid-2',
      first1: 100,
      after1: 'b',
    })
    expect(calls[2]?.variables.first0).toBe(50)
    expect(calls[1]?.query).not.toMatch(/description|labels/)
  })

  test('ready listing returns over 50 issues with unchanged criteria and complete hints', async () => {
    const pages = Array.from({ length: 6 }, (_, page) =>
      response(
        Array.from({ length: 10 }, (_, i) => gqlIssue({ identifier: `ENG-${page * 10 + i + 1}` })),
        page < 5,
        `${page}`,
      ),
    )
    const { fetchFn, calls } = fakeLinear(pages)
    const listing = await makeSource(fetchFn).listReady({ state: 'Ready', labels: ['go'] })
    expect(listing.tickets).toHaveLength(60)
    expect(listing.tickets[59]?.ref.id).toBe('ENG-60')
    expect(listing.tickets[59]?.blockersResolved).toBe(true)
    for (const call of calls) {
      expect(call.variables.filter).toEqual(calls[0]!.variables.filter)
      expect(call.variables.first).toBe(10)
      expect(call.query).toContain('labels(first: 50)')
      expect(call.query).toContain('inverseRelations(first: 100)')
    }
  })

  test.each(['completed', 'canceled', 'started', 'future', null])(
    'ready hint interprets blocker state %s',
    async (type) => {
      const relation = {
        ...blocksRelation('ENG-1'),
        issue: { identifier: 'ENG-1', state: type ? { type } : null },
      }
      const { fetchFn } = fakeLinear([
        response([
          gqlIssue({ inverseRelations: connection([relation, { type: 'related', issue: null }]) }),
        ]),
      ])
      expect((await makeSource(fetchFn).listReady({})).tickets[0]?.blockersResolved).toBe(
        type === 'completed' || type === 'canceled',
      )
    },
  )

  test.each([null, { identifier: '', state: { type: 'completed' } }])(
    'unidentifiable blockers cannot produce a true hint',
    async (issue) => {
      const { fetchFn } = fakeLinear([
        response([gqlIssue({ inverseRelations: connection([{ type: 'blocks', issue }]) })]),
      ])
      expect((await makeSource(fetchFn).listReady({})).tickets[0]?.blockersResolved).toBe(false)
    },
  )

  test.each(['completed', 'started'])(
    'listing exhausts relations beyond 250: final blocker %s',
    async (type) => {
      const relations = (offset: number) =>
        Array.from({ length: 100 }, (_, i) => ({
          type: 'blocks',
          issue: { identifier: `ENG-${offset + i}`, state: { type: 'completed' } },
        }))
      const { fetchFn, calls } = fakeLinear([
        response([gqlIssue({ inverseRelations: connection(relations(100), true, 'a') })]),
        { body: { data: { r0: { inverseRelations: connection(relations(200), true, 'b') } } } },
        { body: { data: { r0: { inverseRelations: connection(relations(300), true, 'c') } } } },
        {
          body: {
            data: {
              r0: {
                inverseRelations: connection([
                  { type: 'blocks', issue: { identifier: 'ENG-999', state: { type } } },
                ]),
              },
            },
          },
        },
      ])
      const ticket = (await makeSource(fetchFn).listReady({})).tickets[0]!
      expect(ticket.blockedBy).toHaveLength(301)
      expect(ticket.blockersResolved).toBe(type === 'completed')
      expect(calls).toHaveLength(4)
    },
  )

  test('missing relation data and failed or repeated continuation reject listing', async () => {
    for (const continuation of [
      { body: { data: { r0: { inverseRelations: connection([], true, 'a') } } } },
      { body: { errors: [{ message: 'outage' }] } },
      { body: { data: { r0: null } } },
    ]) {
      const { fetchFn } = fakeLinear([
        response([gqlIssue({ inverseRelations: connection([], true, 'a') })]),
        continuation,
      ])
      await expect(makeSource(fetchFn).listReady({})).rejects.toThrow()
    }
    const { fetchFn } = fakeLinear([response([gqlIssue({ inverseRelations: undefined })])])
    await expect(makeSource(fetchFn).listReady({})).rejects.toThrow('pageInfo')
  })
})

/** Conservative requested-shape cost, following Linear's scalar/object and
 * connection multipliers. Parse the actual queries so added fields or omitted
 * first bounds cannot quietly invalidate the documented budget. */
function requestedComplexity(call: RecordedCall): number {
  const tokens = call.query.slice(call.query.indexOf('{')).match(/\$?\w+|[{}():!]/g)!
  let index = 0
  function selection(bound?: number): number {
    expect(tokens[index++]).toBe('{')
    let cost = 0
    while (tokens[index] !== '}') {
      let field = tokens[index++]!
      if (tokens[index] === ':') {
        index++
        field = tokens[index++]!
      }
      let first: number | undefined
      if (tokens[index] === '(') {
        index++
        while (tokens[index] !== ')') {
          const key = tokens[index++]!
          expect(tokens[index++]).toBe(':')
          const value = tokens[index++]!
          if (key === 'first')
            first = Number(value.startsWith('$') ? call.variables[value.slice(1)] : value)
        }
        index++
      }
      if (['issues', 'labels', 'inverseRelations'].includes(field)) {
        expect(first).toBeGreaterThan(0)
      }
      const child = tokens[index] === '{' ? 1 + selection(first) : 0.1
      if (field === 'nodes') expect(bound).toBeGreaterThan(0)
      cost += child * (field === 'nodes' ? bound! : 1)
    }
    index++
    return cost
  }
  return selection()
}

test.each([false, true])(
  'maximum relation alias batches stay within provider complexity budget (ready=%s)',
  async (ready) => {
    const size = ready ? 10 : 25
    const issues = Array.from({ length: size }, (_, i) =>
      gqlIssue({
        identifier: `ENG-${i + 1}`,
        id: `uuid-${i}`,
        inverseRelations: connection([], true, `cursor-${i}`),
      }),
    )
    const aliases = Object.fromEntries(
      issues.map((_, i) => [`r${i}`, { inverseRelations: connection([]) }]),
    )
    const { fetchFn, calls } = fakeLinear([response(issues), { body: { data: aliases } }])
    const source = makeSource(fetchFn)
    if (ready) await source.listReady({})
    else await source.dependencyStates(issues.map((issue) => issue.identifier))
    expect(calls).toHaveLength(2)
    expect(calls[1]!.query.match(/r\d+: issue/g)).toHaveLength(size)
    expect(calls[1]!.variables[`after${size - 1}`]).toBe(`cursor-${size - 1}`)
    for (const call of calls) expect(requestedComplexity(call)).toBeLessThan(8000)

    const fallback = fakeLinear([{ body: { data: { issue: gqlIssue() } } }])
    await makeSource(fallback.fetchFn).dependencyStates(['legacy'])
    expect(requestedComplexity(fallback.calls[0]!)).toBeLessThan(8000)
  },
)

test('two teams with overlapping issue numbers cost exactly two dependency requests', async () => {
  const { fetchFn, calls } = fakeLinear([
    response([gqlIssue({ identifier: 'ENG-1', state: null })]),
    response([gqlIssue({ identifier: 'OPS-1', state: { type: 'canceled' } })]),
  ])
  expect(await makeSource(fetchFn).dependencyStates(['ENG-1', 'OPS-1'])).toEqual([
    { id: 'ENG-1', exists: true, resolved: false, blockedBy: [] },
    { id: 'OPS-1', exists: true, resolved: true, blockedBy: [] },
  ])
  expect(calls).toHaveLength(2)
  expect(calls.map((call) => call.variables.filter)).toEqual([
    { team: { key: { eq: 'ENG' } }, number: { in: [1] } },
    { team: { key: { eq: 'OPS' } }, number: { in: [1] } },
  ])
})

test('fallback relation continuation errors cannot turn an existing issue into a missing dependency', async () => {
  const { fetchFn } = fakeLinear([
    { body: { data: { issue: gqlIssue({ inverseRelations: connection([], true, 'a') }) } } },
    {
      body: {
        errors: [{ message: 'Entity not found: Issue', extensions: { code: 'INPUT_ERROR' } }],
      },
    },
  ])
  await expect(makeSource(fetchFn).dependencyStates(['legacy'])).rejects.toThrow('Entity not found')
})

test('detail export exhausts labels, blockers and reverse-ordered comments, then sorts stably', async () => {
  const comment = (body: string, createdAt: string, user: { name: string } | null = null) => ({
    body,
    createdAt,
    user,
  })
  const { fetchFn, calls } = fakeLinear([
    {
      body: {
        data: {
          issue: gqlIssue({
            labels: connection([{ name: 'first' }], true, 'labels-1'),
            inverseRelations: connection([blocksRelation('ENG-8')], true, 'relations-1'),
            comments: connection(
              [
                comment('newest', '2026-10-03T00:00:00Z'),
                comment('equal-first', '2026-10-02T00:00:00Z'),
              ],
              true,
              'comments-1',
            ),
          }),
        },
      },
    },
    { body: { data: { issue: { labels: connection([{ name: 'second' }]) } } } },
    { body: { data: { r0: { inverseRelations: connection([blocksRelation('ENG-9')]) } } } },
    {
      body: {
        data: {
          issue: {
            comments: connection([
              comment('equal-second', '2026-10-02T00:00:00Z', { name: 'Ada' }),
              comment('oldest', '2026-10-01T00:00:00Z'),
            ]),
          },
        },
      },
    },
  ])
  const ticket = await makeSource(fetchFn).get('ENG-42')
  expect(ticket?.labels).toEqual(['first', 'second'])
  expect(ticket?.blockedBy).toEqual(['ENG-8', 'ENG-9'])
  expect(ticket?.comments?.map((c) => c.body)).toEqual([
    'oldest',
    'equal-first',
    'equal-second',
    'newest',
  ])
  expect(ticket?.comments?.[0]?.author).toBeUndefined()
  expect(ticket?.comments?.[2]?.author).toBe('Ada')
  expect(calls[0]?.query).toContain('includeArchived: true, orderBy: createdAt')
  expect(calls[1]?.variables.after).toBe('labels-1')
  expect(calls[2]?.variables.after0).toBe('relations-1')
  expect(calls[3]?.variables.after).toBe('comments-1')
})

test('detail comments reject missing and repeated cursors, and propagate continuation failure', async () => {
  const issue = (pageInfo: unknown) => gqlIssue({ comments: { nodes: [], pageInfo } })
  await expect(
    makeSource(fakeLinear([{ body: { data: { issue: issue(undefined) } } }]).fetchFn).get('ENG-42'),
  ).rejects.toThrow('missing pageInfo')
  const repeated = fakeLinear([
    { body: { data: { issue: issue({ hasNextPage: true, endCursor: 'same' }) } } },
    { body: { data: { issue: { comments: connection([], true, 'same') } } } },
  ])
  await expect(makeSource(repeated.fetchFn).get('ENG-42')).rejects.toThrow('cursor')
  const failure = fakeLinear([
    { body: { data: { issue: issue({ hasNextPage: true, endCursor: 'next' }) } } },
    { status: 503, body: { errors: [{ message: 'offline' }] } },
  ])
  await expect(makeSource(failure.fetchFn).get('ENG-42')).rejects.toThrow('offline')
})

test('unfiltered export includes archived issues and requested-id create rejects before transport', async () => {
  const { fetchFn, calls } = fakeLinear([{ body: { data: { issues: connection([]) } } }])
  const source = makeSource(fetchFn)
  await source.listReady({})
  expect(calls[0]?.query).toContain('after: $after, includeArchived: true')
  await expect(
    source.create({ title: 'X', body: 'Y' }, { requestedId: 'ENG-706' }),
  ).rejects.toThrow('requested ids')
  expect(calls).toHaveLength(1)
})

describe('Linear node metadata', () => {
  function fixture() {
    const issues = new Map<string, ReturnType<typeof gqlIssue>>()
    const calls: RecordedCall[] = []
    const node = gqlIssue({
      id: 'uuid-node',
      identifier: 'ENG-1',
      team: { key: 'ENG' },
      labels: connection([{ name: 'node' }, { name: 'bug' }]),
      parent: null,
    })
    const child = gqlIssue({
      id: 'uuid-child',
      identifier: 'ENG-2',
      team: { key: 'ENG' },
      parent: {
        team: { key: 'ENG' },
        id: 'uuid-node',
        identifier: 'ENG-1',
        labels: connection([{ name: 'node' }]),
      },
    })
    issues.set('ENG-1', node)
    issues.set('ENG-2', child)
    const fetchFn: LinearFetch = async (url, init) => {
      const parsed = JSON.parse(init.body)
      calls.push({ url, headers: init.headers, ...parsed })
      const { query, variables } = parsed
      let data: unknown
      const issue =
        [...issues.values()].find(
          (issue) => issue.identifier === variables.id || issue.id === variables.id,
        ) ?? null
      if (query.includes('query GetIssue')) data = { issue }
      else if (query.includes('query ResolveIssue'))
        data = { issue: issue ? { id: issue.id } : null }
      else if (query.includes('query TeamInfo')) {
        const team = structuredClone(TEAM_INFO_RESPONSE.body.data)
        team.teams.nodes[0]!.labels.nodes.push({ id: 'lb-node', name: 'node' })
        data = team
      } else if (query.includes('query ListReady'))
        data = { issues: connection([...issues.values()]) }
      else if (query.includes('mutation UpdateIssue')) data = { issueUpdate: { success: true } }
      else if (query.includes('mutation CreateIssue'))
        data = {
          issueCreate: {
            success: true,
            issue: gqlIssue({
              identifier: 'ENG-3',
              labels: connection([{ name: 'node' }]),
              parent: child.parent,
            }),
          },
        }
      else throw new Error(`unexpected query ${query}`)
      return { ok: true, status: 200, json: async () => structuredClone({ data }) }
    }
    return { source: makeSource(fetchFn), calls, issues, node, child }
  }

  test('maps node parents, preserves ordinary grouping, clears actual parent explicitly', async () => {
    const { source, calls, issues } = fixture()
    expect((await source.get('uuid-node'))!.kind).toBe('node')
    expect((await source.get('ENG-2'))!.target).toBe('ENG-1')
    issues.get('ENG-2')!.parent = {
      team: { key: 'ENG' },
      id: 'group',
      identifier: 'ENG-9',
      labels: connection([{ name: 'group' }]),
    }
    expect((await source.get('ENG-2'))!.target).toBeUndefined()
    await source.update('ENG-2', { title: 'Unrelated' })
    expect(calls.at(-1)!.variables).toEqual({ id: 'uuid-child', input: { title: 'Unrelated' } })
    await source.update('ENG-2', { target: null })
    expect(calls.at(-1)!.variables).toEqual({ id: 'uuid-child', input: { parentId: null } })
    expect(calls[0]!.query).toContain('parent { id identifier title team { key } labels(first: 50)')
  })

  test('completion time and the node title come from the issue read itself', async () => {
    const { source, calls, issues } = fixture()
    const child = issues.get('ENG-2')!
    child.parent!.title = 'Feature'
    Object.assign(child, {
      state: { name: 'Done', type: 'completed' },
      completedAt: '2026-06-01T00:00:00Z',
      canceledAt: null,
    })
    const expected = {
      resolved: true,
      resolvedAt: '2026-06-01T00:00:00.000Z',
      target: 'ENG-1',
      targetTitle: 'Feature',
    }
    expect(await source.get('ENG-2')).toMatchObject(expected)
    const listed = (await source.listReady({})).tickets.find((t) => t.ref.id === 'ENG-2')
    expect(listed).toMatchObject(expected)
    Object.assign(child, {
      state: { name: 'Canceled', type: 'canceled' },
      completedAt: null,
      canceledAt: '2026-06-02T00:00:00Z',
    })
    expect((await source.get('ENG-2'))!.resolvedAt).toBe('2026-06-02T00:00:00.000Z')
    Object.assign(child, { state: { name: 'Ready', type: 'unstarted' } })
    expect((await source.get('ENG-2'))!.resolvedAt).toBeUndefined()
    // Every issue selection that builds a ticket asks for both facts.
    for (const call of calls.filter((c) => /query (GetIssue|ListReady)/.test(c.query)))
      expect(call.query).toContain(
        'completedAt canceledAt team { key } parent { id identifier title',
      )
  })

  test('foreign node parents stay grouping relations and do not break the team tree or demotion', async () => {
    const { source, calls, child } = fixture()
    child.parent = {
      team: { key: 'OPS' },
      id: 'uuid-ops',
      identifier: 'OPS-1',
      labels: connection([{ name: 'node' }]),
    }
    const detail = (await source.get('ENG-2'))!
    expect(detail.kind).toBe('work')
    expect(detail.target).toBeUndefined()
    const listing = await source.listAll()
    expect(listing.tickets.find((ticket) => ticket.ref.id === 'ENG-2')!.target).toBeUndefined()
    const tree = projectTicketTree(listing.tickets, 'main')
    expect(tree.children.map((entry) => entry.ticket.ref.id)).toEqual(['ENG-1', 'ENG-2'])
    await source.update('ENG-1', { kind: 'work' })
    expect(calls.at(-1)!.variables).toEqual({ id: 'uuid-node', input: { labelIds: ['lb-bug'] } })
    expect(
      calls.some((call) => call.variables.id === 'OPS-1' || call.variables.id === 'uuid-ops'),
    ).toBe(false)
    await source.update('ENG-2', { body: 'Unrelated edit' })
    expect(calls.at(-1)!.variables).toEqual({
      id: 'uuid-child',
      input: { description: 'Unrelated edit' },
    })
    const created = await source.create({ title: 'New', body: 'spec' })
    expect(created.target).toBeUndefined()
    expect(calls.at(-1)!.variables).toEqual({
      input: { teamId: 'team-uuid', title: 'New', description: 'spec', labelIds: [] },
    })
  })

  test('ordinary reads can inspect foreign-team issues while explicit target writes reject them', async () => {
    const { source, calls, issues } = fixture()
    issues.set(
      'OPS-1',
      gqlIssue({
        id: 'uuid-ops',
        identifier: 'OPS-1',
        team: { key: 'OPS' },
        parent: {
          team: { key: 'ENG' },
          id: 'uuid-node',
          identifier: 'ENG-1',
          labels: connection([{ name: 'node' }]),
        },
        labels: connection([{ name: 'node' }]),
      }),
    )
    const inspected = (await source.get('OPS-1'))!
    expect(inspected.ref.id).toBe('OPS-1')
    expect(inspected.target).toBeUndefined()
    expect((await source.get('uuid-ops'))!.kind).toBe('node')
    await expect(source.update('ENG-2', { target: 'OPS-1', title: 'Lost' })).rejects.toThrow(
      'different source/team',
    )
    await expect(
      source.create({ title: 'Lost', body: 'spec', target: 'uuid-ops' }),
    ).rejects.toThrow('different source/team')
    expect(calls.filter((call) => call.query.startsWith('mutation'))).toHaveLength(0)
  })

  test('parent assignment uses canonical UUID and a single mixed mutation', async () => {
    const { source, calls } = fixture()
    await source.update('uuid-child', { title: 'New', target: 'uuid-node' })
    const mutations = calls.filter((call) => call.query.startsWith('mutation'))
    expect(mutations).toHaveLength(1)
    expect(mutations[0]!.variables).toEqual({
      id: 'uuid-child',
      input: { title: 'New', parentId: 'uuid-node' },
    })
  })

  test('node labels reconcile with existing labels; labels-only demotion refuses done children', async () => {
    const { source, calls, child, issues } = fixture()
    child.state = { name: 'Done', type: 'completed' }
    await expect(source.update('ENG-1', { labels: ['bug'], title: 'Lost' })).rejects.toThrow(
      'targets it',
    )
    await expect(source.update('ENG-1', { kind: 'work' })).rejects.toThrow('targets it')
    await expect(source.update('ENG-1', { kind: 'work', labels: ['node'] })).rejects.toThrow(
      'conflicting',
    )
    expect(calls.filter((call) => call.query.startsWith('mutation'))).toHaveLength(0)
    expect(calls.find((call) => call.query.includes('query ListReady'))!.query).toContain(
      'includeArchived: true',
    )
    issues.delete('ENG-2')
    await source.update('ENG-1', { kind: 'work' })
    expect(calls.at(-1)!.variables).toEqual({ id: 'uuid-node', input: { labelIds: ['lb-bug'] } })
  })

  test('refuses aliases, ancestor cycles, foreign team and missing/non-node targets without mutations', async () => {
    const { source, calls, node, issues } = fixture()
    await expect(source.update('ENG-1', { target: 'uuid-node' })).rejects.toThrow('cycle')
    await expect(source.update('ENG-1', { target: 'ENG-2' })).rejects.toThrow('not a node')
    await expect(source.update('ENG-2', { target: 'missing' })).rejects.toThrow('does not exist')
    node.team = { key: 'OTHER' }
    await expect(source.update('ENG-2', { target: 'ENG-1' })).rejects.toThrow(
      'different source/team',
    )
    node.team = { key: 'ENG' }
    node.parent = {
      team: { key: 'ENG' },
      id: 'uuid-node',
      identifier: 'ENG-1',
      labels: connection([{ name: 'node' }]),
    }
    await expect(source.update('ENG-2', { target: 'ENG-1' })).rejects.toThrow('cyclic ancestor')
    expect(issues.size).toBe(2)
    expect(calls.filter((call) => call.query.startsWith('mutation'))).toHaveLength(0)
  })

  test('create validates target before mutations and sends parent in issueCreate', async () => {
    const { source, calls } = fixture()
    await expect(source.create({ title: 'New', body: 'spec', target: 'missing' })).rejects.toThrow(
      'does not exist',
    )
    expect(calls.filter((call) => call.query.startsWith('mutation'))).toHaveLength(0)
    const created = await source.create({
      title: 'New',
      body: 'spec',
      kind: 'node',
      target: 'ENG-1',
    })
    const mutation = calls.find((call) => call.query.includes('mutation CreateIssue'))!
    expect(mutation.variables).toEqual({
      input: {
        title: 'New',
        description: 'spec',
        teamId: 'team-uuid',
        labelIds: ['lb-node'],
        parentId: 'uuid-node',
      },
    })
    expect(created.kind).toBe('node')
    expect(created.target).toBe('ENG-1')
  })

  test('all issues and issue/parent label continuations are exhausted', async () => {
    const { fetchFn, calls } = fakeLinear([
      {
        body: {
          data: {
            issues: connection(
              [
                gqlIssue({
                  labels: connection([], true, 'own'),
                  parent: {
                    team: { key: 'ENG' },
                    id: 'parent',
                    identifier: 'ENG-1',
                    labels: connection([], true, 'parent'),
                  },
                }),
              ],
              true,
              'issues',
            ),
          },
        },
      },
      { body: { data: { issue: { labels: connection([{ name: 'node' }]) } } } },
      { body: { data: { issue: { labels: connection([{ name: 'node' }]) } } } },
      {
        body: {
          data: {
            issues: connection([
              gqlIssue({
                id: 'uuid-43',
                identifier: 'ENG-43',
                state: { name: 'Done', type: 'completed' },
              }),
            ]),
          },
        },
      },
    ])
    const listing = await makeSource(fetchFn).listAll()
    expect(listing.tickets.map((ticket) => [ticket.kind, ticket.target, ticket.state])).toEqual([
      ['node', 'ENG-1', 'Ready'],
      ['work', undefined, 'Done'],
    ])
    expect(calls[1]!.variables).toEqual({ id: 'uuid-42', after: 'own' })
    expect(calls[2]!.variables).toEqual({ id: 'parent', after: 'parent' })
    expect(calls[3]!.variables).toEqual({
      first: 10,
      after: 'issues',
      filter: { team: { key: { eq: 'ENG' } } },
    })
  })
})

describe('export snapshots', () => {
  for (const count of [0, 1, 10, 20, 21, 100, 250, 251]) {
    test(`batches ${count} tickets within the request budget`, async () => {
      const issues = Array.from({ length: count }, (_, i) =>
        gqlIssue({ id: `uuid-${i}`, identifier: `ENG-${i}` }),
      )
      const calls: { query: string; variables: Record<string, unknown> }[] = []
      const fetchFn: LinearFetch = async (_, init) => {
        const { query, variables } = JSON.parse(init.body)
        calls.push({ query, variables })
        const offset = Number(variables.after ?? 0)
        const page = (size: number, inventory = false) =>
          connection(
            issues
              .slice(offset, offset + size)
              .map((issue) => (inventory ? { id: issue.id } : structuredClone(issue))),
            offset + size < count,
            offset + size < count ? String(offset + size) : null,
          )
        const data = query.includes('query ExportInventory')
          ? { issues: page(250, true) }
          : {
              issues: page(20),
              ...(query.includes('inventory:') ? { inventory: page(250, true) } : {}),
            }
        return { ok: true, status: 200, json: async () => ({ data }) }
      }
      const result = await makeSource(fetchFn).readExportSnapshot()
      expect(result).toHaveLength(count)
      expect(calls.length).toBeLessThanOrEqual(count ? Math.ceil(count / 10) : 1)
      expect(calls[0]!.query).toContain(
        'nodes { completedAt canceledAt team { key } parent { id identifier title',
      )
      expect(calls[0]!.query).toContain(
        'comments(first: 25, includeArchived: true, orderBy: createdAt)',
      )
      expect(calls[0]!.query).toContain('labels(first: 25)')
      expect(calls[0]!.variables.filter).toEqual({ team: { key: { eq: 'ENG' } } })
      expect(calls.every((call) => !call.query.includes('query GetIssue'))).toBe(true)
    })
  }

  test('retains successful pages and retries identical failed reads until reset', async () => {
    let now = 1000
    const issues = Array.from({ length: 21 }, (_, i) =>
      gqlIssue({ id: `id-${i}`, identifier: `ENG-${i}` }),
    )
    const fake = fakeLinear([
      {
        body: {
          data: {
            issues: connection(issues.slice(0, 20), true, 'detail-2'),
            inventory: connection(issues.map(({ id }) => ({ id }))),
          },
        },
      },
      {
        status: 400,
        headers: { 'x-ratelimit-requests-reset': '2000', 'x-ratelimit-complexity-reset': '3000' },
        body: { errors: [{ message: 'limit', extensions: { code: 'RATELIMITED' } }] },
      },
      { body: { data: { issues: connection(issues.slice(20)) } } },
    ])
    const sleeps: number[] = []
    const progress: unknown[] = []
    const source = new LinearTicketSource({
      apiKey: 'key',
      teamKey: 'ENG',
      fetchFn: fake.fetchFn,
      now: () => now,
      sleep: async (ms) => {
        sleeps.push(ms)
        now += ms
      },
    })
    expect(
      await source.readExportSnapshot({ progress: (value) => progress.push(value) }),
    ).toHaveLength(21)
    expect(sleeps).toEqual([2000])
    expect(fake.calls[1]!.variables).toEqual(fake.calls[2]!.variables)
    expect(fake.calls[1]!.query).toEqual(fake.calls[2]!.query)
    expect(progress).toContainEqual({ completed: 20, total: 21, resetAt: 3000 })
  })

  for (const reset of [undefined, '', 'NaN', 'Infinity', '999', '1000', '9e20']) {
    test(`fails without a future usable reset: ${reset}`, async () => {
      const fake = fakeLinear([
        {
          headers: reset === undefined ? {} : { 'x-ratelimit-requests-reset': reset },
          body: { errors: [{ message: 'limit', extensions: { code: 'RATELIMITED' } }] },
        },
      ])
      let sleeps = 0
      const source = new LinearTicketSource({
        apiKey: 'key',
        teamKey: 'ENG',
        fetchFn: fake.fetchFn,
        now: () => 1000,
        sleep: async () => {
          sleeps++
        },
      })
      await expect(source.readExportSnapshot()).rejects.toBeInstanceOf(TicketSourceRateLimitError)
      expect(fake.calls).toHaveLength(1)
      expect(sleeps).toBe(0)
    })
  }

  test('snapshot matches get with independent label, parent, relation and comment continuations', async () => {
    const issue = gqlIssue({
      labels: connection([{ name: 'a' }], true, 'labels'),
      parent: {
        id: 'parent',
        identifier: 'ENG-1',
        team: { key: 'ENG' },
        labels: connection([], true, 'parent-labels'),
      },
      inverseRelations: connection([], true, 'relations'),
      comments: connection(
        [{ body: 'later', createdAt: '2026-01-02', user: null }],
        true,
        'comments',
      ),
    })
    const continuations = () => [
      { body: { data: { issue: { labels: connection([{ name: 'node' }]) } } } },
      { body: { data: { issue: { labels: connection([{ name: 'extra' }]) } } } },
      { body: { data: { r0: { inverseRelations: connection([blocksRelation('ENG-2')]) } } } },
      {
        body: {
          data: {
            issue: {
              comments: connection([
                { body: 'earlier', createdAt: '2026-01-01', user: { name: 'Author' } },
              ]),
            },
          },
        },
      },
    ]
    const ordinary = fakeLinear([
      { body: { data: { issue: structuredClone(issue) } } },
      ...continuations(),
    ])
    const snapshot = fakeLinear([
      {
        body: {
          data: {
            issues: connection([structuredClone(issue)]),
            inventory: connection([{ id: issue.id }]),
          },
        },
      },
      ...continuations(),
    ])
    expect(await makeSource(snapshot.fetchFn).readExportSnapshot()).toEqual([
      (await makeSource(ordinary.fetchFn).get('ENG-42'))!,
    ])
  })

  test('rejects inconsistent inventory identities', async () => {
    const fake = fakeLinear([
      {
        body: {
          data: { issues: connection([gqlIssue()]), inventory: connection([{ id: 'different' }]) },
        },
      },
    ])
    await expect(makeSource(fake.fetchFn).readExportSnapshot()).rejects.toThrow(
      'identities disagree',
    )
  })

  test('aborts a real wait promptly and passes the signal to fetch', async () => {
    const controller = new AbortController()
    let signal: AbortSignal | undefined
    const source = new LinearTicketSource({
      apiKey: 'key',
      teamKey: 'ENG',
      fetchFn: async (_, init) => {
        signal = init.signal
        return {
          ok: false,
          status: 400,
          headers: new Headers({ 'x-ratelimit-requests-reset': String(Date.now() + 60_000) }),
          json: async () => ({
            errors: [{ message: 'limit', extensions: { code: 'RATELIMITED' } }],
          }),
        }
      },
    })
    const result = source.readExportSnapshot({
      signal: controller.signal,
      progress: (value) => {
        if (value.resetAt) controller.abort(new Error('interrupted'))
      },
    })
    await expect(result).rejects.toThrow('interrupted')
    expect(signal).toBe(controller.signal)
  })
})

for (const kind of ['complexity', 'endpoint-requests']) {
  test(`export honors exhausted ${kind} reset independently of ordinary fallback`, async () => {
    let now = 1000
    const fake = fakeLinear([
      {
        headers: {
          [`x-ratelimit-${kind}-remaining`]: '0',
          [`x-ratelimit-${kind}-reset`]: '2000',
          'x-ratelimit-requests-reset': '9000',
          'x-ratelimit-requests-remaining': '10',
        },
        body: { errors: [{ message: 'limit', extensions: { code: 'RATELIMITED' } }] },
      },
      { body: { data: { issues: connection([]), inventory: connection([]) } } },
    ])
    const waits: number[] = []
    const source = new LinearTicketSource({
      apiKey: 'key',
      teamKey: 'ENG',
      fetchFn: fake.fetchFn,
      now: () => now,
      sleep: async (ms) => {
        waits.push(ms)
        now += ms
      },
    })
    expect(await source.readExportSnapshot()).toEqual([])
    expect(waits).toEqual([1000])
    expect(fake.calls).toHaveLength(2)
  })
}

test('repeated export limits extend waiting and ordinary failures do not retry', async () => {
  let now = 1000
  const limit = (reset: string) => ({
    headers: { 'x-ratelimit-requests-reset': reset },
    body: { errors: [{ message: 'limit', extensions: { code: 'RATELIMITED' } }] },
  })
  const fake = fakeLinear([limit('2000'), limit('4000'), { status: 500, body: {} }])
  const waits: number[] = []
  const source = new LinearTicketSource({
    apiKey: 'key',
    teamKey: 'ENG',
    fetchFn: fake.fetchFn,
    now: () => now,
    sleep: async (ms) => {
      waits.push(ms)
      now += ms
    },
  })
  await expect(source.readExportSnapshot()).rejects.toThrow('HTTP 500')
  expect(waits).toEqual([1000, 2000])
  expect(fake.calls).toHaveLength(3)
})

for (const phase of ['inventory', 'labels', 'parentLabels', 'relations', 'comments']) {
  test(`export retries ${phase} continuation without restarting completed reads`, async () => {
    let now = 1000
    const issue = gqlIssue({
      labels: connection([], phase === 'labels', 'labels'),
      parent:
        phase === 'parentLabels'
          ? {
              id: 'parent',
              identifier: 'ENG-0',
              team: { key: 'ENG' },
              labels: connection([], true, 'parent'),
            }
          : null,
      inverseRelations: connection([], phase === 'relations', 'relations'),
      comments: connection([], phase === 'comments', 'comments'),
    })
    const continuation =
      phase === 'inventory'
        ? { issues: connection([]) }
        : phase === 'relations'
          ? { r0: { inverseRelations: connection([]) } }
          : phase === 'comments'
            ? { issue: { comments: connection([]) } }
            : { issue: { labels: connection([]) } }
    const fake = fakeLinear([
      {
        body: {
          data: {
            issues: connection([issue]),
            inventory: connection([{ id: issue.id }], phase === 'inventory', 'inventory'),
          },
        },
      },
      {
        headers: { 'x-ratelimit-requests-reset': '2000' },
        body: { errors: [{ message: 'limit', extensions: { code: 'RATELIMITED' } }] },
      },
      { body: { data: continuation } },
    ])
    const source = new LinearTicketSource({
      apiKey: 'key',
      teamKey: 'ENG',
      fetchFn: fake.fetchFn,
      now: () => now,
      sleep: async (ms) => {
        now += ms
      },
    })
    expect(await source.readExportSnapshot()).toHaveLength(1)
    expect(fake.calls).toHaveLength(3)
    expect(fake.calls[1]!.variables).toEqual(fake.calls[2]!.variables)
    expect(fake.calls[1]!.query).toEqual(fake.calls[2]!.query)
  })
}

test('cancellation rejects a held transport response even when transport ignores signal', async () => {
  const controller = new AbortController()
  let release!: () => void
  const held = new Promise<void>((resolve) => {
    release = resolve
  })
  const source = new LinearTicketSource({
    apiKey: 'key',
    teamKey: 'ENG',
    fetchFn: async () => {
      await held
      return {
        ok: true,
        status: 200,
        json: async () => ({ data: { issues: connection([]), inventory: connection([]) } }),
      }
    },
  })
  const pending = source.readExportSnapshot({ signal: controller.signal })
  controller.abort(new Error('cancelled'))
  release()
  await expect(pending).rejects.toThrow('cancelled')
})

describe('Linear priority', () => {
  const UPDATED = { body: { data: { issueUpdate: { success: true } } } }
  const priorityOf = (priority: number) => ({
    body: { data: { issue: { id: 'uuid-42', priority } } },
  })

  test('Urgent, High and Low read as their levels; Medium and No priority read normal', async () => {
    const issues = [1, 0, 2, 3, 4, undefined].map((priority, index) =>
      gqlIssue({ id: `uuid-${index}`, identifier: `ENG-${index}`, priority }),
    )
    const { fetchFn, calls } = fakeLinear([{ body: { data: { issues: connection(issues) } } }])

    const { tickets } = await makeSource(fetchFn).listReady({ state: 'Ready' })

    expect(calls[0]?.query).toContain(' priority ')
    expect(tickets.map((ticket) => ticket.priority)).toEqual([
      'urgent',
      undefined,
      'high',
      undefined,
      'low',
      undefined,
    ])
    expect([1, 3, 5].every((index) => !('priority' in tickets[index]!))).toBe(true)
  })

  test('get selects and maps priority', async () => {
    const { fetchFn, calls } = fakeLinear([
      { body: { data: { issue: gqlIssue({ priority: 1 }) } } },
    ])

    const ticket = await makeSource(fetchFn).get('ENG-42')

    expect(calls[0]?.query).toContain(' priority ')
    expect(ticket?.priority).toBe('urgent')
  })

  test('the revision covers every level but normal', async () => {
    const read = async (priority: number) => {
      const { fetchFn } = fakeLinear([{ body: { data: { issue: gqlIssue({ priority }) } } }])
      const ticket = await makeSource(fetchFn).get('ENG-42')
      if (!ticket) throw new Error('missing ticket')
      return ticket
    }
    const none = await read(0)
    const medium = await read(3)
    const urgent = await read(1)
    const high = await read(2)
    const low = await read(4)

    expect(medium.revision).toBe(none.revision)
    expect(new Set([none, urgent, high, low].map((ticket) => ticket.revision)).size).toBe(4)
    const {
      revision: _revision,
      priority: _priority,
      comments: _comments,
      ...unprioritized
    } = urgent
    expect(none.revision).toBe(ticketRevision(unprioritized))
    expect(urgent.revision).toBe(ticketRevision({ ...unprioritized, priority: 'urgent' }))
  })

  test('create writes Urgent, High and Low, and nothing for normal', async () => {
    const created = (priority?: number) => ({
      body: { data: { issueCreate: { success: true, issue: gqlIssue({ priority }) } } },
    })
    const { fetchFn, calls } = fakeLinear([
      TEAM_INFO_RESPONSE,
      created(1),
      created(2),
      created(4),
      created(),
      created(),
    ])
    const source = makeSource(fetchFn)

    const urgent = await source.create({ title: 'X', body: 'y', priority: 'urgent' })
    const high = await source.create({ title: 'X', body: 'y', priority: 'high' })
    const low = await source.create({ title: 'X', body: 'y', priority: 'low' })
    await source.create({ title: 'X', body: 'y', priority: 'normal' })
    await source.create({ title: 'X', body: 'y' })

    expect(
      calls.slice(1, 4).map((call) => (call.variables.input as { priority?: number }).priority),
    ).toEqual([1, 2, 4])
    expect([urgent, high, low].map((ticket) => ticket.priority)).toEqual(['urgent', 'high', 'low'])
    expect(calls[4]?.variables.input).not.toHaveProperty('priority')
    expect(calls[5]?.variables.input).not.toHaveProperty('priority')
  })

  for (const [level, linear] of [
    ['urgent', 1],
    ['high', 2],
    ['low', 4],
  ] as const) {
    test(`update ${level} writes ${linear} without reading the current priority`, async () => {
      const { fetchFn, calls } = fakeLinear([
        { body: { data: { issue: { id: 'uuid-42' } } } },
        UPDATED,
      ])

      await makeSource(fetchFn).update('ENG-42', { priority: level })

      expect(calls).toHaveLength(2)
      expect(calls[0]?.query).toContain('ResolveIssue')
      expect(calls[1]?.variables).toEqual({ id: 'uuid-42', input: { priority: linear } })
    })
  }

  for (const current of [1, 2, 4]) {
    test(`update normal clears Linear priority ${current} to No priority`, async () => {
      const { fetchFn, calls } = fakeLinear([priorityOf(current), UPDATED])

      await makeSource(fetchFn).update('ENG-42', { priority: 'normal' })

      expect(calls).toHaveLength(2)
      expect(calls[0]?.query).toContain('IssuePriority')
      expect(calls[1]?.query).toContain('issueUpdate')
      expect(calls[1]?.variables).toEqual({ id: 'uuid-42', input: { priority: 0 } })
    })
  }

  for (const current of [0, 3]) {
    test(`update normal leaves Linear priority ${current} untouched and writes nothing`, async () => {
      const { fetchFn, calls } = fakeLinear([priorityOf(current)])

      await makeSource(fetchFn).update('ENG-42', { priority: 'normal' })

      expect(calls).toHaveLength(1)
      expect(calls[0]?.query).toContain('IssuePriority')
    })
  }

  test('update normal with other fields omits priority when it is not Urgent', async () => {
    const { fetchFn, calls } = fakeLinear([priorityOf(3), UPDATED])

    await makeSource(fetchFn).update('ENG-42', { title: 'x', priority: 'normal' })

    expect(calls).toHaveLength(2)
    expect(calls[1]?.variables).toEqual({ id: 'uuid-42', input: { title: 'x' } })
  })

  test('update normal on an unknown ticket names it and writes nothing', async () => {
    const { fetchFn, calls } = fakeLinear([
      {
        body: {
          data: null,
          errors: [
            {
              message: 'Entity not found: Issue',
              extensions: { code: 'INPUT_ERROR' },
            },
          ],
        },
      },
    ])

    await expect(makeSource(fetchFn).update('ENG-404', { priority: 'normal' })).rejects.toThrow(
      'linear update: unknown ticket "ENG-404"',
    )
    expect(calls).toHaveLength(1)
  })

  test('declares the priority capability and still refuses guarded writes', async () => {
    const { fetchFn, calls } = fakeLinear([])
    const source = makeSource(fetchFn)

    expect(source.priority).toBe(true)
    await expect(
      mutateTicketIfRevision(source, 'ENG-42', 'rev', {
        kind: 'update',
        patch: { priority: 'urgent' },
      }),
    ).rejects.toBeInstanceOf(TicketRevisionUnsupported)
    expect(calls).toHaveLength(0)
  })
})

/** A Linear `issues` endpoint that evaluates the search filter it is sent over
 * `rows` (oldest first; answered newest first). Unknown filter keys throw, so
 * the fake cannot quietly agree with a filter shape Linear would not read. */
function fakeLinearSearch(rows: TicketSearchRow[]) {
  let sizes: Array<{ request: number; response: number }> = []
  const comparator = (value: unknown, op: string): string => {
    const entries = Object.entries(value as Record<string, unknown>)
    if (entries.length !== 1 || entries[0]![0] !== op)
      throw new Error(`fakeLinearSearch: unsupported comparator ${JSON.stringify(value)}`)
    return String(entries[0]![1])
  }
  const matches = (row: TicketSearchRow, filter: Record<string, unknown>): boolean =>
    Object.entries(filter).every(([key, value]) => {
      const nested = value as Record<string, unknown>
      switch (key) {
        case 'team':
          return comparator(nested.key, 'eq') === 'ENG'
        case 'state':
          return row.state === comparator(nested.name, 'eq')
        case 'and':
          return (value as Record<string, unknown>[]).every((f) => matches(row, f))
        case 'or':
          return (value as Record<string, unknown>[]).some((f) => matches(row, f))
        case 'title':
        case 'description': {
          const term = comparator(value, 'containsIgnoreCase').toLowerCase()
          return (key === 'title' ? row.title : row.body).toLowerCase().includes(term)
        }
        case 'labels':
          return row.labels.includes(comparator((nested.some as { name: unknown }).name, 'eq'))
        default:
          throw new Error(`fakeLinearSearch: unsupported filter key ${key}`)
      }
    })
  const fetchFn: LinearFetch = async (_url, init) => {
    const { query, variables } = JSON.parse(init.body) as {
      query: string
      variables: { filter: Record<string, unknown>; first: number; after: string | null }
    }
    if (!/includeArchived: true, orderBy: createdAt/.test(query))
      throw new Error('fakeLinearSearch: expected an archived, createdAt-ordered issues read')
    const hits: TicketSearchRow[] = []
    let started = variables.after === null
    for (let i = rows.length - 1; i >= 0 && hits.length <= variables.first; i--) {
      const row = rows[i]!
      if (!started) {
        started = row.id === variables.after
        continue
      }
      if (matches(row, variables.filter)) hits.push(row)
    }
    const page = hits.slice(0, variables.first)
    const body = {
      data: {
        issues: {
          nodes: page.map((row) => ({
            identifier: row.id,
            title: row.title,
            state: { name: row.state },
            labels: connection(row.labels.map((name) => ({ name }))),
            nodeLabels: { nodes: [] },
            parent: null,
          })),
          pageInfo: {
            hasNextPage: hits.length > variables.first,
            endCursor: page.at(-1)?.id ?? null,
          },
        },
      },
    }
    sizes.push({ request: init.body.length, response: JSON.stringify(body).length })
    return { ok: true, status: 200, json: async () => body }
  }
  return {
    fetchFn,
    reset: () => {
      sizes = []
    },
    requests: () => [...sizes],
  }
}

function searchIssue(over: Record<string, unknown> = {}) {
  return {
    identifier: 'ENG-1',
    title: 'Auth rate limits',
    state: { name: 'Ready' },
    labels: connection([{ name: 'a' }, { name: 'b' }]),
    nodeLabels: { nodes: [] },
    parent: null,
    ...over,
  }
}

describe('Linear search', () => {
  test('one team-filtered issues request maps compact hits without bodies', async () => {
    const node = { nodes: [{ name: 'node' }] }
    const { fetchFn, calls } = fakeLinear([
      response([
        searchIssue({
          identifier: 'ENG-3',
          state: null,
          labels: connection([{ name: 'node' }, { name: 'a' }]),
          nodeLabels: node,
        }),
        searchIssue({
          identifier: 'ENG-4',
          parent: { identifier: 'ENG-3', team: { key: 'ENG' }, labels: node },
        }),
        searchIssue({
          identifier: 'ENG-5',
          parent: { identifier: 'OPS-1', team: { key: 'OPS' }, labels: node },
        }),
        searchIssue({
          identifier: 'ENG-6',
          priority: 2,
          parent: { identifier: 'ENG-2', team: { key: 'ENG' }, labels: { nodes: [] } },
        }),
      ] as never),
    ])
    const page = await searchTickets(makeSource(fetchFn), {
      text: 'Auth  RATE auth',
      state: 'Ready',
      labels: ['b', 'a', 'b'],
    })
    expect(calls).toHaveLength(1)
    const call = calls[0]!
    expect(call.query).toContain('includeArchived: true, orderBy: createdAt')
    expect(call.query).not.toContain('description')
    expect(call.query).toContain(' priority ')
    const term = (t: string) => ({
      or: [{ title: { containsIgnoreCase: t } }, { description: { containsIgnoreCase: t } }],
    })
    const label = (name: string) => ({ labels: { some: { name: { eq: name } } } })
    expect(call.variables).toEqual({
      filter: {
        team: { key: { eq: 'ENG' } },
        state: { name: { eq: 'Ready' } },
        and: [term('auth'), term('rate'), label('a'), label('b')],
      },
      first: 20,
      after: null,
      nodeLabel: { name: { eq: 'node' } },
    })
    const title = 'Auth rate limits'
    expect(page).toEqual({
      tickets: [
        { id: 'ENG-3', title, labels: ['node', 'a'], kind: 'node' },
        { id: 'ENG-4', title, state: 'Ready', labels: ['a', 'b'], kind: 'work', target: 'ENG-3' },
        { id: 'ENG-5', title, state: 'Ready', labels: ['a', 'b'], kind: 'work' },
        {
          id: 'ENG-6',
          title,
          state: 'Ready',
          labels: ['a', 'b'],
          kind: 'work',
          priority: 'high',
        },
      ],
      diagnostics: [],
    })
  })

  test('cursors round-trip Linear pages and foreign cursors are refused before any request', async () => {
    const { fetchFn, calls } = fakeLinear([
      response([searchIssue()] as never, true, 'c1'),
      response([searchIssue({ identifier: 'ENG-0' })] as never),
    ])
    const source = makeSource(fetchFn)
    const query = { text: 'auth', state: 'Ready', labels: ['a'], limit: 1 }
    const first = await searchTickets(source, query)
    expect(first.cursor).toStartWith('linear1.')
    const last = await searchTickets(source, { ...query, cursor: first.cursor })
    expect(calls[1]!.variables.after).toBe('c1')
    expect(last.cursor).toBeUndefined()

    const ops = fakeLinear([response([searchIssue()] as never, true, 'c1')])
    const opsCursor = (
      await searchTickets(
        new LinearTicketSource({ apiKey: 'k', teamKey: 'OPS', fetchFn: ops.fetchFn }),
        query,
      )
    ).cursor!
    const encode = (payload: unknown) =>
      `linear1.${Buffer.from(JSON.stringify(payload)).toString('base64url')}`
    const refused: Array<[string, TicketSearchInput]> = [
      ['5', query],
      ['garbage', query],
      [`linear2.${first.cursor!.slice(8)}`, query],
      ['linear1.!!!', query],
      [encode({ k: 'x' }), query],
      [encode([1, 2]), query],
      [first.cursor!, { ...query, text: 'other' }],
      [first.cursor!, { ...query, state: 'Triage' }],
      [first.cursor!, { ...query, labels: ['b'] }],
      [opsCursor, query],
    ]
    for (const [cursor, q] of refused) {
      const none = fakeLinear([])
      const error = await rejectionOf(searchTickets(makeSource(none.fetchFn), { ...q, cursor }))
      expect(error).toBeInstanceOf(TicketSearchCursorInvalid)
      expect(none.calls).toHaveLength(0)
    }
  })

  test('one Linear request per page at 100 and 100,000 issues, matching the shared matcher', async () => {
    await ticketSearchRequestBudget(async (_population, rows) => {
      const fake = fakeLinearSearch(rows)
      return { source: makeSource(fake.fetchFn), reset: fake.reset, requests: fake.requests }
    })
  })

  test('label overflow lists the first 50 with a diagnostic and no follow-up read', async () => {
    const labels = Array.from({ length: 50 }, (_, i) => ({ name: `l${i}` }))
    const { fetchFn, calls } = fakeLinear([
      response([
        searchIssue({
          labels: connection(labels, true, 'more'),
          nodeLabels: { nodes: [{ name: 'node' }] },
        }),
      ] as never),
    ])
    const page = await searchTickets(makeSource(fetchFn), { text: 'auth' })
    expect(calls).toHaveLength(1)
    expect(page.tickets[0]).toMatchObject({ kind: 'node', labels: labels.map((l) => l.name) })
    expect(page.diagnostics).toEqual([
      'linear search: ENG-1 has more than 50 labels; its hit lists the first 50',
    ])
  })

  test('a maximum page stays within the complexity budget', async () => {
    const { fetchFn, calls } = fakeLinear([response([])])
    await searchTickets(makeSource(fetchFn), { text: 'auth', limit: 100 })
    expect(requestedComplexity(calls[0]!)).toBeLessThan(8000)
  })

  test('a rate-limited search rejects after one request with no listing fallback', async () => {
    const { fetchFn, calls } = fakeLinear([
      {
        status: 400,
        body: { errors: [{ message: 'limit', extensions: { code: 'RATELIMITED' } }] },
      },
    ])
    const error = await rejectionOf(searchTickets(makeSource(fetchFn), { text: 'auth' }))
    expect(error).toBeInstanceOf(TicketSourceRateLimitError)
    expect(calls).toHaveLength(1)
  })
})

describe('Linear under a bounded dispatcher invocation', () => {
  test('the dispatcher source cancels an in-flight claim mutation at the work deadline', async () => {
    const requests: { body: string; signal: AbortSignal | undefined }[] = []
    let mutationSent!: () => void
    const mutationPending = new Promise<void>((resolve) => {
      mutationSent = resolve
    })
    const canned = [
      { data: { issue: { id: 'uuid-42', state: { name: 'Ready', type: 'unstarted' } } } },
      TEAM_INFO_RESPONSE.body,
    ]
    const base = (async (_url: unknown, init?: RequestInit) => {
      const signal = init?.signal ?? undefined
      requests.push({ body: String(init?.body), signal })
      const next = canned.shift()
      if (next !== undefined) return new Response(JSON.stringify(next))
      mutationSent()
      // The mutation stalls until its request is cancelled.
      return new Promise<Response>((_, reject) =>
        signal?.addEventListener('abort', () => reject(signal.reason), { once: true }),
      )
    }) as unknown as typeof fetch
    const { tickets: source } = await dispatcherTicketSource(
      { source: 'linear', teamKey: 'ENG', readyState: 'Ready' },
      {
        env: { LINEAR_API_KEY: 'lin_api_test' },
        exec: async () => ({ stdout: '', stderr: '', exitCode: 0 }),
      },
      { checkout: '/repo' },
      undefined,
      createPluginRegistry(),
      { fetchFn: budgetedFetch(base) },
    )
    const work = new AbortController()
    const claim = withInvocationSignal(work.signal, () => source.claim('ENG-42'))
    await mutationPending
    work.abort(new InvocationDeadlineError('work'))
    await expect(claim).rejects.toBeInstanceOf(InvocationDeadlineError)
    expect(requests).toHaveLength(3)
    expect(requests[2]?.body).toContain('issueUpdate')
    expect(requests[2]?.signal?.aborted).toBe(true)
  })
})
