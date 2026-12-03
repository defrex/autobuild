import { describe, expect, test } from 'bun:test'
import { GITHUB_WEBHOOK_EVENTS, type WebhookKeyResponse } from '../forge-signals/github'
import { FakeForge } from '../ports/forge/fake'
import type { Forge } from '../ports/types'
import { registerWebhook } from './forge-webhook'

const URL_ = 'https://svc.example/webhooks/v1/github/endpoint'
const EVENTS = [...GITHUB_WEBHOOK_EVENTS]

/** The key route: reveals `initial` once (when given), and a fresh key on
 * every rotation. */
function keyRoute(initial?: string) {
  const calls: boolean[] = []
  let generation = 1
  let unrevealed = initial
  const refused = { count: 0 } as WebhookKeyResponse['refused']
  const fetchKey = async (rotate: boolean): Promise<WebhookKeyResponse> => {
    calls.push(rotate)
    if (rotate) unrevealed = `rotated-${++generation}`
    const key = unrevealed
    unrevealed = undefined
    return {
      version: 1,
      url: URL_,
      contentType: 'application/json',
      events: EVENTS,
      generation,
      revealedAt: '2026-12-01T00:00:00.000Z',
      refused,
      ...(key !== undefined ? { key } : {}),
    }
  }
  return { calls, fetchKey, refused }
}

function seedHook(forge: FakeForge, events: string[] = EVENTS) {
  forge.webhooks.set('1', {
    id: '1',
    url: URL_,
    contentType: 'application/json',
    events,
    active: true,
    sslVerification: true,
    secret: 'old',
  })
}

async function run(forge: Forge, route = keyRoute(), rotate = false) {
  const out: string[] = []
  const result = await registerWebhook({
    fetchKey: route.fetchKey,
    forge,
    forgeName: forge.name,
    repo: 'https://github.com/acme/app',
    print: (line) => out.push(line),
    rotate,
  })
  return { result, out: out.join('\n'), calls: route.calls }
}

describe('ab forge webhook decisions', () => {
  test('a forge without webhook capabilities, or a denied token, gets manual setup', async () => {
    const { inspectWebhooks: _i, ensureWebhook: _e, pingWebhook: _p, ...rest } = new FakeForge({})
    const bare = { ...rest, name: 'local-git' } as unknown as Forge
    const plain = await run(bare, keyRoute('first-key'))
    expect(plain.result).toEqual({
      kind: 'manual',
      reason: 'forge `local-git` cannot manage webhooks',
    })
    expect(plain.out).toContain(`Payload URL: ${URL_}`)
    expect(plain.out).toContain('Content type: application/json')
    expect(plain.out).toContain(`Events: ${EVENTS.join(', ')}`)
    expect(plain.out.match(/first-key/g)).toHaveLength(1)

    const forge = new FakeForge({})
    forge.webhookAccess = 'denied'
    const denied = await run(forge)
    expect(denied.result.kind).toBe('manual')
    expect(denied.calls).toEqual([false])
    expect(denied.out).toContain('ab forge webhook --rotate')
  })

  test('with no key in hand, a create or repair rotates once and writes the new key', async () => {
    const absent = new FakeForge({})
    const created = await run(absent)
    expect(created.result).toMatchObject({ kind: 'managed', outcome: 'created' })
    expect(created.calls).toEqual([false, true])
    expect(absent.webhookWrites).toEqual([{ kind: 'create', id: '1', secret: 'rotated-2' }])
    expect(absent.webhookPings).toEqual(['1'])
    expect(created.out).not.toContain('rotated-2')

    const drifted = new FakeForge({})
    seedHook(drifted, ['push'])
    const updated = await run(drifted)
    expect(updated.result).toMatchObject({ outcome: 'updated' })
    expect(drifted.webhookWrites).toEqual([{ kind: 'update', id: '1', secret: 'rotated-2' }])
    expect(updated.out).toContain('Signing key rotated')
    expect(updated.out).not.toContain('rotated-2')
  })

  test('a matching hook is verified with no write and no rotation, then pinged', async () => {
    const forge = new FakeForge({})
    seedHook(forge, [...EVENTS].reverse())
    const route = keyRoute()
    route.refused.count = 3
    route.refused.lastAt = '2026-12-02T00:00:00.000Z'
    const verified = await run(forge, route)
    expect(verified.result).toMatchObject({ outcome: 'verified' })
    expect(verified.calls).toEqual([false])
    expect(forge.webhookWrites).toEqual([])
    expect(forge.webhookPings).toEqual(['1'])
    expect(verified.out).toContain('refused 3')
    expect(verified.out).toContain('--rotate')
  })

  test('a revealed key is written to an existing hook; --rotate asks for a new one', async () => {
    const forge = new FakeForge({})
    seedHook(forge)
    const revealed = await run(forge, keyRoute('first-key'))
    expect(revealed.result).toMatchObject({ outcome: 'updated' })
    expect(forge.webhookWrites).toEqual([{ kind: 'update', id: '1', secret: 'first-key' }])
    expect(revealed.out).not.toContain('first-key')
    expect(revealed.out).not.toContain('Signing key rotated')

    const rotated = await run(forge, keyRoute(), true)
    expect(rotated.calls).toEqual([true])
    expect(forge.webhookWrites.at(-1)).toEqual({ kind: 'update', id: '1', secret: 'rotated-2' })
  })

  test('a token whose access is unknown is tried; a refused write prints the rotated key', async () => {
    const allowed = new FakeForge({})
    allowed.webhookAccess = 'unknown'
    const created = await run(allowed)
    expect(created.result).toMatchObject({ kind: 'managed', outcome: 'created' })
    expect(allowed.webhookPings).toEqual(['1'])
    expect(created.out).not.toContain('Configure the webhook by hand')

    const refused = new FakeForge({})
    refused.webhookAccess = 'unknown'
    refused.denyWebhookWrites = true
    const manual = await run(refused)
    expect(manual.result.kind).toBe('manual')
    expect(manual.out).toContain('Secret: rotated-2 (shown once; store it now)')
  })

  test('a hook that changed after inspection is written after one rotation', async () => {
    const forge = new FakeForge({})
    seedHook(forge)
    const inspect = forge.inspectWebhooks.bind(forge)
    forge.inspectWebhooks = async () => {
      const inspection = await inspect()
      forge.webhooks.get('1')!.events = ['push']
      return inspection
    }
    const raced = await run(forge)
    expect(raced.result).toMatchObject({ outcome: 'updated' })
    expect(raced.calls).toEqual([false, true])
    expect(forge.webhookWrites).toEqual([{ kind: 'update', id: '1', secret: 'rotated-2' }])
  })

  test('a failed ping names the outcome; a failure before any write keeps the key', async () => {
    const forge = new FakeForge({})
    forge.failNextWebhookPing('GitHub unavailable')
    await expect(run(forge)).rejects.toThrow(
      'Webhook created, but the ping request failed: GitHub unavailable',
    )

    const broken = new FakeForge({})
    broken.inspectWebhooks = async () => {
      throw new Error('GitHub unavailable')
    }
    const out: string[] = []
    await expect(
      registerWebhook({
        fetchKey: keyRoute('first-key').fetchKey,
        forge: broken,
        forgeName: 'github',
        repo: 'acme/app',
        print: (line) => out.push(line),
      }),
    ).rejects.toThrow('GitHub unavailable')
    expect(out.join('\n')).toContain('Secret: first-key (shown once; store it now)')
  })
})
