/**
 * The hosted service's webhook signing keys (SPEC §8.10). Each registered
 * project has one endpoint id and one signing key, encrypted with the
 * deployment's `AB_PROJECT_SECRETS_KEY` cipher. The plaintext leaves the
 * service exactly once per key generation: the first fetch reveals it, an
 * explicit rotation reveals a new one, and the previous key keeps verifying
 * deliveries for a bounded grace window so a hook can be updated without
 * losing any.
 */
import { randomBytes } from 'node:crypto'
import type { SQL } from 'bun'
import { WEBHOOK_PREVIOUS_KEY_GRACE_MS } from '@defrex/autobuild/forge-signals'
import { ProjectSecretError } from '@defrex/autobuild/project-secrets'
import { resolvePostgresUrl, type PostgresEnv } from './env'
import { sharedPostgresPool } from './pool'
import { admitHostedRequest, findProject } from './project-lifecycle'
import { deploymentCipher, type SecretCipher } from './project-secrets-crypto'
import {
  normalizeProjectRepository,
  PostgresProjectRegistry,
  type ProjectRegistryReader,
} from './projects'
import { projectTransaction } from './request-context'
import { assertSchema } from './schema'

/** What a key fetch answers; `key` only in the response that reveals it. */
export interface WebhookKeyFetch {
  endpoint: string
  generation: number
  revealedAt: string | null
  refused: { count: number; lastAt?: string }
  key?: string
}

export interface WebhookKeys {
  /** Fetch the project's endpoint, creating its key on first use; reveal
   * the key when this generation has not been revealed, or rotate and
   * reveal a new one. */
  fetch(repo: string, opts?: { rotate?: boolean }): Promise<WebhookKeyFetch>
  /** The project an endpoint belongs to and the keys that verify its
   * deliveries now (the previous key only inside its grace window). */
  resolve(endpoint: string): Promise<{ repo: string; keys: string[] } | null>
  /** Count one refused delivery. */
  refuse(endpoint: string): Promise<void>
  /** Claim a durable dispatch trigger slot for `repo` if at least `intervalMs`
   * has elapsed since the previous trigger (or none was recorded yet). Returns
   * true only for the one caller whose update moved `triggered_at`; false when
   * inside the window or when no key row exists. */
  claimDispatchTrigger(repo: string, intervalMs: number): Promise<boolean>
  close(): Promise<void>
}

interface Row {
  repo: string
  endpoint: string
  generation: number
  key: string
  revealed_at: Date | string | null
  previous_key: string | null
  previous_until: Date | string | null
  refused: number | string | bigint
  refused_at: Date | string | null
}

const iso = (value: Date | string | null): string | null =>
  value === null ? null : new Date(value).toISOString()
const context = (repo: string, generation: number) =>
  `project-webhook-key-v1\0${repo}\0${generation}`
const freshKey = () => randomBytes(32).toString('hex')
const freshEndpoint = () => randomBytes(24).toString('base64url')

function answer(row: Row, key?: string): WebhookKeyFetch {
  const lastAt = iso(row.refused_at)
  return {
    endpoint: row.endpoint,
    generation: row.generation,
    revealedAt: iso(row.revealed_at),
    refused: { count: Number(row.refused), ...(lastAt !== null ? { lastAt } : {}) },
    ...(key !== undefined ? { key } : {}),
  }
}

export class PostgresWebhookKeys implements WebhookKeys {
  constructor(
    private readonly sql: SQL,
    private readonly projects: ProjectRegistryReader,
    private readonly key: () => string | undefined,
    private readonly now: () => number = Date.now,
    private readonly ownsPool = false,
  ) {}

  async fetch(raw: string, opts: { rotate?: boolean } = {}): Promise<WebhookKeyFetch> {
    const repo = normalizeProjectRepository(raw)
    if (!(await this.projects.has(repo))) throw new ProjectSecretError('secret-unavailable')
    return projectTransaction(this.sql, async (tx) => {
      await admitHostedRequest(tx as SQL)
      const cipher = await deploymentCipher(tx as SQL, this.key(), true)
      const at = new Date(this.now()).toISOString()
      const plaintext = freshKey()
      // A race between creators yields one row; the loser's key is discarded.
      const [created]: Row[] = await tx`INSERT INTO project_webhook_keys
          (repo, endpoint, generation, key, created_at, revealed_at)
        VALUES (${repo}, ${freshEndpoint()}, 1, ${cipher.encrypt(context(repo, 1), plaintext)},
          ${at}, ${opts.rotate ? at : null})
        ON CONFLICT (repo) DO NOTHING RETURNING *`
      if (created && opts.rotate) return answer(created, plaintext)
      if (opts.rotate) return this.rotate(tx as SQL, cipher, repo, at, plaintext)
      // The reveal is claimed atomically: of concurrent callers, one wins.
      const [claimed]: Row[] = await tx`UPDATE project_webhook_keys SET revealed_at = ${at}
        WHERE repo = ${repo} AND revealed_at IS NULL RETURNING *`
      if (claimed)
        return answer(
          claimed,
          cipher.decrypt(context(repo, claimed.generation), claimed.key) as string,
        )
      const [row]: Row[] = await tx`SELECT * FROM project_webhook_keys WHERE repo = ${repo}`
      return answer(row!)
    })
  }

  private async rotate(
    tx: SQL,
    cipher: SecretCipher,
    repo: string,
    at: string,
    plaintext: string,
  ): Promise<WebhookKeyFetch> {
    const [current]: Row[] =
      await tx`SELECT * FROM project_webhook_keys WHERE repo = ${repo} FOR UPDATE`
    const generation = current!.generation + 1
    const until = new Date(this.now() + WEBHOOK_PREVIOUS_KEY_GRACE_MS).toISOString()
    const [rotated]: Row[] = await tx`UPDATE project_webhook_keys SET
        previous_key = key, previous_until = ${until}, generation = ${generation},
        key = ${cipher.encrypt(context(repo, generation), plaintext)},
        created_at = ${at}, revealed_at = ${at}
      WHERE repo = ${repo} RETURNING *`
    return answer(rotated!, plaintext)
  }

  async resolve(endpoint: string): Promise<{ repo: string; keys: string[] } | null> {
    const [owner]: Pick<Row, 'repo'>[] = await this.sql`SELECT repo FROM project_webhook_keys
      WHERE endpoint = ${endpoint}`
    if (!owner) return null
    // Capture the registered generation before the caller reads the body: a
    // hosted request's later mutations are fenced to it, so a delivery held
    // across project deletion can never recreate state or write into a fresh
    // registration. A project being deleted has no endpoint.
    if ((await findProject(this.sql, owner.repo)) === null) return null
    // Read the key only after the capture. Deletion removes the row in the
    // same transaction that rotates the generation, and a later registration
    // gets a new random endpoint, so a row still present here belongs to the
    // captured generation: a deleted key never binds to a fresh registration.
    const [row]: Row[] = await this.sql`SELECT * FROM project_webhook_keys
      WHERE endpoint = ${endpoint} AND repo = ${owner.repo}`
    if (!row) return null
    const cipher = await deploymentCipher(this.sql, this.key())
    const keys = [cipher.decrypt(context(row.repo, row.generation), row.key) as string]
    if (
      row.previous_key !== null &&
      row.previous_until !== null &&
      new Date(row.previous_until).getTime() > this.now()
    )
      keys.push(cipher.decrypt(context(row.repo, row.generation - 1), row.previous_key) as string)
    return { repo: row.repo, keys }
  }

  async refuse(endpoint: string): Promise<void> {
    await projectTransaction(this.sql, async (tx) => {
      await admitHostedRequest(tx as SQL)
      await tx`UPDATE project_webhook_keys SET refused = refused + 1,
        refused_at = ${new Date(this.now()).toISOString()} WHERE endpoint = ${endpoint}`
    })
  }

  async claimDispatchTrigger(raw: string, intervalMs: number): Promise<boolean> {
    if (!Number.isFinite(intervalMs) || intervalMs < 0)
      throw new RangeError('intervalMs must be a finite non-negative number')
    const repo = normalizeProjectRepository(raw)
    return projectTransaction(this.sql, async (tx) => {
      await admitHostedRequest(tx as SQL)
      // Use the database clock (`now()`) so concurrent instances with drifted
      // wall clocks still agree on the rate-limit window, and rely on row
      // locking under READ COMMITTED so concurrent claims serialize into at
      // most one winner per window.
      const rows: Pick<Row, 'repo'>[] = await tx`UPDATE project_webhook_keys
        SET triggered_at = now()
        WHERE repo = ${repo}
          AND (triggered_at IS NULL OR triggered_at <= now() - make_interval(secs => ${intervalMs / 1000}::double precision))
        RETURNING repo`
      return rows.length > 0
    })
  }

  async close(): Promise<void> {
    if (this.ownsPool) await this.sql.close()
  }
}

export async function openPostgresWebhookKeysFromEnv(
  env: PostgresEnv,
): Promise<PostgresWebhookKeys> {
  const sql = sharedPostgresPool(resolvePostgresUrl(env), env)
  try {
    await assertSchema(sql)
    const projects = new PostgresProjectRegistry(sql)
    await projects.initializeFromEnv(env)
    return new PostgresWebhookKeys(sql, projects, () => env.AB_PROJECT_SECRETS_KEY, Date.now, true)
  } catch (error) {
    await sql.close()
    throw error
  }
}
