import type { RefreshScheduler } from './dashboard/refresh'
import type { Exec } from '../ports/workspace/git-worktree'
import { withSessionlessStore, type StoreOpener } from './store-opening'
import { WebModelHub } from '../web/hub'
import { WebAnalyticsSource } from '../web/analytics-source'
import { loopbackHosts, type WebAnalyticsPort } from '../web/http'
import { repositoryLabel } from '../web/page'
import { readOnlyStore } from '../web/read-only'
import { OverviewFrameSource } from '../web/overview-source'
import { parseWebPort as parseOptionPort, DEFAULT_WEB_HOST, isLoopbackHost } from '../web/options'
import { startWebServer, type StartedWebServer, type WebServerStarter } from '../web/server'
import { parseArgs, stringFlag } from './args'
import {
  publishWebRuntimeRecord,
  WEB_STATUS_USAGE,
  type WebRuntimeHandle,
  type WebRuntimePort,
} from './web-runtime'

export const WEB_USAGE = `usage: ab web [--port <n>] [--host <addr>] [--json] [--store <ref>] | ${WEB_STATUS_USAGE.slice('usage: '.length)}`

export { DEFAULT_WEB_HOST, isLoopbackHost } from '../web/options'

/** Parse `--port` for `ab web`: an integer from 0 to 65535; 0 lets the OS choose. */
export function parseWebPort(value: string | undefined, usage: string = WEB_USAGE): number {
  return parseOptionPort(value, usage)
}

export type WebCommand =
  | {
      command: 'serve'
      port: number
      host: string | undefined
      json: boolean
      storeRef: string | undefined
    }
  | { command: 'status'; json: boolean; storeRef: string | undefined }

/** Route `ab web`'s arguments: `status`, or the serving form. `status` takes
 * neither `--port` nor `--host`, and any other positional is a usage error. */
export function parseWebCommand(rest: readonly string[]): WebCommand {
  if (rest[0] === 'status') {
    const parsed = parseArgs(rest.slice(1), { json: 'boolean', store: 'value' }, WEB_STATUS_USAGE)
    if (parsed.positionals.length > 0) throw new Error(WEB_STATUS_USAGE)
    return {
      command: 'status',
      json: parsed.flags.has('json'),
      storeRef: stringFlag(parsed, 'store'),
    }
  }
  const parsed = parseArgs(
    rest,
    { port: 'value', host: 'value', json: 'boolean', store: 'value' },
    WEB_USAGE,
  )
  if (parsed.positionals.length > 0) throw new Error(WEB_USAGE)
  return {
    command: 'serve',
    port: parseWebPort(stringFlag(parsed, 'port')),
    host: stringFlag(parsed, 'host'),
    json: parsed.flags.has('json'),
    storeRef: stringFlag(parsed, 'store'),
  }
}

export interface ServeRepositoryWebOpts {
  hub: WebModelHub
  repo: string
  host?: string
  port: number
  json: boolean
  /** The command naming the server in its announcement, warnings and errors. */
  command: string
  /** Print the URL line: the JSON `{"url":…}` with `json`, prose otherwise. */
  announce: boolean
  stdout: (line: string) => void
  stderr: (line: string) => void
  /** Test seam; defaults to binding a real socket. */
  start?: WebServerStarter
  /** The analytics routes' reads; undefined answers 503. */
  analytics?: () => WebAnalyticsPort | undefined
  /** Runs once bound, before the announcement, so whatever it publishes
   * (the local runtime record) exists by the time the URL is printed. */
  onBound?: (server: StartedWebServer) => void
}

/** Bind the web server over `hub`, warn when `--host` widened it beyond
 * loopback, and announce its URL. Shared by `ab web` and `ab dispatch --web`. */
export async function serveRepositoryWeb(opts: ServeRepositoryWebOpts): Promise<StartedWebServer> {
  const hostname = opts.host ?? DEFAULT_WEB_HOST
  const widened = opts.host !== undefined && !isLoopbackHost(opts.host)
  const label = repositoryLabel(opts.repo)
  const server = await (opts.start ?? startWebServer)({
    hub: opts.hub,
    repositoryLabel: label,
    allowedHosts: widened ? 'any' : loopbackHosts(hostname),
    hostname,
    port: opts.port,
    command: opts.command,
    ...(opts.analytics !== undefined ? { analytics: opts.analytics } : {}),
  })
  opts.onBound?.(server)
  if (widened)
    opts.stderr(
      `${opts.command}: --host ${hostname} serves beyond loopback with no access control; anyone who can reach port ${server.port} can read this repository's builds, tickets and escalations.`,
    )
  if (opts.announce)
    opts.stdout(
      opts.json
        ? JSON.stringify({ url: server.url })
        : `${opts.command}: serving ${label} at ${server.url}`,
    )
  return server
}

export interface AbWebOpts {
  targetRepo: string
  env: Record<string, string | undefined>
  exec: Exec
  stdout: (line: string) => void
  stderr: (line: string) => void
  port?: number
  host?: string
  json: boolean
  storeRef?: string
  openStore?: StoreOpener
  /** Stops the server; without one it serves until the process ends. */
  signal?: AbortSignal
  scheduler?: RefreshScheduler
  /** Observes the running hub, for tests. */
  onListening?: (server: { url: string; hub: WebModelHub }) => void
  /** Test seam for the local web runtime record; defaults to the filesystem. */
  runtime?: WebRuntimePort
}

/**
 * `ab web`: serve the read-only web UI for this repository's builds. It
 * appends nothing, takes no dispatcher lease and registers no operator
 * presence; the store it holds refuses every write. While it serves, its
 * `<localStateRoot>/web/<pid>.json` record makes it discoverable through
 * `ab web status`; the record goes before the port closes.
 */
export async function abWeb(opts: AbWebOpts): Promise<void> {
  await withSessionlessStore(
    {
      targetRepo: opts.targetRepo,
      env: opts.env,
      exec: opts.exec,
      ...(opts.storeRef !== undefined ? { storeRef: opts.storeRef } : {}),
      ...(opts.openStore !== undefined ? { openStore: opts.openStore } : {}),
    },
    async ({ store, repo, localStateRoot }) => {
      const reader = readOnlyStore(store)
      const hub = new WebModelHub({
        source: new OverviewFrameSource(reader, repo),
        networkReads: store.networkReads === true,
        ...(opts.scheduler !== undefined ? { scheduler: opts.scheduler } : {}),
        onError: (error) =>
          opts.stderr(
            `ab web: store read failed: ${error instanceof Error ? error.message : error}`,
          ),
      })
      const analytics = new WebAnalyticsSource(reader, repo)
      let record: WebRuntimeHandle | undefined
      const server = await serveRepositoryWeb({
        hub,
        repo,
        analytics: () => analytics,
        ...(opts.host !== undefined ? { host: opts.host } : {}),
        port: opts.port ?? 0,
        json: opts.json,
        command: 'ab web',
        announce: true,
        stdout: opts.stdout,
        stderr: opts.stderr,
        onBound: (bound) => {
          record = publishWebRuntimeRecord({
            localStateRoot,
            fields: {
              url: bound.url,
              host: opts.host ?? DEFAULT_WEB_HOST,
              port: bound.port,
              launcherPid: null,
              kind: 'web',
              repo,
            },
            command: 'ab web',
            stderr: opts.stderr,
            ...(opts.runtime !== undefined ? { port: opts.runtime } : {}),
          })
        },
      })
      try {
        opts.onListening?.({ url: server.url, hub })
        await untilAborted(opts.signal)
      } finally {
        record?.remove()
        await server.stop()
        hub.close()
      }
    },
  )
}

function untilAborted(signal: AbortSignal | undefined): Promise<void> {
  if (signal === undefined) return new Promise(() => {})
  if (signal.aborted) return Promise.resolve()
  return new Promise((resolve) => signal.addEventListener('abort', () => resolve(), { once: true }))
}
