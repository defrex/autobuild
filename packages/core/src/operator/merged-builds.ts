/**
 * `builds.list` with scope `merged`: a repository's merged builds, most
 * recently merged first, paged.
 *
 * Read cost: exactly one `store.listMergedBuildsPage` call per request, at most
 * `limit + 1` (≤ 101) listing-index entries joined to build records. Every
 * field below comes from that page; nothing reads events, reduced values or
 * another build record, so the cost is the same at 10 builds or 10,000 and at
 * 100 events or 100,000.
 */
import type { TicketRef } from '../ontology'
import type { MergedBuildPageOptions, MergedBuildTarget } from '../store/build-feed'
import type { BuildStore } from '../store/types'

/** One merged build as `builds.list` scope `merged` reports it. */
export interface OperatorMergedBuild {
  slug: string
  /** When the build merged: its merging `build.completed`, never a later
   * cleanup write. */
  mergedAt: string
  kind: 'leaf' | 'node'
  ticket?: TicketRef
  pr?: { number: number; url: string }
  /** The node build a child build targets; absent for root-targeting builds. */
  target?: MergedBuildTarget
}

export interface OperatorMergedBuildPage {
  builds: OperatorMergedBuild[]
  /** Pass back as `cursor`, with the same window, for the next page; null on
   * the last page. */
  next: string | null
}

export async function listOperatorMergedBuilds(
  opts: { store: BuildStore; repo: string } & MergedBuildPageOptions,
): Promise<OperatorMergedBuildPage> {
  const { store, repo, ...page } = opts
  const answer = await store.listMergedBuildsPage(repo, page)
  return {
    builds: answer.builds.map((build) => ({
      slug: build.record.slug,
      mergedAt: build.mergedAt,
      kind: build.kind,
      ...(build.record.ticket ? { ticket: build.record.ticket } : {}),
      ...(build.pr ? { pr: build.pr } : {}),
      ...(build.target ? { target: build.target } : {}),
    })),
    next: answer.next,
  }
}
