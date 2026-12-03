import { describe, expect, test } from 'bun:test'
import type { EventWrite } from '../events/catalog'
import { DISPATCHER, KERNEL } from '../events/envelope'
import { MemoryBuildStore } from '../store/memory'
import type { ForgeWebhook } from '../ports/types'
import {
  findHostedWebhook,
  findWebhookByUrl,
  GITHUB_WEBHOOK_PATH,
  signalGitHubDelivery,
  verifyGitHubSignature,
  webhookDrift,
} from './github'

const REPO = 'acme/app'
const SHA = (char: string) => char.repeat(40)
const write = (type: string, payload: unknown, actor = DISPATCHER) =>
  ({ actor, type, payload }) as unknown as EventWrite

const body = (text: string) => new TextEncoder().encode(text)

describe('verifyGitHubSignature', () => {
  // GitHub's documented example: secret "It's a Secret to Everybody", body
  // "Hello, World!".
  const header = 'sha256=757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17'
  const secret = "It's a Secret to Everybody"

  test('accepts the documented vector under any listed key', () => {
    expect(verifyGitHubSignature([secret], body('Hello, World!'), header)).toBe(true)
    expect(verifyGitHubSignature(['other', secret], body('Hello, World!'), header)).toBe(true)
  })

  test('refuses a wrong key, a missing header and a malformed one', () => {
    expect(verifyGitHubSignature(['other'], body('Hello, World!'), header)).toBe(false)
    expect(verifyGitHubSignature([secret], body('Hello, World!'), null)).toBe(false)
    for (const bad of [header.toUpperCase(), header.slice(0, -2), `sha1=${header.slice(7)}`])
      expect(verifyGitHubSignature([secret], body('Hello, World!'), bad)).toBe(false)
  })
})

async function fixture() {
  const store = new MemoryBuildStore()
  const create = async (
    slug: string,
    opts: { base?: string; kind?: 'work' | 'node'; pr?: number; issue?: number } = {},
  ) => {
    await store.createBuild({
      slug,
      repo: REPO,
      branch: `ab/${slug}`,
      ticket: { source: 'github', id: String(opts.issue ?? 1000) },
      created: {
        actor: DISPATCHER,
        type: 'build.created',
        payload: {
          ticket: { source: 'github', id: String(opts.issue ?? 1000) },
          repo: REPO,
          baseBranch: opts.base ?? 'main',
          kind: opts.kind ?? 'work',
        },
      } as EventWrite<'build.created'>,
    })
    if (opts.pr !== undefined)
      await store.append(
        slug,
        write('pr.opened', {
          pr: { number: opts.pr, url: `https://example.invalid/${opts.pr}`, headSha: SHA('0') },
        }),
      )
  }
  const publish = (slug: string, sha: string) =>
    store.append(
      slug,
      write(
        'publication.requested',
        {
          operation: 'implement',
          branch: `ab/${slug}`,
          sha,
          base: SHA('0'),
          round: 1,
          artifact: { kind: 'implement-notes', rev: 0 },
        },
        KERNEL,
      ),
    )
  let delivery = 0
  const deliver = async (event: string, payload: unknown) => {
    const deliveryId = `d-${++delivery}`
    const { signaled } = await signalGitHubDelivery(store, REPO, { event, deliveryId, payload })
    const repoEvents = await store.getRepoEvents(REPO)
    expect(repoEvents.at(-1)).toMatchObject({
      type: 'forge.webhook-received',
      actor: { kind: 'ingester', source: 'github-webhook' },
      payload: { forge: 'github', event, deliveryId },
    })
    for (const slug of signaled)
      expect((await store.getEvents(slug)).at(-1)).toMatchObject({
        type: 'forge.signaled',
        payload: { deliveryId, event },
      })
    return signaled
  }
  const lastSubject = async (slug: string) =>
    (await store.getEvents(slug)).at(-1)?.payload as Record<string, unknown> | undefined
  return { store, create, publish, deliver, lastSubject }
}

const pr = (action: string, number: number, head = SHA('5')) => ({
  action,
  pull_request: { number, head: { sha: head } },
})

describe('signalGitHubDelivery', () => {
  test('each mapping row signals the builds it concerns', async () => {
    const { create, deliver, publish, lastSubject } = await fixture()
    await create('p7', { pr: 7, issue: 42 })
    await create('p8', { pr: 8, base: 'release' })
    await create('node', { kind: 'node' })
    await publish('p8', SHA('c'))

    for (const action of [
      'closed',
      'reopened',
      'edited',
      'synchronize',
      'ready_for_review',
      'converted_to_draft',
      'auto_merge_enabled',
      'auto_merge_disabled',
    ])
      expect(await deliver('pull_request', pr(action, 7))).toEqual(['p7'])
    expect(await lastSubject('p7')).toEqual({
      forge: 'github',
      deliveryId: 'd-8',
      event: 'pull_request',
      action: 'auto_merge_disabled',
      subject: { kind: 'pull-request', number: 7 },
    })
    for (const action of ['submitted', 'dismissed'])
      expect(await deliver('pull_request_review', pr(action, 8))).toEqual(['p8'])
    expect(
      await deliver('check_suite', { action: 'completed', check_suite: { head_sha: SHA('c') } }),
    ).toEqual(['p8'])
    expect((await lastSubject('p8'))?.subject).toEqual({ kind: 'commit', sha: SHA('c') })
    expect(await deliver('status', { sha: SHA('c'), state: 'success' })).toEqual(['p8'])
    expect(await deliver('issues', { action: 'labeled', issue: { number: 42 } })).toEqual(['p7'])
    expect((await lastSubject('p7'))?.subject).toEqual({
      kind: 'ticket',
      source: 'github',
      id: '42',
    })
    // A push signals builds targeting the branch and the build whose branch it is.
    expect(
      await deliver('push', { ref: 'refs/heads/main', after: SHA('d'), deleted: false }),
    ).toEqual(['node', 'p7'])
    expect(
      await deliver('push', { ref: 'refs/heads/ab/node', after: SHA('e'), deleted: false }),
    ).toEqual(['node'])
    expect((await lastSubject('node'))?.subject).toEqual({
      kind: 'branch',
      branch: 'ab/node',
      sha: SHA('e'),
    })
  })

  test('unlisted actions, pings and tag pushes record the delivery and signal nothing', async () => {
    const { create, deliver } = await fixture()
    await create('p7', { pr: 7, issue: 42 })
    expect(await deliver('pull_request', pr('opened', 7))).toEqual([])
    expect(
      await deliver('check_suite', { action: 'requested', check_suite: { head_sha: SHA('0') } }),
    ).toEqual([])
    expect(await deliver('issues', { action: 'opened', issue: { number: 42 } })).toEqual([])
    expect(await deliver('ping', { zen: 'Keep it logically awesome.' })).toEqual([])
    expect(await deliver('push', { ref: 'refs/tags/v1', after: SHA('d'), deleted: false })).toEqual(
      [],
    )
    expect(await deliver('pull_request', { action: 'closed' })).toEqual([])
  })

  test('a merge group signals every PR build targeting its base, and only those', async () => {
    const { create, deliver } = await fixture()
    await create('p1', { pr: 1 })
    await create('p2', { pr: 2 })
    await create('p3', { pr: 3, base: 'release' })
    await create('b4')
    for (const action of ['checks_requested', 'destroyed'])
      expect(
        await deliver('merge_group', {
          action,
          merge_group: {
            head_sha: SHA('a'),
            head_ref: 'refs/heads/gh-readonly-queue/main/pr-1-abc',
            base_ref: 'refs/heads/main',
            base_sha: SHA('b'),
          },
        }),
      ).toEqual(['p1', 'p2'])
  })

  test('the kernel’s own publications signal nothing, however late they arrive', async () => {
    const { store, create, publish, deliver } = await fixture()
    await create('own', { pr: 7 })
    await create('sibling')
    await publish('own', SHA('a'))
    await publish('own', SHA('b'))
    // The delivery for the earlier publication arrives after the later one.
    expect(
      await deliver('push', { ref: 'refs/heads/main', after: SHA('a'), deleted: false }),
    ).toEqual(['sibling'])
    expect(await deliver('pull_request', pr('synchronize', 7, SHA('a')))).toEqual([])
    expect(await deliver('pull_request', pr('synchronize', 7, SHA('f')))).toEqual(['own'])

    // An observed head the kernel did not publish is still someone else's push.
    await store.append(
      'own',
      write(
        'reconcile.rewritten',
        {
          id: 'rw',
          attempt: 1,
          branch: 'ab/own',
          oldHead: SHA('b'),
          oldBase: SHA('0'),
          targetBase: SHA('1'),
          changeSha: SHA('2'),
          workspaceHead: SHA('3'),
          localBranchHead: SHA('3'),
          headSha: SHA('3'),
          observedHead: SHA('9'),
          conflicted: false,
          archives: [],
        },
        KERNEL,
      ),
    )
    expect((await store.listWorkBuilds(REPO, { prNumber: 7 }))[0]?.headSha).toBe(SHA('9'))
    expect(await deliver('pull_request', pr('synchronize', 7, SHA('9')))).toEqual(['own'])

    // A node's own rewrite is not signaled to the node.
    await create('node', { kind: 'node' })
    await store.append('node', write('node.opened', { sha: SHA('6') }))
    await store.append(
      'node',
      write('node.rewritten', { id: 'tx', previous: SHA('6'), head: SHA('7') }, KERNEL),
    )
    expect(
      await deliver('push', { ref: 'refs/heads/ab/node', after: SHA('7'), deleted: false }),
    ).toEqual([])
  })
})

describe('webhook matching', () => {
  const ORIGIN = 'https://svc.example'
  const hook = (url: string, over: Partial<ForgeWebhook> = {}): ForgeWebhook => ({
    id: url,
    url,
    contentType: 'application/json',
    events: ['push', 'issues'],
    active: true,
    sslVerification: true,
    ...over,
  })
  const ours = `${ORIGIN}${GITHUB_WEBHOOK_PATH}${'e'.repeat(32)}`

  test('by exact URL, and hosted hooks by origin plus the GitHub route', () => {
    const hooks = [
      hook('https://other.example/webhooks/v1/github/x'),
      hook(`${ORIGIN}/webhooks/v1/other/x`),
      hook(ours),
    ]
    expect(findWebhookByUrl(hooks, ours)?.url).toBe(ours)
    expect(findWebhookByUrl(hooks, `${ours}/`)).toBeUndefined()
    expect(findHostedWebhook(hooks, ORIGIN)?.url).toBe(ours)
    expect(findHostedWebhook(hooks.slice(0, 2), ORIGIN)).toBeUndefined()
  })

  test('drift compares events as sets and names each difference', () => {
    const spec = { url: ours, contentType: 'application/json' as const, events: ['issues', 'push'] }
    expect(webhookDrift(hook(ours), spec)).toEqual([])
    expect(webhookDrift(hook(ours, { events: ['push'] }), spec)).toEqual(['events'])
    expect(webhookDrift(hook(ours, { events: ['push', 'issues', 'status'] }), spec)).toEqual([
      'events',
    ])
    expect(
      webhookDrift(
        hook(ours, {
          active: false,
          contentType: 'application/x-www-form-urlencoded',
          sslVerification: false,
        }),
        spec,
      ),
    ).toEqual(['active', 'contentType', 'sslVerification'])
  })
})
