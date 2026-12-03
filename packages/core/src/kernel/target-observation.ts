import type { TargetLineage } from './target-lineage'
import type { BuildStore } from '../store/types'
import type { Forge } from '../ports/types'
import type { EventWrite } from '../events/catalog'
import { readBuildFacts } from '../store/reduced-reads'
import { gitOid } from '../events/payloads'
import { leafBaseInUse } from './leaf-restack-state'

export function assertTargetOid(sha: string): void {
  if (!gitOid.safeParse(sha).success) throw new Error('invalid target commit OID')
}

/** Admit only immutable forward destinations. CAS loss requires reclassification
 * against the winning accepted observation, never a blind append. Reads consume
 * reduced values only; idle polls read no event rows. A leaf's base in use that
 * an operator's accept-target waived (`target.rewrite-recovered` with
 * `accepted`) is not a baseline for that branch: its own commits restack onto
 * the target at the next replay boundary. No other baseline is waived. */
export async function observeTarget(input: {
  store: BuildStore
  forge: Forge
  slug: string
  branch: string
  sha: string
  recordAccepted?: boolean
  enforceUsedBaseline?: boolean
  /** Called after this call records a move from an accepted target, or a
   * rewrite: an observed change of the target (#1509). */
  onObservedChange?: () => void
  /** Supplied only by the repository-scoped dispatcher. */
  proveRewrite?: (node: string, from: string) => Promise<TargetLineage | undefined>
  actor: EventWrite['actor']
}): Promise<'moved' | 'unchanged' | 'rejected' | 'cleared'> {
  const { store, forge, slug, branch, sha, actor } = input
  assertTargetOid(sha)
  for (;;) {
    const facts = await readBuildFacts(store, slug)
    const { state, log } = facts.value
    const restack = log.restack
    const node = state.nodeRestack
    const accepted = restack.target?.branch === branch ? restack.target.sha : undefined
    // Reparent acceptance establishes a new branch scope. Until its replay
    // settles the old parent's contribution boundary is not a baseline here.
    const leafBase = leafBaseInUse(log)
    const used =
      state.kind === 'node'
        ? node?.parentChange && node.parentReplay !== node.parentChange.id
          ? undefined
          : node?.contributionBase
        : leafBase
    const baselines = [...new Set([accepted, used].filter((s): s is string => !!s))]
    const rejected = restack.targetRewrite
    if (accepted === sha && !rejected && !input.enforceUsedBaseline) return 'unchanged'
    if (
      !input.proveRewrite &&
      rejected?.branch === branch &&
      rejected.sha === sha &&
      baselines.includes(rejected.previousSha)
    )
      return 'rejected'
    let previousSha: string | undefined
    const lineage: TargetLineage[] = []
    const waiver = state.kind === 'node' ? undefined : restack.rewriteWaiver
    for (const baseline of baselines) {
      assertTargetOid(baseline)
      if (baseline === sha) continue
      if (waiver?.branch === branch && waiver.base === baseline) continue
      if (!forge.isCommitAncestor) throw new Error('forge ancestry proof capability unavailable')
      if (!(await forge.isCommitAncestor(baseline, sha))) {
        // Scoped runners trust only the dispatcher-deposited proof for this
        // exact accepted target, never read a parent's build or receipt index.
        const prior =
          restack.target?.branch === branch
            ? restack.target.lineage?.find((proof) => proof.from === baseline)
            : undefined
        const recorded =
          prior &&
          (accepted === sha ||
            (!input.proveRewrite && accepted && (await forge.isCommitAncestor(accepted, sha))))
            ? prior
            : undefined
        const proof =
          recorded ??
          (state.target?.build && input.proveRewrite
            ? await input.proveRewrite(state.target.build, baseline)
            : undefined)
        if (proof) {
          lineage.push(proof)
          continue
        }
        previousSha = baseline
        break
      }
    }
    if (
      previousSha &&
      rejected?.branch === branch &&
      rejected.previousSha === previousSha &&
      rejected.sha === sha
    )
      return 'rejected'
    if (!previousSha && input.recordAccepted === false && !rejected) return 'unchanged'
    const write: EventWrite | undefined = previousSha
      ? { actor, type: 'target.rewritten', payload: { branch, previousSha, sha } }
      : accepted !== sha
        ? {
            actor,
            type: 'target.moved',
            payload: { branch, sha, ...(lineage.length ? { lineage } : {}) },
          }
        : rejected
          ? {
              actor,
              type: 'target.rewrite-cleared',
              payload: { branch, sha, ...(lineage.length ? { lineage } : {}) },
            }
          : undefined
    if (!write) return 'unchanged'
    if (!(await store.appendIfCurrent(slug, facts.cursor, write))) continue
    if (write.type === 'target.rewritten' || (write.type === 'target.moved' && accepted))
      input.onObservedChange?.()
    return previousSha ? 'rejected' : accepted === sha ? 'cleared' : 'moved'
  }
}
