/**
 * GitHub #1508 (SPEC §8.10, RFC 0008 §6.3): a dispatcher on a hosted store
 * pings the repository's hosted webhook at most once a day. A durable
 * `dispatcher.webhook-ping-reserved` precedes every forge call, so a fresh
 * process (a hosted cron invocation) never repeats the ping within the day,
 * and a pass with the ping not due reads nothing more. In-memory: memory
 * store, fake forge, manual clock; each invocation is a fresh Dispatcher.
 */
import { describe, expect, test } from 'bun:test'
import { parseConfig } from '../config/load'
import { sequentialIds } from '../ids'
import { FakeForge } from '../ports/forge/fake'
import { FakeTicketSource } from '../ports/tickets/fake'
import { FakeWorkspaceProvider } from '../ports/workspace/fake'
import { Dispatcher } from '../processes/dispatcher'
import { MemoryBuildStore } from '../store/memory'
import type { BuildStore } from '../store/types'
import { manualClock } from '../testing/fixed'
import { measureStoreReads } from '../testing/reduced-read-budget'

const REPO = '/repos/origin'
const BASE = 'a'.repeat(40)
const ORIGIN = 'https://svc.example'
const HOOK_URL = `${ORIGIN}/webhooks/v1/github/${'e'.repeat(32)}`
const MINUTE = 60_000
const DAY = 24 * 60 * MINUTE
const CONFIG = parseConfig(`
[tickets]
source = "file"
readyState = "Ready"
`)

function harness(opts: { hook?: string } = {}) {
  const clock = manualClock()
  const backing = new MemoryBuildStore({ clock })
  /** When set, appends of the reservation type throw. */
  let failReservation = false
  const store: BuildStore = Object.create(backing)
  store.appendRepo = (async (...args: Parameters<BuildStore['appendRepo']>) => {
    if (failReservation && args[1].type === 'dispatcher.webhook-ping-reserved')
      throw new Error('store unavailable')
    return backing.appendRepo(...args)
  }) as BuildStore['appendRepo']
  const forge = new FakeForge({})
  forge.seedBranch('main', BASE)
  forge.webhooks.set('1', {
    id: '1',
    url: opts.hook ?? HOOK_URL,
    contentType: 'application/json',
    events: ['push'],
    active: true,
    sslVerification: true,
    secret: 'key',
  })
  const reservations = async () =>
    (await backing.getRepoEvents(REPO)).filter(
      (event) => event.type === 'dispatcher.webhook-ping-reserved',
    ).length
  /** Reservations durable when each ping was requested. */
  const reservedAtPing: number[] = []
  const ping = forge.pingWebhook.bind(forge)
  forge.pingWebhook = async (id) => {
    reservedAtPing.push(await reservations())
    return ping(id)
  }
  const ids = sequentialIds()
  const invoke = async (
    over: { webhookOrigin?: string | null; holdsRepoAuthority?: () => boolean } = {},
    advanceMs = MINUTE,
  ) => {
    await backing.ensureRepo(REPO)
    const before = await reservations()
    const inspections = forge.webhookInspections
    const pings = forge.webhookPings.length
    const dispatcher = new Dispatcher({
      store,
      tickets: new FakeTicketSource([]),
      workspaces: new FakeWorkspaceProvider(),
      forge,
      config: CONFIG,
      repo: REPO,
      exec: async () => ({ stdout: `${BASE}\trefs/heads/main\n`, stderr: '', exitCode: 0 }),
      launchRunner: async () => 'scheduled',
      ids,
      clock,
      ...(over.webhookOrigin === null ? {} : { webhookOrigin: over.webhookOrigin ?? ORIGIN }),
      ...(over.holdsRepoAuthority ? { holdsRepoAuthority: over.holdsRepoAuthority } : {}),
    })
    const report = await dispatcher.tick({ acceptNewWork: false })
    clock.advance(advanceMs)
    return {
      report,
      reserved: (await reservations()) - before,
      inspected: forge.webhookInspections - inspections,
      pinged: forge.webhookPings.length - pings,
    }
  }
  return {
    backing,
    forge,
    invoke,
    reservedAtPing,
    failReservation: (on: boolean) => {
      failReservation = on
    },
  }
}

const none = { reserved: 0, inspected: 0, pinged: 0 }
const once = { reserved: 1, inspected: 1, pinged: 1 }

describe('daily webhook ping', () => {
  test('reserves before pinging, then not again for a day across fresh processes', async () => {
    const h = harness()
    expect(await h.invoke()).toMatchObject(once)
    expect(h.reservedAtPing).toEqual([1])
    expect(await h.invoke({}, DAY - 2 * MINUTE)).toMatchObject(none)
    // Now one minute short of a day since the reservation.
    expect(await h.invoke()).toMatchObject(none)
    expect(await h.invoke()).toMatchObject(once)
    expect(h.reservedAtPing).toEqual([1, 2])
  })

  test('a failed reservation makes no forge call until one succeeds', async () => {
    const h = harness()
    h.failReservation(true)
    const failed = await h.invoke()
    expect(failed).toMatchObject(none)
    expect(failed.report.deferredDiagnostics.join('\n')).toContain(
      'webhook ping reservation failed: store unavailable',
    )
    expect(await h.invoke()).toMatchObject(none)
    h.failReservation(false)
    expect(await h.invoke()).toMatchObject(once)
    expect(await h.invoke()).toMatchObject(none)
  })

  test('lost authority reserves nothing and calls no forge', async () => {
    const h = harness()
    expect(await h.invoke({ holdsRepoAuthority: () => false })).toMatchObject(none)
  })

  test('a failed or refused ping still spends the day', async () => {
    const h = harness()
    h.forge.failNextWebhookPing('GitHub unavailable')
    expect(await h.invoke()).toMatchObject({ reserved: 1, inspected: 1, pinged: 0 })
    expect(await h.invoke()).toMatchObject(none)

    // A `public_repo` or fine-grained token: access unknown, the ping decides.
    const unknown = harness()
    unknown.forge.webhookAccess = 'unknown'
    expect(await unknown.invoke()).toMatchObject(once)
    const refused = harness()
    refused.forge.webhookAccess = 'unknown'
    refused.forge.denyWebhookWrites = true
    expect(await refused.invoke()).toMatchObject({ reserved: 1, inspected: 1, pinged: 0 })
    expect(await refused.invoke({}, DAY)).toMatchObject(none)
    expect(await refused.invoke()).toMatchObject({ reserved: 1, inspected: 1, pinged: 0 })
  })

  test('denied access, no hosted hook, or no hosted store sends no ping', async () => {
    const denied = harness()
    denied.forge.webhookAccess = 'denied'
    expect(await denied.invoke()).toMatchObject({ reserved: 1, inspected: 1, pinged: 0 })
    expect(await denied.invoke()).toMatchObject(none)

    const foreign = harness({ hook: 'https://other.example/webhooks/v1/github/x' })
    expect(await foreign.invoke()).toMatchObject({ reserved: 1, inspected: 1, pinged: 0 })

    const local = harness()
    expect(await local.invoke({ webhookOrigin: null })).toMatchObject(none)
  })

  test('a pass with the ping not due reads exactly what a pass without webhooks reads', async () => {
    const h = harness()
    await h.invoke()
    await h.invoke()
    await h.invoke({ webhookOrigin: null })
    const measure = async (webhookOrigin?: null) => {
      let result: Awaited<ReturnType<typeof h.invoke>> | undefined
      const metrics = await measureStoreReads(h.backing, async () => {
        result = await h.invoke(webhookOrigin === null ? { webhookOrigin } : {})
      })
      expect(result).toMatchObject(none)
      return { requests: metrics.requests, rows: metrics.rows, repoRows: metrics.repoRows }
    }
    const pinging = await measure()
    const plain = await measure(null)
    // The harness's own reservation count reads the repository log: once
    // before and once after each invocation, identically in both.
    expect(pinging).toEqual(plain)
  })
})
