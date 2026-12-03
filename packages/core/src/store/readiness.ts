/**
 * The repository readiness row's shared vocabulary (SPEC §7.2): the readiness
 * fact types every BuildStore adapter counts into the readiness head, and the
 * answer shape of `getRepoReadiness`.
 *
 * The fact list must equal the build digest's `readinessChangeSeq` list, so
 * that equal heads mean no build's `readinessChangeSeq` moved; the parity test
 * in `readiness.test.ts` holds the two together.
 *
 * Browser-safe: no `Buffer` and no Bun APIs, because the operator web app
 * bundles the store contract and the remote protocol.
 */

/** The event types whose append advances the repository readiness head. */
export const READINESS_FACT_EVENT_TYPES = [
  'node.writer-settled',
  'node.opened',
  'node.contribution-recorded',
  'pr.closed',
  'pr.merged',
  'build.completed',
  'build.aborted',
] as const

/** `BuildStore.getRepoReadiness`'s answer. */
export interface RepoReadiness {
  /** A canonical unsigned decimal: the number of readiness facts appended to
   * any of the repository's builds. */
  head: string
  /** Whether any build of the repository was ever created as a node. */
  everNode: boolean
}

const FACTS: ReadonlySet<string> = new Set(READINESS_FACT_EVENT_TYPES)

/** Whether appending an event of `type` advances the readiness head. */
export function isReadinessFact(type: string): boolean {
  return FACTS.has(type)
}

/** Rebuild an answer field by field, so no extra member ever crosses. */
export function repoReadiness(value: RepoReadiness): RepoReadiness {
  return { head: value.head, everNode: value.everNode }
}
