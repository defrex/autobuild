import type { SQL } from 'bun'

/**
 * Per-project webhook signing keys (SPEC §8.10): one row per project with a
 * random endpoint id, the current encrypted key, the previous key during its
 * rotation grace window, reveal and refusal bookkeeping, and `triggered_at`
 * for durable webhook dispatch-trigger rate limiting across service instances.
 * Additive and outside the core lockstep marker, like the wake index; never
 * `project_secrets`, so secret resolution can never hand a key to a kernel
 * or guest environment.
 */
export const WEBHOOK_KEYS_DDL = `
CREATE TABLE IF NOT EXISTS project_webhook_keys (
  repo text PRIMARY KEY,
  endpoint text NOT NULL UNIQUE,
  generation integer NOT NULL,
  key text NOT NULL,
  created_at timestamptz NOT NULL,
  revealed_at timestamptz,
  previous_key text,
  previous_until timestamptz,
  refused bigint NOT NULL DEFAULT 0,
  refused_at timestamptz
);
ALTER TABLE project_webhook_keys ADD COLUMN IF NOT EXISTS triggered_at timestamptz;`

/** Install the key table inside the migration transaction. */
export async function ensureWebhookKeys(tx: SQL): Promise<void> {
  await tx.unsafe(WEBHOOK_KEYS_DDL)
}
