import type { BuildStore } from '../store/types'
import { WebAnalyticsSource } from '../web/analytics-source'
import { readOnlyStore } from '../web/read-only'
import { WebModelHub } from '../web/hub'
import { OverviewFrameSource } from '../web/overview-source'
import type { WebFrameSource } from '../web/protocol'
import { WebPortInUseError, type StartedWebServer, type WebServerStarter } from '../web/server'
import type { RefreshScheduler } from './dashboard/refresh'
import type { DispatchWebArgs } from './dispatch-args'
import { launchContext } from './dispatch-launch-contract'
import { DEFAULT_WEB_HOST, serveRepositoryWeb } from './web'
import { publishWebRuntimeRecord, type WebRuntimeHandle, type WebRuntimePort } from './web-runtime'

/** How long a successor generation waits for its predecessor to free the port. */
export const SUCCESSOR_BIND_RETRY_MS = 100
export const SUCCESSOR_BIND_ATTEMPTS = 100

/**
 * The web UI a dispatcher serves in process (`ab dispatch --web`): the same
 * pull hub and overview source as `ab web`, over the store the dispatcher
 * attaches once it is open. Until then it serves no frame and reads nothing.
 *
 * The hub's refresh loop exists only while a browser is connected, so with
 * none it adds no store reads to dispatch. While one is, every open tab
 * shares `ab web`'s bounded reads: the change position on an unchanged poll,
 * the roster and escalation rollups on a cold start, and the builds the
 * changed-builds feed names afterwards. Analytics and timeline requests are
 * explicit reads through the attached store.
 *
 * A checkout-scoped dispatcher publishes `<localStateRoot>/web/<pid>.json`
 * once it holds the port and removes it first thing in `close()`, so a
 * hot-upgrade successor's record replaces its predecessor's on the same port.
 */
export interface DispatchWeb {
  hub: WebModelHub
  url: string
  /** Serve the overview and analytics over `store`, once it is open. Until
   * then the frame stream is silent and analytics answer 503. A later call
   * with another store replaces it and cold-starts the overview once. */
  attachStore(store: BuildStore): void
  /** Remove the runtime record, stop the server and drop every connection.
   * Idempotent. */
  close(): Promise<void>
}

export interface StartDispatchWebOpts {
  options: DispatchWebArgs
  repo: string
  env: Record<string, string | undefined>
  stdout: (line: string) => void
  stderr: (line: string) => void
  start?: WebServerStarter
  sleep?: (ms: number) => Promise<void>
  /** Publish the local web runtime record under this state root. Unset for
   * origin-mode dispatch, which has no checkout. */
  record?: { localStateRoot: string; kind: 'dispatch' | 'viewer' }
  /** Test seam for the runtime record; defaults to the filesystem. */
  runtime?: WebRuntimePort
  /** Test seams: the hub's refresh timers and the overview's capacity clock. */
  scheduler?: RefreshScheduler
  clock?: () => Date
}

/** The overview over whichever store is attached; no frame and no read
 * before one is. */
class AttachableOverviewSource implements WebFrameSource {
  private current: OverviewFrameSource | undefined

  attach(source: OverviewFrameSource): void {
    this.current = source
  }

  detach(): void {
    this.current = undefined
  }

  read(admitted?: () => boolean): ReturnType<WebFrameSource['read']> {
    return this.current?.read(admitted) ?? Promise.resolve(undefined)
  }
}

/**
 * Bind the dispatcher's web server. A first generation fails on a taken port,
 * before it takes the repository lease. A successor generation already holds
 * the lease from preflight, so it waits for its predecessor to free the
 * pinned port and, if it never does, keeps dispatching without the web UI.
 * Only a first generation announces the URL, so it is printed once.
 */
export async function startDispatchWeb(
  opts: StartDispatchWebOpts,
): Promise<DispatchWeb | undefined> {
  const context = launchContext(opts.env)
  const successor =
    context?.predecessor !== undefined ||
    context?.recovery !== undefined ||
    context?.rollback !== undefined
  const source = new AttachableOverviewSource()
  let attached: BuildStore | undefined
  // No `onError`: a failed read becomes the browser's notice frame, and
  // nothing reaches stdout or stderr, which `--plain` and the TTY own.
  const hub = new WebModelHub({
    source,
    networkReads: () => attached?.networkReads === true,
    ...(opts.scheduler !== undefined ? { scheduler: opts.scheduler } : {}),
  })
  let analytics: WebAnalyticsSource | undefined
  const sleep = opts.sleep ?? ((ms: number) => Bun.sleep(ms))
  let server: StartedWebServer | undefined
  let record: WebRuntimeHandle | undefined
  const target = opts.record
  // Published once bound and before the URL is announced; a successor
  // publishes only once it holds the pinned port.
  const onBound =
    target === undefined
      ? undefined
      : (bound: StartedWebServer) => {
          record = publishWebRuntimeRecord({
            localStateRoot: target.localStateRoot,
            fields: {
              url: bound.url,
              host: opts.options.host ?? DEFAULT_WEB_HOST,
              port: bound.port,
              launcherPid: context?.launcherPid ?? null,
              kind: target.kind,
              repo: opts.repo,
            },
            command: 'ab dispatch',
            stderr: opts.stderr,
            ...(opts.runtime !== undefined ? { port: opts.runtime } : {}),
          })
        }
  for (let attempt = 1; server === undefined; attempt++) {
    try {
      server = await serveRepositoryWeb({
        hub,
        repo: opts.repo,
        ...(opts.options.host !== undefined ? { host: opts.options.host } : {}),
        port: opts.options.port,
        json: opts.options.json,
        command: 'ab dispatch',
        announce: !successor,
        stdout: opts.stdout,
        stderr: opts.stderr,
        analytics: () => analytics,
        ...(opts.start !== undefined ? { start: opts.start } : {}),
        ...(onBound !== undefined ? { onBound } : {}),
      })
    } catch (error) {
      if (!successor || !(error instanceof WebPortInUseError)) {
        hub.close()
        throw error
      }
      if (attempt >= SUCCESSOR_BIND_ATTEMPTS) {
        hub.close()
        opts.stderr(`ab dispatch: web UI unavailable after handoff: ${error.message}`)
        return undefined
      }
      await sleep(SUCCESSOR_BIND_RETRY_MS)
    }
  }
  const started = server
  let closing: Promise<void> | undefined
  return {
    hub,
    url: started.url,
    attachStore: (next) => {
      if (closing !== undefined || next === attached) return
      attached = next
      const store = readOnlyStore(next)
      analytics = new WebAnalyticsSource(store, opts.repo)
      source.attach(
        new OverviewFrameSource(
          store,
          opts.repo,
          opts.clock !== undefined ? { clock: opts.clock } : {},
        ),
      )
    },
    close: () => {
      analytics = undefined
      attached = undefined
      source.detach()
      closing ??= (async () => {
        record?.remove()
        try {
          await started.stop()
        } finally {
          hub.close()
        }
      })()
      return closing
    },
  }
}
