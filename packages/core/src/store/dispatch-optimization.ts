/**
 * The persisted optimization state behind the work-build index's
 * optimization-hours due time (SPEC §7.2). A node build's bounded
 * `OptimizationState` is kept on its dispatch-facts row, folded by the same
 * `advanceOptimization` every reader uses, inside the append transaction and
 * under the build lock. Reads never fold.
 *
 * Every writer, older binaries included, moves `writtenThrough` with a
 * trigger; only a current binary folds. So a write by an older binary leaves
 * a gap, and the next current-binary write to that node folds exactly the
 * gap's rows, once. A state saved by a lower reducer version, or never saved,
 * is folded once from the start of the node's fold-type rows and saved in
 * the same transaction. A higher version belongs to a newer binary and is
 * left alone.
 */
import type { AbEvent } from '../events/catalog'
import {
  advanceOptimization,
  optimizationHoursDueAt,
  optimizationReducer,
  type OptimizationState,
} from '../kernel/optimization'
import { OPTIMIZATION_FOLD_EVENT_TYPES } from './dispatch-facts'

export const OPTIMIZATION_STATE_VERSION = optimizationReducer.version

const FOLD_TYPES = new Set<string>(OPTIMIZATION_FOLD_EVENT_TYPES)

export function isOptimizationFoldType(type: string): boolean {
  return FOLD_TYPES.has(type)
}

/** The maintenance columns of one dispatch-facts row. */
export interface OptimizationFactsRow {
  node: boolean
  /** JSON text or an already-parsed value; null when never saved. */
  state: unknown
  version: number | null
  writtenThrough: number | null
  foldedThrough: number | null
}

/** What one append owes the node's persisted state: nothing, or a fold of
 * the fold-type rows with `afterSeq < seq < beforeSeq` (plus the appended
 * event itself when it is a fold type), starting from `base`. */
export type OptimizationMaintenance =
  | { fold: false }
  | {
      fold: true
      afterSeq: number
      beforeSeq: number
      base: OptimizationState | undefined
    }

function parseState(raw: unknown): OptimizationState | undefined {
  if (raw === null || raw === undefined) return undefined
  return (typeof raw === 'string' ? JSON.parse(raw) : structuredClone(raw)) as OptimizationState
}

/** Decide one append's maintenance from the facts row as the append's own
 * triggers left it. Pure. */
export function planOptimizationMaintenance(
  row: OptimizationFactsRow | null | undefined,
  appended: { seq: number },
  currentVersion = OPTIMIZATION_STATE_VERSION,
): OptimizationMaintenance {
  if (!row?.node) return { fold: false }
  if (row.version !== null && row.version > currentVersion) return { fold: false }
  const sameVersion = row.version === currentVersion
  const written = row.writtenThrough ?? 0
  if (sameVersion && row.foldedThrough !== null && written <= row.foldedThrough)
    return { fold: false }
  const restart = !sameVersion || row.foldedThrough === null
  const afterSeq = restart ? 0 : row.foldedThrough!
  return {
    fold: true,
    afterSeq,
    beforeSeq: appended.seq,
    base: restart ? undefined : parseState(row.state),
  }
}

/** The columns one fold writes. */
export interface OptimizationFactsUpdate {
  state: OptimizationState | null
  version: number
  foldedThrough: number
  due: string | null
}

/** Fold `rows` (fold-type rows strictly between the planned seqs, in order)
 * and the appended event onto the planned base. Pure apart from mutating the
 * freshly parsed base. */
export function applyOptimizationMaintenance(
  plan: Extract<OptimizationMaintenance, { fold: true }>,
  rows: readonly AbEvent[],
  appended: AbEvent,
  writtenThrough: number | null,
  currentVersion = OPTIMIZATION_STATE_VERSION,
): OptimizationFactsUpdate {
  const events = isOptimizationFoldType(appended.type) ? [...rows, appended] : [...rows]
  const state = advanceOptimization(plan.base, events)
  return {
    state: state ?? null,
    version: currentVersion,
    foldedThrough: Math.max(writtenThrough ?? 0, plan.afterSeq),
    due: state === undefined ? null : (optimizationHoursDueAt(state) ?? null),
  }
}

/** Fold a node's whole fold-type history at once: the backfills' and the
 * memory store's path. */
export function foldOptimizationFacts(
  base: OptimizationState | undefined,
  events: readonly AbEvent[],
): { state: OptimizationState | undefined; due: string | null } {
  const state = advanceOptimization(base, events)
  return { state, due: state === undefined ? null : (optimizationHoursDueAt(state) ?? null) }
}
