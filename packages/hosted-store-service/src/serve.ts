import { closeSharedPostgresPools } from '@defrex/autobuild-postgres-store/pool'
import { type HostedStoreEnv, parseHostedStoreEnv } from './config'
import { createHostedStoreService } from './service'

export interface HostedStoreServer {
  url: URL
  /** Stop accepting connections, let in-flight requests finish, close the
   * service's stores, then close the process's shared Postgres pools.
   * Memoized: every call returns the same promise. */
  shutdown(): Promise<void>
}

/** The standalone self-hosted entry: one `Bun.serve` over one hosted store
 * service, owning the process-wide Postgres pools. `bun server.ts` wires
 * SIGTERM/SIGINT to `shutdown`. Tests inject the service and the pool closer. */
export function startHostedStoreServer(options: {
  env: HostedStoreEnv
  service?: Pick<ReturnType<typeof createHostedStoreService>, 'fetch' | 'close'>
  closePools?: () => Promise<void>
  /** Overrides `PORT`; `0` picks a free port. */
  port?: number
}): HostedStoreServer {
  const config = parseHostedStoreEnv(options.env)
  const service = options.service ?? createHostedStoreService({ env: options.env })
  const server = Bun.serve({
    hostname: config.hostname,
    port: options.port ?? config.port,
    fetch: service.fetch,
  })
  let stopping: Promise<void> | undefined
  return {
    url: server.url,
    shutdown() {
      stopping ??= (async () => {
        // Without closeActiveConnections, in-flight requests run to completion.
        await server.stop()
        await service.close()
        await (options.closePools ?? closeSharedPostgresPools)()
      })()
      return stopping
    },
  }
}
