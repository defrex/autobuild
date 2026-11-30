/** PostgreSQL connection URL selection shared by the adapter, the migration
 * CLI, and the hosted web session store. */
export type PostgresEnv = Record<string, string | undefined>

/** Variables consulted in precedence order: the explicit Autobuild name wins
 * over the conventional `DATABASE_URL` that hosting integrations inject. */
export const POSTGRES_URL_VARIABLES = ['AB_POSTGRES_URL', 'DATABASE_URL'] as const

export const MISSING_POSTGRES_URL_MESSAGE =
  'AB_POSTGRES_URL or DATABASE_URL is required and must be nonblank'

/** Resolve the first nonblank connection URL. Blank values are skipped so an
 * empty override cannot shadow the conventional variable. */
export function resolvePostgresUrl(env: PostgresEnv): string {
  for (const name of POSTGRES_URL_VARIABLES) {
    const value = env[name]?.trim()
    if (value) return value
  }
  throw new Error(MISSING_POSTGRES_URL_MESSAGE)
}

/** Credential-free description of a connection URL for logs: host and database. */
export function describePostgresTarget(url: string): string {
  try {
    const parsed = new URL(url)
    const database = parsed.pathname.replace(/^\/+/, '')
    return database ? `${parsed.host}/${database}` : parsed.host
  } catch {
    return 'the configured database'
  }
}

/** Pool sizing lives here, beside URL selection, so the `pg`-backed web
 * session store can read the same cap without importing Bun SQL. */
export const POSTGRES_POOL_MAX_VARIABLE = 'AB_POSTGRES_POOL_MAX'

/** Serverless-safe default: connections per pool per process. A platform that
 * runs many instances multiplies this, and a direct (unpooled) Postgres
 * endpoint commonly has about 100 slots. Bun SQL queues queries beyond the
 * cap rather than failing them. */
export const DEFAULT_POSTGRES_POOL_MAX = 5

/** The pool cap for `env`: `AB_POSTGRES_POOL_MAX` when set and nonblank, else
 * the default. Anything other than a positive integer is a configuration
 * error naming the variable. */
export function resolvePostgresPoolMax(env: PostgresEnv): number {
  const raw = env[POSTGRES_POOL_MAX_VARIABLE]?.trim()
  if (raw === undefined || raw === '') return DEFAULT_POSTGRES_POOL_MAX
  const parsed = Number(raw)
  if (!Number.isInteger(parsed) || parsed < 1) {
    throw new Error(`${POSTGRES_POOL_MAX_VARIABLE} must be a positive integer, got ${raw}`)
  }
  return parsed
}
