import { SQL } from 'bun'
import { describePostgresTarget, resolvePostgresPoolMax, type PostgresEnv } from './env'

/** One bounded Bun `SQL` pool per connection URL per process.
 *
 * Every runtime Postgres-backed store leases its connection from this
 * registry instead of opening its own `new SQL(url)`. A lease is typed as
 * `SQL` and forwards everything to the shared pool except `close`/`end`
 * (and async disposal), which release that one lease, once. The real pool
 * closes when its last lease is released, so closing one store wrapper never
 * tears down a pool other wrappers still use. `closeSharedPostgresPools()`
 * closes every pool regardless of leases, for final process shutdown after
 * the owning services have drained.
 *
 * Migrations (`migratePostgres`) and repository tooling keep dedicated pools.
 */

export {
  DEFAULT_POSTGRES_POOL_MAX,
  POSTGRES_POOL_MAX_VARIABLE,
  resolvePostgresPoolMax,
} from './env'

export interface PostgresPoolStats {
  /** Live pools by credential-free target description. */
  pools: { target: string; leases: number; max: number }[]
  /** Real pools opened over the registry's lifetime. */
  opens: number
}

export interface PostgresPoolRegistry {
  /** Lease the pool for `url`, opening it on first use with the cap from `env`. */
  acquire(url: string, env?: PostgresEnv): SQL
  /** Close every pool regardless of outstanding leases. Idempotent. */
  closeAll(): Promise<void>
  stats(): PostgresPoolStats
}

interface Entry {
  real: SQL
  leases: number
  max: number
  closed?: Promise<void>
}

const RELEASE_KEYS = new Set<PropertyKey>(['close', 'end', Symbol.asyncDispose])

export function createPostgresPoolRegistry(
  open: (url: string, options: { max: number }) => SQL,
  describe: (url: string) => string = () => 'postgres',
): PostgresPoolRegistry {
  const pools = new Map<string, Entry>()
  let opens = 0

  const closeEntry = (entry: Entry): Promise<void> => {
    entry.closed ??= entry.real.close()
    return entry.closed
  }

  const lease = (url: string, entry: Entry): SQL => {
    let released: Promise<void> | undefined
    const release = (): Promise<void> => {
      if (released) return released
      entry.leases -= 1
      if (entry.leases > 0) {
        released = Promise.resolve()
        return released
      }
      // Remove before awaiting so a concurrent acquire opens a fresh pool
      // instead of leasing one that is closing.
      if (pools.get(url) === entry) pools.delete(url)
      released = closeEntry(entry)
      return released
    }
    return new Proxy(entry.real, {
      get(target, key) {
        if (RELEASE_KEYS.has(key)) return release
        const value = Reflect.get(target, key, target) as unknown
        return typeof value === 'function' ? value.bind(target) : value
      },
    })
  }

  return {
    acquire(url, env = process.env) {
      let entry = pools.get(url)
      if (!entry) {
        const max = resolvePostgresPoolMax(env)
        entry = { real: open(url, { max }), leases: 0, max }
        opens += 1
        pools.set(url, entry)
      }
      entry.leases += 1
      return lease(url, entry)
    },
    async closeAll() {
      const entries = [...pools.values()]
      pools.clear()
      await Promise.all(entries.map(closeEntry))
    },
    stats() {
      return {
        pools: [...pools.entries()].map(([url, entry]) => ({
          target: describe(url),
          leases: entry.leases,
          max: entry.max,
        })),
        opens,
      }
    },
  }
}

const shared = createPostgresPoolRegistry(
  (url, options) => new SQL(url, options),
  describePostgresTarget,
)

/** Lease this process's shared pool for `url`. Release with `close()`. */
export function sharedPostgresPool(url: string, env: PostgresEnv = process.env): SQL {
  return shared.acquire(url, env)
}

/** Close every shared pool. Call once at process shutdown, after the services
 * that hold leases have drained. */
export function closeSharedPostgresPools(): Promise<void> {
  return shared.closeAll()
}

export function sharedPostgresPoolStats(): PostgresPoolStats {
  return shared.stats()
}

const SATURATION_CODES = new Set([
  // too_many_connections, including "remaining connection slots are reserved".
  '53300',
  // Bun SQL could not acquire or establish a connection in time.
  'ERR_POSTGRES_CONNECTION_TIMEOUT',
])
const SATURATION_MESSAGES = ['remaining connection slots are reserved', 'too many clients already']

/** Whether `error` (or a cause up to five levels deep) is Postgres refusing a
 * connection for saturation: Bun's `PostgresError` (`errno: '53300'`), a `pg`
 * error (`code: '53300'`), or Bun's connection-acquisition timeout. */
export function isPostgresSaturationError(error: unknown): boolean {
  let current: unknown = error
  for (let depth = 0; depth <= 5; depth += 1) {
    if (typeof current !== 'object' || current === null) return false
    const candidate = current as { errno?: unknown; code?: unknown; message?: unknown }
    if (
      (typeof candidate.errno === 'string' && SATURATION_CODES.has(candidate.errno)) ||
      (typeof candidate.code === 'string' && SATURATION_CODES.has(candidate.code))
    ) {
      return true
    }
    if (
      typeof candidate.message === 'string' &&
      SATURATION_MESSAGES.some((text) => (candidate.message as string).includes(text))
    ) {
      return true
    }
    current = (current as { cause?: unknown }).cause
  }
  return false
}
