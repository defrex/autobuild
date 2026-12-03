/**
 * `ab forge webhook [--rotate]` (SPEC §8.10): register or verify the
 * repository's hosted forge webhook. Fetches the endpoint and, once per key
 * generation, its signing key from the connected service's owner-only key
 * route; then either creates, verifies or repairs the hook through the forge
 * and requests a ping, or prints what to configure by hand.
 *
 * Every hook write carries a known signing key: a write with no key in hand
 * rotates first. A key revealed or rotated in this run is printed unless a
 * hook write with it succeeded, so no reveal is ever lost.
 */
import { join } from 'node:path'
import { loadConfig } from '../config/load'
import {
  findWebhookByUrl,
  webhookDrift,
  webhookKeyResponseSchema,
  type WebhookKeyResponse,
} from '../forge-signals/github'
import { isForgeWebhookDenied, isForgeWebhookSecretRequired } from '../ports/forge-failure'
import { createForge } from '../ports/forge/create'
import type { Forge, ForgeWebhook } from '../ports/types'
import type { Exec } from '../ports/workspace/git-worktree'
import { loadPlugins } from '../plugins/load'
import { storeCallerHeaders } from '../store/caller-attribution'
import {
  AUTOBUILD_VERSION,
  AUTOBUILD_VERSION_HEADER,
  REMOTE_STORE_PROTOCOL_VERSION,
  REMOTE_STORE_PROTOCOL_VERSION_HEADER,
} from '../store/remote/version'
import { connectedProject } from './connect'
import { ProjectCredentials } from './project-credentials'

export type FetchWebhookKey = (rotate: boolean) => Promise<WebhookKeyResponse>

export type WebhookRegistration =
  | { kind: 'managed'; outcome: 'created' | 'updated' | 'verified'; webhook: ForgeWebhook }
  | { kind: 'manual'; reason: string }

/** All of `ab forge webhook`'s decisions, over injected seams. */
export async function registerWebhook(opts: {
  fetchKey: FetchWebhookKey
  forge: Forge
  forgeName: string
  repo: string
  print: (line: string) => void
  rotate?: boolean
}): Promise<WebhookRegistration> {
  const { forge, print } = opts
  const info = await opts.fetchKey(opts.rotate === true)
  /** A key revealed in this run and not yet set on a hook. */
  let key = info.key
  let rotated = false
  const rotate = async () => {
    const next = await opts.fetchKey(true)
    if (next.key === undefined) throw new Error('The service did not reveal a rotated key')
    key = next.key
    rotated = true
    return next.key
  }
  const manual = (reason: string): WebhookRegistration => {
    printManual(print, info, key, reason)
    return { kind: 'manual', reason }
  }
  if (!forge.inspectWebhooks || !forge.ensureWebhook || !forge.pingWebhook)
    return manual(`forge \`${opts.forgeName}\` cannot manage webhooks`)
  try {
    return await managed()
  } catch (error) {
    // Never lose a key revealed in this run and not set on a hook.
    if (key !== undefined) {
      const message = error instanceof Error ? error.message : String(error)
      printManual(print, info, key, `registration failed (${message})`)
    }
    throw error
  }
  async function managed(): Promise<WebhookRegistration> {
    const inspection = await forge.inspectWebhooks!()
    if (inspection.access === 'denied')
      return manual(inspection.detail ?? 'the forge token cannot manage webhooks')
    const spec = { url: info.url, contentType: info.contentType, events: info.events }
    const hook = findWebhookByUrl(inspection.webhooks, info.url)
    // A newly revealed key cannot already be on the hook, so it is written.
    const write = hook === undefined || webhookDrift(hook, spec).length > 0 || key !== undefined
    if (write && key === undefined) await rotate()
    let result: Awaited<ReturnType<NonNullable<Forge['ensureWebhook']>>>
    try {
      try {
        result = await forge.ensureWebhook!(write ? { ...spec, secret: key } : spec)
      } catch (error) {
        // Only a hook that changed between inspection and write gets here.
        if (!isForgeWebhookSecretRequired(error) || key !== undefined) throw error
        result = await forge.ensureWebhook!({ ...spec, secret: await rotate() })
      }
    } catch (error) {
      if (isForgeWebhookDenied(error)) return manual(error.detail)
      throw error
    }
    if (result.outcome !== 'verified') key = undefined
    const line = `Webhook ${result.outcome} for ${opts.repo} (hook ${result.webhook.id}): ${result.webhook.url}`
    try {
      await forge.pingWebhook!(result.webhook.id)
    } catch (error) {
      if (isForgeWebhookDenied(error)) return manual(error.detail)
      print(line)
      const message = error instanceof Error ? error.message : String(error)
      throw new Error(`Webhook ${result.outcome}, but the ping request failed: ${message}`)
    }
    print(line)
    print('Ping requested; the service records it as forge.webhook-received.')
    if (result.outcome === 'updated' && rotated)
      print('Signing key rotated; the previous key keeps verifying deliveries for 24 hours.')
    if (info.refused.count > 0)
      print(
        `The service refused ${info.refused.count} unsigned or mis-signed deliveries` +
          `${info.refused.lastAt !== undefined ? ` (latest ${info.refused.lastAt})` : ''}; ` +
          'if the hook holds a stale secret, run ab forge webhook --rotate.',
      )
    return { kind: 'managed', outcome: result.outcome, webhook: result.webhook }
  }
}

function printManual(
  print: (line: string) => void,
  info: WebhookKeyResponse,
  key: string | undefined,
  reason: string,
): void {
  print(`Configure the webhook by hand: ${reason}.`)
  print(`Payload URL: ${info.url}`)
  print(`Content type: ${info.contentType}`)
  print('SSL verification: enabled')
  print(`Events: ${info.events.join(', ')}`)
  print(
    key !== undefined
      ? `Secret: ${key} (shown once; store it now)`
      : `Secret: already revealed${info.revealedAt !== null ? ` at ${info.revealedAt}` : ''}; ` +
          'run ab forge webhook --rotate for a new one (the previous key keeps verifying ' +
          'deliveries for 24 hours)',
  )
  print('Then run ab forge webhook again to verify, or watch for forge.webhook-received.')
}

/** The `ab forge webhook` command: connected project, owner credential, key
 * route and configured forge. */
export async function abForgeWebhook(opts: {
  cwd: string
  env: Record<string, string | undefined>
  exec: Exec
  print: (line: string) => void
  rotate?: boolean
  fetch?: (input: string, init?: RequestInit) => Promise<Response>
}): Promise<void> {
  const project = await connectedProject(opts)
  const service = project.service
  if (!service) throw new Error('No connected build service; run ab connect <url>')
  const token =
    new ProjectCredentials(opts.env).load(service, project.repo)?.token ??
    (opts.env.AB_TOKEN?.trim() || undefined)
  if (!token) throw new Error('Missing saved project credential; run ab connect')
  const fetchKey: FetchWebhookKey = async (rotate) => {
    let response: Response
    try {
      response = await (opts.fetch ?? fetch)(`${service}/webhooks/v1/key`, {
        method: 'POST',
        headers: {
          'content-type': 'application/json',
          authorization: `Bearer ${token}`,
          ...storeCallerHeaders(),
          [AUTOBUILD_VERSION_HEADER]: AUTOBUILD_VERSION,
          [REMOTE_STORE_PROTOCOL_VERSION_HEADER]: REMOTE_STORE_PROTOCOL_VERSION,
        },
        body: JSON.stringify({ version: 1, repo: project.repo, ...(rotate ? { rotate } : {}) }),
        signal: AbortSignal.timeout(15000),
        redirect: 'error',
      })
    } catch {
      throw new Error('Webhook key request failed')
    }
    if (!response.ok) {
      let detail = ''
      try {
        const body = (await response.json()) as { error?: unknown }
        if (typeof body.error === 'string' && body.error.length <= 200) detail = `: ${body.error}`
      } catch {
        // No server explanation.
      }
      throw new Error(`Webhook key request refused (${response.status})${detail}`)
    }
    const parsed = webhookKeyResponseSchema.safeParse(await response.json().catch(() => null))
    if (!parsed.success) throw new Error('Invalid webhook key response')
    return parsed.data
  }
  const config = await loadConfig(join(project.checkout, 'autobuild.toml'), () => {})
  const registry = await loadPlugins(config.plugins, project.checkout)
  const forge = await createForge({
    name: config.forge,
    registry,
    env: opts.env,
    repoRoot: project.checkout,
    exec: opts.exec,
  })
  await registerWebhook({
    fetchKey,
    forge,
    forgeName: config.forge,
    repo: project.repo,
    print: opts.print,
    ...(opts.rotate === true ? { rotate: true } : {}),
  })
}
