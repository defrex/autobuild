import { describe, expect, test } from 'bun:test'
import { createHmac } from 'node:crypto'
import type { WebhookKeyFetch, WebhookKeys } from '@defrex/autobuild-postgres-store/webhook-keys'
import { WEBHOOK_PREVIOUS_KEY_GRACE_MS } from '@defrex/autobuild/forge-signals'
import { ProjectSecretError } from '@defrex/autobuild/project-secrets'
import {
  AUTOBUILD_VERSION,
  AUTOBUILD_VERSION_HEADER,
  REMOTE_STORE_PROTOCOL_VERSION,
  REMOTE_STORE_PROTOCOL_VERSION_HEADER,
} from '@defrex/autobuild/remote-store'
import { MemoryBuildStore } from '@defrex/autobuild/plugin-sdk'
import type { MachineAuth, MachinePrincipal } from './machine-auth'
import { githubWebhookHandler, webhookKeyHandler } from './webhooks'

const REPO = 'https://github.com/acme/hooked'
const ENDPOINT = 'e'.repeat(32)
const ORIGIN = 'https://autobuild.example'

/** The reveal-once contract over memory, as the Postgres store keeps it. */
function memoryKeys(clock: { now: number }) {
  let generation = 0
  let current = ''
  let previous: { key: string; until: number } | undefined
  let revealedAt: string | null = null
  const refused = { count: 0 } as { count: number; lastAt?: string }
  let serial = 0
  const answer = (key?: string): WebhookKeyFetch => ({
    endpoint: ENDPOINT,
    generation,
    revealedAt,
    refused: { ...refused },
    ...(key !== undefined ? { key } : {}),
  })
  const keys: WebhookKeys & { unavailable: boolean } = {
    unavailable: false,
    async fetch(_repo, opts = {}) {
      if (keys.unavailable) throw new ProjectSecretError('key-unavailable')
      const at = new Date(clock.now).toISOString()
      if (generation === 0 || opts.rotate) {
        if (generation > 0)
          previous = { key: current, until: clock.now + WEBHOOK_PREVIOUS_KEY_GRACE_MS }
        generation += 1
        current = `key-${++serial}`
        revealedAt = opts.rotate ? at : null
        if (opts.rotate) return answer(current)
      }
      if (revealedAt !== null) return answer()
      revealedAt = at
      return answer(current)
    },
    async resolve(endpoint) {
      if (endpoint !== ENDPOINT || generation === 0) return null
      return {
        repo: REPO,
        keys: [current, ...(previous && previous.until > clock.now ? [previous.key] : [])],
      }
    },
    async refuse() {
      refused.count += 1
      refused.lastAt = new Date(clock.now).toISOString()
    },
    async close() {},
  }
  return keys
}

const owner = (overrides: Partial<MachinePrincipal> = {}): MachinePrincipal =>
  ({
    kind: 'project',
    repo: REPO,
    user: 'owner',
    credential: { purpose: 'project-owner' },
    ...overrides,
  }) as MachinePrincipal

function keyRoute(principal: () => MachinePrincipal, keys: WebhookKeys, member = true) {
  const auth: MachineAuth = { authenticate: async () => principal() }
  const handler = webhookKeyHandler({
    auth: () => auth,
    canAccess: async () => member,
    keys: async () => keys,
    origin: () => ORIGIN,
  })
  return async (body: unknown, headers: Record<string, string> = {}) => {
    const response = await handler(
      new Request(`${ORIGIN}/webhooks/v1/key`, {
        method: 'POST',
        headers: {
          [AUTOBUILD_VERSION_HEADER]: AUTOBUILD_VERSION,
          [REMOTE_STORE_PROTOCOL_VERSION_HEADER]: REMOTE_STORE_PROTOCOL_VERSION,
          ...headers,
        },
        body: JSON.stringify(body),
      }),
    )
    expect(response.headers.get('cache-control')).toBe('no-store')
    return { status: response.status, body: (await response.json()) as Record<string, unknown> }
  }
}

describe('webhook key route', () => {
  test('reveals the key once per generation; rotation reveals a new one once', async () => {
    const keys = memoryKeys({ now: Date.parse('2026-12-01T00:00:00.000Z') })
    const fetch = keyRoute(owner, keys)
    const first = await fetch({ version: 1, repo: REPO })
    expect(first).toMatchObject({
      status: 200,
      body: {
        version: 1,
        url: `${ORIGIN}/webhooks/v1/github/${ENDPOINT}`,
        contentType: 'application/json',
        generation: 1,
        key: 'key-1',
        refused: { count: 0 },
      },
    })
    expect((first.body.events as string[]).toSorted()).toEqual([
      'check_suite',
      'issues',
      'merge_group',
      'pull_request',
      'pull_request_review',
      'push',
      'status',
    ])
    const second = await fetch({ version: 1, repo: REPO })
    expect(second.body.key).toBeUndefined()
    expect(second.body.revealedAt).toBe('2026-12-01T00:00:00.000Z')
    const rotated = await fetch({ version: 1, repo: REPO, rotate: true })
    expect(rotated.body).toMatchObject({ generation: 2, key: 'key-2' })
    expect((await fetch({ version: 1, repo: REPO })).body.key).toBeUndefined()
  })

  test('refuses non-owners, other projects, foreign clients and an unavailable cipher', async () => {
    const keys = memoryKeys({ now: 0 })
    const valid = { version: 1, repo: REPO }
    const dispatcher = () =>
      owner({ credential: { purpose: 'dispatcher' } } as Partial<MachinePrincipal>)
    expect((await keyRoute(dispatcher, keys)(valid)).status).toBe(403)
    expect((await keyRoute(owner, keys, false)(valid)).status).toBe(403)
    expect(
      (await keyRoute(owner, keys)({ version: 1, repo: 'https://github.com/acme/other' })).status,
    ).toBe(403)
    expect(
      (await keyRoute(owner, keys)(valid, { [AUTOBUILD_VERSION_HEADER]: '0.0.1' })).status,
    ).toBe(409)
    expect((await keyRoute(owner, keys)({ ...valid, extra: true })).status).toBe(400)
    keys.unavailable = true
    expect((await keyRoute(owner, keys)(valid)).status).toBe(503)
  })
})

describe('GitHub delivery route', () => {
  const sign = (key: string, body: string) =>
    `sha256=${createHmac('sha256', key).update(body).digest('hex')}`

  async function fixture(maxBytes?: number) {
    const clock = { now: Date.parse('2026-12-01T00:00:00.000Z') }
    const keys = memoryKeys(clock)
    const key = (await keys.fetch(REPO)).key!
    const store = new MemoryBuildStore()
    await store.createBuild({
      slug: 'p7',
      repo: REPO,
      created: {
        actor: { kind: 'dispatcher' },
        type: 'build.created',
        payload: {
          ticket: { source: 'github', id: '1' },
          repo: REPO,
          baseBranch: 'main',
          kind: 'work',
        },
      },
    })
    await store.append('p7', {
      actor: { kind: 'dispatcher' },
      type: 'pr.opened',
      payload: { pr: { number: 7, url: 'https://example.invalid/7', headSha: 'a'.repeat(40) } },
    })
    const handler = githubWebhookHandler({
      keys: async () => keys,
      store: async () => store,
      ...(maxBytes !== undefined ? { maxBytes } : {}),
    })
    const body = JSON.stringify({
      action: 'closed',
      pull_request: { number: 7, head: { sha: 'b'.repeat(40) } },
    })
    const deliver = async (
      opts: {
        endpoint?: string
        signature?: string | null
        contentType?: string
        body?: string
      } = {},
    ) => {
      const text = opts.body ?? body
      const headers: Record<string, string> = {
        'content-type': opts.contentType ?? 'application/json',
        'x-github-event': 'pull_request',
        'x-github-delivery': 'd-1',
      }
      const signature = opts.signature === undefined ? sign(key, text) : opts.signature
      if (signature !== null) headers['x-hub-signature-256'] = signature
      const response = await handler(
        new Request(`${ORIGIN}/webhooks/v1/github/${opts.endpoint ?? ENDPOINT}`, {
          method: 'POST',
          headers,
          body: text,
        }),
      )
      return { status: response.status, body: await response.json() }
    }
    const signals = async () =>
      (await store.getEvents('p7')).filter((event) => event.type === 'forge.signaled').length
    const refused = async () => (await keys.fetch(REPO)).refused.count
    return { clock, keys, key, store, body, deliver, sign, signals, refused }
  }

  test('a signed delivery signals its builds and records the delivery', async () => {
    const f = await fixture()
    expect(await f.deliver()).toEqual({ status: 200, body: { signaled: 1 } })
    expect(await f.signals()).toBe(1)
    expect((await f.store.getRepoEvents(REPO)).map((event) => event.type)).toEqual([
      'forge.webhook-received',
    ])
  })

  test('unsigned and mismatched deliveries are refused, counted and append nothing', async () => {
    const f = await fixture()
    expect((await f.deliver({ signature: null })).status).toBe(401)
    expect((await f.deliver({ signature: f.sign('wrong', f.body) })).status).toBe(401)
    expect(await f.refused()).toBe(2)
    expect(await f.signals()).toBe(0)
    expect(await f.store.getRepo(REPO)).toBeNull()
    // Unknown endpoints and oversize bodies are not counted.
    expect((await f.deliver({ endpoint: 'x'.repeat(32) })).status).toBe(404)
    expect((await f.deliver({ endpoint: 'short' })).status).toBe(404)
    const small = await fixture(16)
    expect((await small.deliver()).status).toBe(413)
    expect(await small.refused()).toBe(0)
    expect(await f.refused()).toBe(2)
  })

  test('form-encoded and unparseable bodies are rejected without a signal', async () => {
    const f = await fixture()
    const form = 'payload=%7B%7D'
    expect(
      (await f.deliver({ body: form, contentType: 'application/x-www-form-urlencoded' })).status,
    ).toBe(415)
    expect((await f.deliver({ body: '{not json' })).status).toBe(400)
    expect(await f.signals()).toBe(0)
  })

  test('the previous key verifies inside its rotation window and not after', async () => {
    const f = await fixture()
    await f.keys.fetch(REPO, { rotate: true })
    expect((await f.deliver({ signature: f.sign(f.key, f.body) })).status).toBe(200)
    f.clock.now += WEBHOOK_PREVIOUS_KEY_GRACE_MS
    expect((await f.deliver({ signature: f.sign(f.key, f.body) })).status).toBe(401)
  })
})
